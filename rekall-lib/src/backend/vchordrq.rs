// Copyright (c) 2026 Tiger Data, Inc.
// Licensed under the PostgreSQL License. See LICENSE for details.

//! VectorChord vchordrq (IVF posting-list) backend.
//!
//! Three variants, each registered as its own index_type:
//!   - `vchordrq`             — plain `vector` column.
//!   - `vchordrq-rabitq8`     — quantized to rabitq8 (~8× smaller).
//!   - `vchordrq-rabitq4`     — quantized to rabitq4 (~16× smaller),
//!     with a two-phase query that fetches `rerank_n` candidates by
//!     quantized distance, then reorders by exact distance on the
//!     original `vector` column.
//!
//! The rabitq variants index a quantized *expression* over `v`
//! (`(quantize_to_rabitq8(v))::rabitq8(N)`) — an expression index, so the
//! shared rekall table is never modified. The explicit `::rabitq8(N)` cast
//! restores the dimension typmod vchordrq needs to build the index (a bare
//! `quantize_to_rabitq8(v)` loses it, and the build fails). Other backends
//! sharing the same table always see the schema they expect.

use async_trait::async_trait;
use postgres_types::Type;
use serde::{Deserialize, Serialize};

use crate::config::{ConnectionConfig, IndexConfig, Metric};
use crate::error::Result;
use crate::metrics::IndexSetting;

use super::pg_vector_type::PgVector;
use super::postgres::PgConnection;
use super::{pg_backend_field_accessors, IndexBackend};

/// Build-time parameters shared across all vchordrq variants.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VchordrqParams {
    /// IVF partition counts. `[1000]` = single-level 1000 lists.
    /// `[L1, L2]` = hierarchical two-level partitioning. Empty list
    /// means no partitioning (fine for tables with <1M rows but
    /// VectorChord's docs recommend ~4·√rows partitions otherwise).
    #[serde(default = "default_lists")]
    lists: Vec<u32>,
    /// Improves recall+QPS on cosine workloads per VectorChord docs.
    #[serde(default = "default_true")]
    residual_quantization: bool,
    /// L2-normalize centroids after each k-means iteration. Recommended
    /// when the embedding model uses cosine similarity.
    #[serde(default = "default_true")]
    spherical_centroids: bool,
    /// K-means threads during the partitioning phase of the build.
    /// Defaults to a sensible mid-range value; bump up to `nproc`
    /// on larger instances.
    #[serde(default = "default_build_threads")]
    build_threads: u32,
    /// Candidate pool size for the rabitq4 rerank query. Ignored for
    /// `plain` and `rabitq8` variants.
    #[serde(default = "default_rerank_n")]
    rerank_n: u32,
    /// K-means iterations for the internal build (VectorChord default:
    /// 10). VectorChord's published external builds ran 25, so the
    /// reproduction arms set this to match; convergence gains past ~10
    /// are small but nonzero on subsampled training sets.
    #[serde(default)]
    kmeans_iterations: Option<u32>,
    /// Training-sample cap for the internal build, as a multiple of
    /// `lists.last()` (VectorChord default: 256). The sample is
    /// `min(row_count, lists.last() * sampling_factor)` — with the
    /// default and a large `lists`, this can train centroids on well
    /// under half the table. Raise it to sample more of the table when
    /// approximating an external, full-dataset clustering pass.
    #[serde(default)]
    sampling_factor: Option<u32>,
    /// `build.pin`. `2` caches the hot portion of the index in shared
    /// memory during the build (VectorChord's recommendation for large
    /// tables). Omitted leaves VectorChord's default (`-1`, off).
    #[serde(default)]
    build_pin: Option<i32>,
    /// `build.internal.kmeans_algorithm.hierarchical`. Faster than
    /// Lloyd, with a slight recall cost. VectorChord's published 100M
    /// build uses it.
    #[serde(default)]
    hierarchical_kmeans: bool,
    /// `build.internal.kmeans_dimension`. Clusters a Johnson-Lindenstrauss
    /// projection of this width, then recovers full-dimension centroids.
    /// Omitted disables the reduction.
    #[serde(default)]
    kmeans_dimension: Option<u32>,
}

pub(crate) fn parse_params(value: &toml::Value) -> std::result::Result<(), toml::de::Error> {
    let _: VchordrqParams = value.clone().try_into()?;
    Ok(())
}

fn default_lists() -> Vec<u32> {
    vec![1000]
}
fn default_true() -> bool {
    true
}
fn default_build_threads() -> u32 {
    8
}
fn default_rerank_n() -> u32 {
    200
}

/// Which flavour of vchordrq this backend instance is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Plain,
    Rabitq8,
    Rabitq4Rerank,
}

impl Variant {
    fn type_name(self) -> &'static str {
        match self {
            Self::Plain => "vchordrq",
            Self::Rabitq8 => "vchordrq-rabitq8",
            Self::Rabitq4Rerank => "vchordrq-rabitq4",
        }
    }

    /// RaBitQ type name used in the `::rabitq8(N)` cast of the index
    /// expression. `None` for the plain variant (indexes `v` directly).
    fn quantized_type(self) -> Option<&'static str> {
        match self {
            Self::Plain => None,
            Self::Rabitq8 => Some("rabitq8"),
            Self::Rabitq4Rerank => Some("rabitq4"),
        }
    }

    /// quantize_to_rabitq{4,8}() function used to quantize `v` (in the
    /// index expression) and query vectors (at search time). `None` for
    /// the plain variant.
    fn quantize_fn(self) -> Option<&'static str> {
        match self {
            Self::Plain => None,
            Self::Rabitq8 => Some("quantize_to_rabitq8"),
            Self::Rabitq4Rerank => Some("quantize_to_rabitq4"),
        }
    }

    /// Un-parenthesized quantize expression over `v`, as it appears in a
    /// query `ORDER BY` and (parenthesized) in `CREATE INDEX`, e.g.
    /// `(quantize_to_rabitq8(v))::rabitq8(768)`. The explicit cast
    /// restores the dimension typmod vchordrq needs to build the index —
    /// a bare `quantize_to_rabitq8(v)` loses it. `None` for the plain
    /// variant, which indexes/queries the `v` column directly.
    fn order_expr(self, dim: u32) -> Option<String> {
        match (self.quantize_fn(), self.quantized_type()) {
            (Some(f), Some(ty)) => Some(format!("({f}(v))::{ty}({dim})")),
            _ => None,
        }
    }

    /// Casts the bound `$1` (sent as a `vector`) to the quantized operand
    /// the index expects, e.g. `quantize_to_rabitq8($1::vector(768))`.
    fn bind_expr(self, dim: u32) -> String {
        match self.quantize_fn() {
            None => "$1".to_string(),
            Some(f) => format!("{f}($1::vector({dim}))"),
        }
    }
}

pub struct VchordrqBackend {
    pg: PgConnection,
    name: String,
    variant: Variant,
    params: VchordrqParams,
}

impl VchordrqBackend {
    pub async fn create(
        conn: &ConnectionConfig,
        table: &str,
        dim: u32,
        metric: Metric,
        idx: &IndexConfig,
        cancel_registry: Option<&crate::CancelRegistry>,
        variant: Variant,
    ) -> Result<Self> {
        super::create_pg_backend(
            conn,
            table,
            dim,
            metric,
            idx,
            cancel_registry,
            variant.type_name(),
            |pg, name, params| Self {
                pg,
                name,
                variant,
                params,
            },
        )
        .await
    }

    /// `WITH (options = $$ ... $$)` clause body in VectorChord's TOML
    /// format. residual_quantization and build.pin are top-level;
    /// spherical_centroids/build_threads live under [build.internal].
    fn options_toml(&self) -> String {
        options_body(&self.params)
    }
}

/// One `option` setting per key of a VectorChord `options` TOML, named by
/// its dotted path. A body that does not parse is kept whole.
fn flatten_options_toml(body: &str) -> Vec<IndexSetting> {
    fn walk(prefix: &str, table: &toml::Table, out: &mut Vec<IndexSetting>) {
        for (key, value) in table {
            let name = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            match value {
                toml::Value::Table(t) if !t.is_empty() => walk(&name, t, out),
                toml::Value::String(s) => out.push(IndexSetting::new(name, s.as_str(), "option")),
                v => out.push(IndexSetting::new(name, v.to_string(), "option")),
            }
        }
    }
    match body.parse::<toml::Table>() {
        Ok(table) => {
            let mut out = Vec::new();
            walk("", &table, &mut out);
            out
        }
        Err(_) => vec![IndexSetting::new("options", body, "option")],
    }
}

/// VectorChord options TOML. Kept off the backend so tests can check the
/// string without a connection.
fn options_body(params: &VchordrqParams) -> String {
    let mut top = String::new();
    if params.residual_quantization {
        top.push_str("residual_quantization = true\n");
    }
    if let Some(pin) = params.build_pin {
        top.push_str(&format!("build.pin = {pin}\n"));
    }

    let mut internal = String::new();
    if !params.lists.is_empty() {
        let lists = params
            .lists
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        internal.push_str(&format!("lists = [{lists}]\n"));
    }
    if params.spherical_centroids {
        internal.push_str("spherical_centroids = true\n");
    }
    if params.build_threads > 1 {
        internal.push_str(&format!("build_threads = {}\n", params.build_threads));
    }
    if let Some(iters) = params.kmeans_iterations {
        internal.push_str(&format!("kmeans_iterations = {iters}\n"));
    }
    if let Some(factor) = params.sampling_factor {
        internal.push_str(&format!("sampling_factor = {factor}\n"));
    }
    if params.hierarchical_kmeans {
        internal.push_str("kmeans_algorithm.hierarchical = {}\n");
    }
    if let Some(dim) = params.kmeans_dimension {
        internal.push_str(&format!("kmeans_dimension = {dim}\n"));
    }

    let mut body = top;
    if !internal.is_empty() {
        body.push_str("[build.internal]\n");
        body.push_str(&internal);
    }
    body
}

#[async_trait]
impl IndexBackend for VchordrqBackend {
    pg_backend_field_accessors!();

    fn type_name(&self) -> &str {
        self.variant.type_name()
    }

    fn type_names() -> &'static [&'static str] {
        &["vchordrq", "vchordrq-rabitq8", "vchordrq-rabitq4"]
    }

    fn validate_params(idx: &IndexConfig) -> Result<()> {
        parse_params(&idx.params).map_err(|e| super::invalid_params(idx, e))
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["vector", "vchord"]
    }

    fn order_op(&self) -> &'static str {
        match self.pg.metric {
            Metric::Angular => "<=>",
            Metric::Euclidean => "<->",
        }
    }

    fn index_method(&self) -> &str {
        "vchordrq"
    }

    fn opclass(&self) -> &str {
        let cosine = self.pg.metric == Metric::Angular;
        match (self.variant, cosine) {
            (Variant::Plain, true) => "vector_cosine_ops",
            (Variant::Plain, false) => "vector_l2_ops",
            (Variant::Rabitq8, true) => "rabitq8_cosine_ops",
            (Variant::Rabitq8, false) => "rabitq8_l2_ops",
            (Variant::Rabitq4Rerank, true) => "rabitq4_cosine_ops",
            (Variant::Rabitq4Rerank, false) => "rabitq4_l2_ops",
        }
    }

    fn index_options(&self) -> Vec<(&'static str, String)> {
        let body = self.options_toml();
        if body.is_empty() {
            Vec::new()
        } else {
            vec![("options", format!("$${body}$$"))]
        }
    }

    fn build_params_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.params).unwrap_or_default()
    }

    /// The keys of the `options` TOML, one setting each, and the height of
    /// the centroid tree. Options VectorChord fills in are not reported.
    async fn index_settings(&self) -> Result<Vec<IndexSetting>> {
        let mut settings: Vec<IndexSetting> = self
            .pg
            .explicit_index_options(&self.name)
            .await?
            .into_iter()
            .flat_map(|o| match o.name.as_str() {
                "options" => flatten_options_toml(&o.value),
                _ => vec![o],
            })
            .collect();
        // A height above the root's makes the prewarm read only the metapage.
        let row = self
            .pg
            .client()
            .query_one(
                "SELECT vchordrq_prewarm($1::text::regclass, 2147483647)",
                &[&self.pg.index_sql_name(&self.name)],
            )
            .await?;
        let report: String = row.get(0);
        if let Some(height) = report
            .lines()
            .find_map(|l| l.strip_prefix("height of root: "))
        {
            settings.push(IndexSetting::new(
                "height_of_root",
                height.trim(),
                "derived",
            ));
        }
        Ok(settings)
    }

    /// `vector` indexes the bare `v` column; the rabitq variants index a
    /// parenthesized quantize expression (an expression index — no
    /// materialized column, so the shared table is never modified).
    /// `derived_column` stays `None` (the trait default) for all variants.
    fn index_target(&self) -> String {
        self.variant
            .order_expr(self.pg.dimension)
            .map(|e| super::expr_index::index_target(&e))
            .unwrap_or_else(|| "v".to_string())
    }

    /// The rabitq variants order by the quantize expression — and `rabitq4`
    /// over-fetches a candidate pool re-ranked on full-precision `v`. The
    /// plain variant falls back to the default `ORDER BY v <op> $1`
    /// template. The quantized and full-precision distances share the same
    /// metric operator, so `order_op` doubles as the rerank `full_op`.
    fn custom_search_sql(&self) -> Option<(String, Vec<Type>)> {
        let dim = self.pg.dimension;
        let order_expr = self.variant.order_expr(dim)?;
        let bind = self.variant.bind_expr(dim);
        let order_op = self.order_op();
        let table = &self.pg.table_name;

        if self.variant == Variant::Rabitq4Rerank {
            Some((
                super::expr_index::rerank_sql(table, &order_expr, order_op, &bind, order_op),
                vec![Type::INT8],
            ))
        } else {
            Some((
                super::expr_index::search_sql(table, &order_expr, order_op, &bind),
                Vec::new(),
            ))
        }
    }

    /// Rabitq4-rerank binds an extra `$3` for the candidate pool. All
    /// other variants share the trait-default two-param bind.
    async fn query(&self, vector: &[f32], k: usize) -> Result<Vec<i64>> {
        if self.variant != Variant::Rabitq4Rerank {
            let k_i64 = k as i64;
            let rows = self
                .pg
                .client()
                .query(self.pg.query_stmt(), &[&PgVector(vector), &k_i64])
                .await?;
            return Ok(rows.iter().map(|r| r.get::<_, i64>(0)).collect());
        }
        let k_i64 = k as i64;
        let pool = self.params.rerank_n.max(k as u32) as i64;
        let rows = self
            .pg
            .client()
            .query(self.pg.query_stmt(), &[&PgVector(vector), &k_i64, &pool])
            .await?;
        Ok(rows.iter().map(|r| r.get::<_, i64>(0)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IndexConfig;

    #[test]
    fn options_toml_flattens_to_one_setting_per_key() {
        let body = "residual_quantization = true\n\
                    [build.internal]\n\
                    lists = [1000, 10]\n\
                    kmeans_algorithm.hierarchical = {}\n\
                    note = \"x\"\n";
        let flat: Vec<(String, String)> = flatten_options_toml(body)
            .into_iter()
            .map(|s| {
                assert_eq!(s.source, "option");
                (s.name, s.value)
            })
            .collect();
        let expect = |n: &str, v: &str| (n.to_string(), v.to_string());
        assert!(
            flat.contains(&expect("residual_quantization", "true")),
            "{flat:?}"
        );
        assert!(
            flat.contains(&expect("build.internal.lists", "[1000, 10]")),
            "{flat:?}"
        );
        assert!(
            flat.contains(&expect("build.internal.note", "x")),
            "{flat:?}"
        );
        assert!(
            flat.iter()
                .any(|(n, _)| n == "build.internal.kmeans_algorithm.hierarchical"),
            "{flat:?}"
        );
        assert_eq!(flat.len(), 4);
    }

    #[test]
    fn options_toml_that_does_not_parse_is_kept_whole() {
        let flat = flatten_options_toml("lists = [");
        assert_eq!(
            flat,
            vec![IndexSetting::new("options", "lists = [", "option")]
        );
    }

    fn idx(name: &str, params: toml::Value) -> IndexConfig {
        IndexConfig {
            name: name.to_string(),
            index_type: "vchordrq".to_string(),
            params,
            gucs: Default::default(),
            table_parallel_workers: None,
            physical_index: None,
        }
    }

    #[test]
    fn unknown_param_is_rejected() {
        let cfg = idx(
            "a",
            toml::toml! {
                lists = [1000]
                build_pin_typo = 2
            }
            .into(),
        );
        let err = parse_params(&cfg.params).unwrap_err().to_string();
        assert!(err.contains("build_pin_typo"), "{err}");
    }

    #[test]
    fn params_default_when_omitted() {
        let cfg = idx("a", toml::Value::Table(Default::default()));
        let p: VchordrqParams = cfg.params.try_into().unwrap();
        assert_eq!(p.lists, vec![1000]);
        assert!(p.residual_quantization);
        assert!(p.spherical_centroids);
        assert_eq!(p.build_threads, 8);
        assert_eq!(p.rerank_n, 200);
        assert_eq!(p.build_pin, None);
        assert!(!p.hierarchical_kmeans);
        assert_eq!(p.kmeans_dimension, None);
    }

    #[test]
    fn params_parse_custom_lists() {
        let cfg = idx(
            "a",
            toml::toml! {
                lists = [4096, 262144]
                residual_quantization = false
                spherical_centroids = false
                build_threads = 16
                rerank_n = 100
            }
            .into(),
        );
        let p: VchordrqParams = cfg.params.try_into().unwrap();
        assert_eq!(p.lists, vec![4096, 262144]);
        assert!(!p.residual_quantization);
        assert!(!p.spherical_centroids);
        assert_eq!(p.build_threads, 16);
        assert_eq!(p.rerank_n, 100);
    }

    #[test]
    fn params_parse_kmeans_iterations_and_sampling_factor() {
        let cfg = idx(
            "a",
            toml::toml! {
                lists = [8192]
                kmeans_iterations = 25
                sampling_factor = 512
            }
            .into(),
        );
        let p: VchordrqParams = cfg.params.try_into().unwrap();
        assert_eq!(p.kmeans_iterations, Some(25));
        assert_eq!(p.sampling_factor, Some(512));
    }

    /// Builds the WITH (options = ...) body — verify the TOML structure
    /// matches VectorChord's expected format (top-level keys, then a
    /// [build.internal] table with the partition settings).
    #[test]
    fn options_toml_layout() {
        let backend_params = VchordrqParams {
            lists: vec![1000],
            residual_quantization: true,
            spherical_centroids: true,
            build_threads: 8,
            rerank_n: 200,
            kmeans_iterations: Some(25),
            sampling_factor: Some(512),
            build_pin: None,
            hierarchical_kmeans: false,
            kmeans_dimension: None,
        };
        let body = options_body(&backend_params);

        assert!(body.contains("residual_quantization = true"));
        assert!(body.contains("[build.internal]"));
        assert!(body.contains("lists = [1000]"));
        assert!(body.contains("spherical_centroids = true"));
        assert!(body.contains("build_threads = 8"));
        assert!(body.contains("kmeans_iterations = 25"));
        assert!(body.contains("sampling_factor = 512"));
        assert!(!body.contains("build.pin"));
        assert!(!body.contains("kmeans_algorithm"));
        assert!(!body.contains("kmeans_dimension"));
        // residual_quantization should appear BEFORE [build.internal]
        // — top-level options must not be inside a section.
        let rq_pos = body.find("residual_quantization").unwrap();
        let sec_pos = body.find("[build.internal]").unwrap();
        assert!(rq_pos < sec_pos);
    }

    /// VectorChord's published 100M build: pin, hierarchical k-means,
    /// and a reduced clustering dimension, all outside the older option set.
    #[test]
    fn options_toml_100m_reference() {
        let cfg = idx(
            "a",
            toml::toml! {
                lists = [400, 160000]
                residual_quantization = true
                spherical_centroids = true
                build_threads = 16
                build_pin = 2
                hierarchical_kmeans = true
                kmeans_dimension = 100
                sampling_factor = 64
            }
            .into(),
        );
        let p: VchordrqParams = cfg.params.try_into().unwrap();
        let body = options_body(&p);
        let pin = body.find("build.pin = 2").unwrap();
        let section = body.find("[build.internal]").unwrap();
        assert!(pin < section);
        assert!(body.contains("lists = [400, 160000]"));
        assert!(body.contains("kmeans_algorithm.hierarchical = {}"));
        assert!(body.contains("kmeans_dimension = 100"));
        assert!(body.contains("sampling_factor = 64"));
        assert!(section < body.find("kmeans_algorithm").unwrap());
    }

    #[test]
    fn variant_type_names() {
        assert_eq!(Variant::Plain.type_name(), "vchordrq");
        assert_eq!(Variant::Rabitq8.type_name(), "vchordrq-rabitq8");
        assert_eq!(Variant::Rabitq4Rerank.type_name(), "vchordrq-rabitq4");
    }

    #[test]
    fn variant_plain_has_no_quantization() {
        assert!(Variant::Plain.quantized_type().is_none());
        assert!(Variant::Plain.quantize_fn().is_none());
        assert!(Variant::Plain.order_expr(768).is_none());
        assert_eq!(Variant::Plain.bind_expr(768), "$1");
    }

    /// rabitq8 is an expression index: the order/index expression casts
    /// the quantize result back to `rabitq8(N)` to keep the dimension
    /// typmod, and the `$1` bind quantizes the query vector.
    #[test]
    fn variant_rabitq8_expression_index() {
        assert_eq!(Variant::Rabitq8.quantized_type(), Some("rabitq8"));
        assert_eq!(Variant::Rabitq8.quantize_fn(), Some("quantize_to_rabitq8"));
        assert_eq!(
            Variant::Rabitq8.order_expr(768).as_deref(),
            Some("(quantize_to_rabitq8(v))::rabitq8(768)")
        );
        assert_eq!(
            Variant::Rabitq8.bind_expr(768),
            "quantize_to_rabitq8($1::vector(768))"
        );
    }

    #[test]
    fn variant_rabitq4_expression_index() {
        assert_eq!(Variant::Rabitq4Rerank.quantized_type(), Some("rabitq4"));
        assert_eq!(
            Variant::Rabitq4Rerank.quantize_fn(),
            Some("quantize_to_rabitq4")
        );
        assert_eq!(
            Variant::Rabitq4Rerank.order_expr(768).as_deref(),
            Some("(quantize_to_rabitq4(v))::rabitq4(768)")
        );
    }

    /// The rabitq index target is the parenthesized quantize expression
    /// (an expression index), never a materialized column.
    #[test]
    fn rabitq_index_target_is_expression() {
        let target =
            crate::backend::expr_index::index_target(&Variant::Rabitq8.order_expr(768).unwrap());
        assert_eq!(target, "((quantize_to_rabitq8(v))::rabitq8(768))");
    }
}
