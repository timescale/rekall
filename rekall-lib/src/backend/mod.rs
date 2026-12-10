// Copyright (c) 2026 Tiger Data, Inc.
// Licensed under the PostgreSQL License. See LICENSE for details.

pub mod build_monitor;
pub mod paradedb;
pub mod pg_pinecone;
pub mod pg_vector_type;
pub mod pgvector_encoding;
pub mod pgvector_hnsw;
pub mod pgvector_ivfflat;
pub mod postgres;
pub mod prism;
pub mod search_monitor;
pub mod vchordrq;

use std::collections::HashMap;
use std::time::Instant;

use async_trait::async_trait;
use postgres_types::Type;
use tracing::info;

use crate::config::{ConnectionConfig, IndexConfig, Metric, QueryMode};
use crate::error::{Error, Result};
use crate::metrics::{IndexBuildResult, IndexSetting};
use crate::progress::ProgressTx;

use pg_vector_type::PgVector;
use postgres::PgConnection;

/// Wrap a params-parse failure with the index name and type.
pub(crate) fn invalid_params(idx: &IndexConfig, err: impl std::fmt::Display) -> Error {
    Error::Config(format!(
        "Invalid {} params for '{}': {err}",
        idx.index_type, idx.name
    ))
}

/// One entry in the backend registry. Adding an index means implementing
/// [`IndexBackend`] and appending its constructor here — validation and
/// construction both go through this list.
struct BackendKind {
    type_names: fn() -> &'static [&'static str],
    validate_params: fn(&IndexConfig) -> Result<()>,
    single_index_per_table: fn() -> bool,
}

fn backend_kinds() -> &'static [BackendKind] {
    &[
        BackendKind {
            type_names: prism::PrismBackend::type_names,
            validate_params: prism::PrismBackend::validate_params,
            single_index_per_table: prism::PrismBackend::single_index_per_table,
        },
        BackendKind {
            type_names: pgvector_hnsw::PgvectorHnswBackend::type_names,
            validate_params: pgvector_hnsw::PgvectorHnswBackend::validate_params,
            single_index_per_table: pgvector_hnsw::PgvectorHnswBackend::single_index_per_table,
        },
        BackendKind {
            type_names: pgvector_ivfflat::PgvectorIvfflatBackend::type_names,
            validate_params: pgvector_ivfflat::PgvectorIvfflatBackend::validate_params,
            single_index_per_table:
                pgvector_ivfflat::PgvectorIvfflatBackend::single_index_per_table,
        },
        BackendKind {
            type_names: vchordrq::VchordrqBackend::type_names,
            validate_params: vchordrq::VchordrqBackend::validate_params,
            single_index_per_table: vchordrq::VchordrqBackend::single_index_per_table,
        },
        BackendKind {
            type_names: paradedb::ParadedbBackend::type_names,
            validate_params: paradedb::ParadedbBackend::validate_params,
            single_index_per_table: paradedb::ParadedbBackend::single_index_per_table,
        },
        BackendKind {
            type_names: pg_pinecone::PgPineconeBackend::type_names,
            validate_params: pg_pinecone::PgPineconeBackend::validate_params,
            single_index_per_table: pg_pinecone::PgPineconeBackend::single_index_per_table,
        },
    ]
}

fn kind_for(index_type: &str) -> Result<&'static BackendKind> {
    backend_kinds()
        .iter()
        .find(|k| (k.type_names)().contains(&index_type))
        .ok_or_else(|| Error::UnknownBackend {
            backend_type: index_type.to_string(),
        })
}

/// Reject index params the backend does not implement. Unknown keys are
/// otherwise dropped by serde, so a suite can request a build option and
/// still create the index without it. Called while loading config, before
/// any connection, so `--dry-run` fails the same way a real run does.
pub fn validate_index_params(idx: &IndexConfig) -> Result<()> {
    (kind_for(&idx.index_type)?.validate_params)(idx)
}

/// Reject index sets the table cannot hold at once. Every arm is built
/// before any is searched, so a backend that allows only one index per
/// table can have only one arm that builds; others reuse it through
/// `physical_index`. Called at config load, like `validate_index_params`.
pub fn validate_index_set(indexes: &[IndexConfig]) -> Result<()> {
    for kind in backend_kinds() {
        if !(kind.single_index_per_table)() {
            continue;
        }
        let building: Vec<&str> = indexes
            .iter()
            .filter(|idx| {
                idx.physical_index.is_none()
                    && (kind.type_names)().contains(&idx.index_type.as_str())
            })
            .map(|idx| idx.name.as_str())
            .collect();
        if building.len() > 1 {
            return Err(Error::Config(format!(
                "indexes '{}' are separate {} builds, but it allows only one \
                 index per table. Build one and point the others at it with \
                 physical_index, or run them as separate configs, dropping \
                 the index in between.",
                building.join("', '"),
                (kind.type_names)().join("/"),
            )));
        }
    }
    Ok(())
}

/// Standard constructor flow for every PG-backed index: parse params
/// out of `idx.params`, build a `PgConnection` with the cancel
/// registry attached, hand both off to `build` to assemble `Self`,
/// then call the trait-default `connect()` to wire up the connection
/// and prepare the search statement.
///
/// Each backend's `create()` typically reduces to a single call to
/// this helper plus a closure that places `pg` / `name` / `params`
/// (and any extra fields like vchordrq's `variant`) into its struct.
#[allow(clippy::too_many_arguments)]
pub async fn create_pg_backend<P, B, F>(
    conn: &ConnectionConfig,
    table: &str,
    dim: u32,
    metric: Metric,
    idx: &IndexConfig,
    cancel_registry: Option<&crate::CancelRegistry>,
    type_name: &str,
    build: F,
) -> Result<B>
where
    P: serde::de::DeserializeOwned,
    B: IndexBackend,
    F: FnOnce(PgConnection, String, P) -> B,
{
    let params: P = idx.params.clone().try_into().map_err(|e| {
        Error::Config(format!(
            "Invalid {type_name} params for '{}': {e}",
            idx.name
        ))
    })?;
    let mut pg = PgConnection::new(conn, table, dim, metric);
    if let Some(cr) = cancel_registry {
        pg.set_cancel_registry(cr.clone());
    }
    pg.set_build_gucs(idx.gucs.clone());
    pg.set_physical_index(idx.physical_index.clone());
    let mut backend = build(pg, idx.name.clone(), params);
    backend.connect().await?;
    Ok(backend)
}

/// Generates the three identical field-getter impls (`pg`, `pg_mut`,
/// `index_name`) for any backend struct that has `pg: PgConnection`
/// and `name: String` fields. Invoke inside the `impl IndexBackend
/// for ...` block.
macro_rules! pg_backend_field_accessors {
    () => {
        fn pg(&self) -> &$crate::backend::postgres::PgConnection {
            &self.pg
        }

        fn pg_mut(&mut self) -> &mut $crate::backend::postgres::PgConnection {
            &mut self.pg
        }

        fn index_name(&self) -> &str {
            &self.name
        }
    };
}
pub(crate) use pg_backend_field_accessors;

/// Trait every PostgreSQL-backed vector index implements.
///
/// Backends are minimal: they declare identity (`type_name`,
/// `index_name`, `pg`), index shape (`index_method`, `opclass`,
/// optional `index_options`), and — when applicable — derived-column
/// info and a custom search statement. All boilerplate (CREATE INDEX
/// assembly + DROP + size/exists probes + GUC set/validate +
/// SELECT id FROM t ORDER BY v <op> $1 LIMIT $2 search statement +
/// EXPLAIN-based plan validation) is provided by default impls.
///
/// Hooks for derived-column workflows (halfvec, bit, rabitq{4,8}, ...):
///   - `derived_column()` + `derived_column_type()` +
///     `derive_from_v_expr()`: drive the default `build_index` to call
///     `PgConnection::ensure_derived_column` before CREATE INDEX, and
///     the default `drop_index` to drop the column afterwards.
///   - `query_column()` + `query_bind()`: customize the search SQL
///     template (`SELECT id FROM t ORDER BY <col> <op> <bind> LIMIT $2`)
///     so the standard query path can target a derived column with a
///     casted bind expression. Default plan validation is skipped
///     unless both are at their defaults (`v` and `$1`).
///   - `custom_search_sql()`: escape hatch for query shapes that don't
///     fit the standard template (e.g. rabitq4-rerank's candidate
///     subquery).
#[async_trait]
pub trait IndexBackend: Send + Sync {
    fn type_name(&self) -> &str;

    /// `type` values in an index config that this backend handles.
    /// Associated so config load can dispatch without a connection.
    fn type_names() -> &'static [&'static str]
    where
        Self: Sized;

    /// Reject `[index.params]` this backend does not implement. Associated
    /// for the same reason: it runs at config load, before `connect`.
    fn validate_params(idx: &IndexConfig) -> Result<()>
    where
        Self: Sized;

    /// Whether the extension refuses a second index of its kind on a table
    /// (see [`validate_index_set`]). Default: no limit.
    fn single_index_per_table() -> bool
    where
        Self: Sized,
    {
        false
    }

    fn index_name(&self) -> &str;

    fn pg(&self) -> &PgConnection;

    fn pg_mut(&mut self) -> &mut PgConnection;

    /// PG extensions this backend depends on, in dependency order.
    /// Used by `connect()` to issue `CREATE EXTENSION IF NOT EXISTS`
    /// for each and `LOAD` the last (the primary extension whose
    /// operators we need at query time). Returning `&'static [...]`
    /// keeps the value detached from `&self` so the default `connect`
    /// can hold it across a mutable re-borrow.
    fn extensions(&self) -> &'static [&'static str];

    /// Distance operator used in `ORDER BY v <op> $1`. Static so the
    /// default `connect` doesn't tie the value to `&self`.
    fn order_op(&self) -> &'static str;

    /// Access method name used in `CREATE INDEX ... USING <method>`.
    /// e.g. "hnsw", "prism", "vchordrq".
    fn index_method(&self) -> &str;

    /// Operator class for `CREATE INDEX (col <opclass>)`. Depends on
    /// the column type and the dataset metric.
    fn opclass(&self) -> &str;

    /// Key-value pairs for the `CREATE INDEX ... WITH (...)` clause.
    /// Values are pre-formatted SQL (so `("m", "16")` becomes
    /// `m = 16`, and `("options", "$$<toml>$$")` becomes
    /// `options = $$<toml>$$`). Default: empty (no WITH clause).
    fn index_options(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    /// Params summary embedded in the `IndexBuildResult`. Default: `{}`.
    fn build_params_json(&self) -> serde_json::Value {
        serde_json::json!({})
    }

    /// A short data-type/variant descriptor recorded on each `SearchResult`
    /// to separate Pareto series within one index family (e.g. pgvector's
    /// `bit` vs `halfvec` vs full `vector`). `None` groups the backend under
    /// its bare algorithm family. Default: `None`.
    fn data_type_label(&self) -> Option<String> {
        None
    }

    /// Derived column to drop alongside the index, if any. Default: none.
    fn derived_column(&self) -> Option<&str> {
        None
    }

    /// PG type declaration for the derived column, e.g. `"halfvec(768)"`.
    /// Must be `Some` when `derived_column` is `Some`.
    fn derived_column_type(&self) -> Option<String> {
        None
    }

    /// SQL expression that populates the derived column from `v`,
    /// e.g. `"v::halfvec(768)"` or `"quantize_to_rabitq8(v)"`. Must be
    /// `Some` when `derived_column` is `Some`.
    fn derive_from_v_expr(&self) -> Option<String> {
        None
    }

    /// The column or expression to index, placed in
    /// `CREATE INDEX ... (<target> <opclass>)`. Default: the derived
    /// column if any, else `v`. Expression indexes (e.g. pgvector's
    /// `binary_quantize(v)::bit(N)`) return the parenthesized expression
    /// `(...)` so the emitted DDL is `((<expr>) <opclass>)`.
    fn index_target(&self) -> String {
        self.derived_column().unwrap_or("v").to_string()
    }

    /// Column expression in the standard search query's
    /// `ORDER BY <col> <op> <bind>`. Default: `v` (the loaded vector).
    /// Backends indexing a derived column return its name.
    fn query_column(&self) -> &'static str {
        "v"
    }

    /// Bind expression for `$1` in the search query. Default: `"$1"`
    /// (parameter is a `vector` with no cast). Backends using a
    /// different column type return e.g.
    /// `"($1::vector(768))::halfvec(768)"` so the bound vector is
    /// cast to the column's type.
    fn query_bind(&self) -> String {
        "$1".to_string()
    }

    /// Override the entire search SQL plus its extra parameter types
    /// (beyond the implicit `[vector, INT8]`). Used by query shapes
    /// that don't fit the standard
    /// `SELECT id FROM t ORDER BY <col> <op> <bind> LIMIT $2`
    /// template — e.g. vchordrq's rabitq4-rerank, which wraps a
    /// candidate-pool subquery and binds a third `$3` LIMIT.
    fn custom_search_sql(&self) -> Option<(String, Vec<Type>)> {
        None
    }

    /// Fail before `CREATE INDEX` when the table as it stands cannot take
    /// this index, with an error that says how to fix it. Default: no check.
    async fn check_can_build(&self) -> Result<()> {
        Ok(())
    }

    /// What the finished build produced, as the extension reports it,
    /// recorded as `IndexBuildResult::index_layout`. Default: nothing.
    async fn index_layout(&self) -> Result<Option<serde_json::Value>> {
        Ok(None)
    }

    /// Wire up the PG connection. Reads `extensions()`, `order_op()`,
    /// `query_column()`, `query_bind()`, and `custom_search_sql()` off
    /// `self` to (1) CREATE EXTENSION + LOAD, and (2) prepare the
    /// search statement that backs `query()` and `validate_query_plan()`.
    ///
    /// Backends call this from their `create()` after building `Self`
    /// with all fields populated.
    async fn connect(&mut self) -> Result<()> {
        let order_op = self.order_op();
        let extensions = self.extensions();
        let column = self.query_column();
        let bind = self.query_bind();
        let custom = self.custom_search_sql();
        let table = self.pg().table_name.clone();
        let derived = (
            self.derived_column().map(str::to_string),
            self.derived_column_type(),
            self.derive_from_v_expr(),
        );

        self.pg_mut().connect_with_setup(extensions).await?;

        // Ensure the derived column exists before preparing a search
        // statement that references it. PG resolves identifiers at
        // PREPARE time, so the column has to be there even if no
        // query has run yet. `ensure_derived_column` is idempotent
        // — re-running it from build_index is a no-op.
        if let (Some(col), Some(ty), Some(expr)) = derived {
            self.pg().ensure_derived_column(&col, &ty, &expr).await?;
        }

        let (sql, extra) = custom.unwrap_or_else(|| {
            (
                format!("SELECT id FROM {table} ORDER BY {column} {order_op} {bind} LIMIT $2"),
                Vec::new(),
            )
        });
        let stmt = self.pg().prepare_vector_search(&sql, &extra).await?;
        self.pg_mut().install_query_stmt(stmt, order_op);
        Ok(())
    }

    /// Build the index. Default impl assembles
    /// `CREATE INDEX ON t USING <method> (col <opclass>) WITH (...)`
    /// from `index_method`/`opclass`/`index_options`, ensuring the
    /// derived column exists first when applicable. Backends usually
    /// don't override this; the rabitq4-rerank case in vchordrq is the
    /// kind of exception where override is fine.
    async fn build_index(&self) -> Result<IndexBuildResult> {
        // A physical_index arm never builds: reaching here means the
        // referenced index does not exist, which is a config error --
        // building would create a duplicate under the shared name.
        if let Some(phys) = &self.pg().physical_index {
            return Err(Error::Config(format!(
                "'{}' reuses the physical index of '{phys}', which does \
                 not exist -- build that config first",
                self.index_name(),
            )));
        }

        self.check_can_build().await?;

        if let (Some(col), Some(ty), Some(expr)) = (
            self.derived_column(),
            self.derived_column_type(),
            self.derive_from_v_expr(),
        ) {
            self.pg().ensure_derived_column(col, &ty, &expr).await?;
        }

        let sql = build_create_index_sql(
            &self.pg().index_sql_name(self.index_name()),
            &self.pg().table_name,
            self.index_method(),
            &self.index_target(),
            self.opclass(),
            &self.index_options(),
        );

        // Apply build-session GUCs (e.g. max_parallel_maintenance_workers)
        // on the same connection that runs CREATE INDEX, so they take
        // effect for this build.
        self.pg().apply_build_gucs().await?;

        info!("Building {} index: {sql}", self.type_name());

        if let Some(ref tx) = self.pg().progress {
            let _ = tx.send(crate::progress::ProgressEvent::IndexBuildStart {
                index_name: self.index_name().to_string(),
            });
        }

        let monitor = build_monitor::BuildMonitor::new(&self.pg().dsn).await;
        let progress_tx = self.pg().progress.clone();
        let build_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let monitor_done = build_done.clone();
        let monitor_handle = monitor.map(|m| {
            tokio::spawn(async move {
                m.monitor_until_done(progress_tx.as_ref(), monitor_done)
                    .await
            })
        });

        let start = Instant::now();
        let build_res = self.pg().client().execute(&sql, &[]).await;
        let build_time = start.elapsed();
        build_done.store(true, std::sync::atomic::Ordering::Release);

        // Always stop the monitor before returning. On success, await it (it
        // ends once the build leaves pg_stat_progress_create_index, or at its
        // next poll if the build was over before it ever saw it). On
        // failure, ABORT it: a build that errors before it ever appears there
        // (e.g. a shared-memory allocation failure at setup) never sets the
        // monitor's `started` flag, so monitor_until_done would loop forever —
        // and because it holds a clone of the progress-channel sender, that
        // would keep the run's progress receiver open and hang the entire run
        // instead of surfacing the build error. Aborting drops that sender.
        let monitor_result = match monitor_handle {
            Some(handle) if build_res.is_ok() => handle.await.ok(),
            Some(handle) => {
                handle.abort();
                None
            }
            None => None,
        };

        build_res?;

        if let Some(ref tx) = self.pg().progress {
            let _ = tx.send(crate::progress::ProgressEvent::IndexBuildEnd {
                index_name: self.index_name().to_string(),
                elapsed_secs: build_time.as_secs_f64(),
            });
        }
        let peak_workers = monitor_result.as_ref().map(|m| m.peak_workers).unwrap_or(0);

        let size = self.index_size().await?;
        // The index is built at this point; a failed probe of its layout
        // must not discard the build result.
        let index_layout = self.index_layout().await.unwrap_or_else(|e| {
            tracing::warn!("Cannot read the layout of '{}': {e}", self.index_name());
            None
        });
        let index_settings = self.recorded_index_settings().await;

        Ok(IndexBuildResult {
            index_name: self.index_name().to_string(),
            index_type: self.type_name().to_string(),
            params: self.build_params_json(),
            build_time,
            index_size_bytes: size,
            parallel_workers: peak_workers,
            create_sql: Some(sql),
            cache: None, // stamped by the orchestrator that applied the policy
            build_gucs: serde_json::to_value(&self.pg().build_gucs)
                .unwrap_or(serde_json::Value::Null),
            monitor: monitor_result,
            index_layout,
            index_settings,
        })
    }

    async fn drop_index(&self) -> Result<()> {
        // Never drop through a physical_index arm: the index belongs to
        // the referenced config (and possibly other arms sharing it).
        if let Some(phys) = &self.pg().physical_index {
            tracing::warn!(
                "'{}' shares the physical index of '{phys}'; skipping drop",
                self.index_name(),
            );
            return Ok(());
        }

        let idx_name = self.pg().index_sql_name(self.index_name());
        self.pg()
            .client()
            .execute(&format!("DROP INDEX IF EXISTS {idx_name}"), &[])
            .await?;
        if let Some(col) = self.derived_column() {
            self.pg().drop_derived_column(col).await?;
        }
        Ok(())
    }

    async fn index_size(&self) -> Result<u64> {
        let idx_name = self.pg().index_sql_name(self.index_name());
        let row = self
            .pg()
            .client()
            .query_one(&format!("SELECT pg_relation_size('{idx_name}')"), &[])
            .await?;
        let size: i64 = row.get(0);
        Ok(size as u64)
    }

    /// The settings the built index actually uses, recorded as
    /// `IndexBuildResult::index_settings`. Default: its explicit options.
    /// Backends whose extension reports automatic, default or calibrated
    /// values add those (see `merge_settings`).
    async fn index_settings(&self) -> Result<Vec<IndexSetting>> {
        self.pg().explicit_index_options(self.index_name()).await
    }

    /// `index_settings`, falling back to the explicit options when the
    /// extension cannot report them (e.g. a version without the function).
    /// Never fails: the index is built, and a missing record must not
    /// discard it.
    async fn recorded_index_settings(&self) -> Option<Vec<IndexSetting>> {
        let name = self.index_name();
        let err = match self.index_settings().await {
            Ok(settings) => return Some(settings),
            Err(e) => e,
        };
        tracing::warn!("Cannot read the settings of '{name}' from its extension: {err}");
        self.pg()
            .explicit_index_options(name)
            .await
            .inspect_err(|e| tracing::warn!("Cannot read the options of '{name}': {e}"))
            .ok()
    }

    async fn index_exists(&self) -> Result<bool> {
        let idx_name = self.pg().index_sql_name(self.index_name());
        let row = self
            .pg()
            .client()
            .query_one(
                "SELECT EXISTS(
                    SELECT 1 FROM pg_indexes
                    WHERE tablename = $1 AND indexname = $2
                )",
                &[&self.pg().table_name, &idx_name],
            )
            .await?;
        Ok(row.get(0))
    }

    async fn set_search_params(&self, params: &HashMap<String, toml::Value>) -> Result<()> {
        self.pg().set_gucs(params).await
    }

    async fn validate_search_params(
        &self,
        params: &HashMap<String, Vec<toml::Value>>,
    ) -> Result<()> {
        self.pg().validate_gucs(params).await
    }

    async fn query(&self, vector: &[f32], k: usize) -> Result<Vec<i64>> {
        let k_i64 = k as i64;
        let rows = self
            .pg()
            .client()
            .query(self.pg().query_stmt(), &[&PgVector(vector), &k_i64])
            .await?;
        Ok(rows.iter().map(|r| r.get::<_, i64>(0)).collect())
    }

    async fn validate_query_plan(&self, sample_vector: &[f32], k: usize) -> Result<()> {
        // The default EXPLAIN check assumes the standard shape
        // (`ORDER BY v <op> $1`). Skip when the backend uses a derived
        // column, a casted bind, or a fully custom SQL.
        let standard_shape = self.custom_search_sql().is_none()
            && self.query_column() == "v"
            && self.query_bind() == "$1";
        if standard_shape {
            self.pg()
                .validate_query_plan(self.index_name(), sample_vector, k)
                .await?;
        }
        Ok(())
    }
}

/// Explicit options followed by what the extension reports about the
/// settings that were not set explicitly.
pub(crate) fn merge_settings(
    explicit: Vec<IndexSetting>,
    reported: Vec<IndexSetting>,
) -> Vec<IndexSetting> {
    let unset: Vec<IndexSetting> = reported
        .into_iter()
        .filter(|r| !explicit.iter().any(|e| e.name == r.name))
        .collect();
    let mut merged = explicit;
    merged.extend(unset);
    merged
}

#[derive(Default)]
pub struct BackendRegistry;

impl BackendRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        conn: &ConnectionConfig,
        table: &str,
        dimension: u32,
        metric: Metric,
        index_config: &IndexConfig,
        cancel_registry: Option<&crate::CancelRegistry>,
        query_mode: QueryMode,
        progress: Option<ProgressTx>,
    ) -> Result<Box<dyn IndexBackend>> {
        let mut backend: Box<dyn IndexBackend> = match index_config.index_type.as_str() {
            "prism" => {
                let b = prism::PrismBackend::create(
                    conn,
                    table,
                    dimension,
                    metric,
                    index_config,
                    cancel_registry,
                )
                .await?;
                Box::new(b)
            }
            "pgvector-hnsw" => {
                let b = pgvector_hnsw::PgvectorHnswBackend::create(
                    conn,
                    table,
                    dimension,
                    metric,
                    index_config,
                    cancel_registry,
                    query_mode,
                )
                .await?;
                Box::new(b)
            }
            "pgvector-ivfflat" => {
                let b = pgvector_ivfflat::PgvectorIvfflatBackend::create(
                    conn,
                    table,
                    dimension,
                    metric,
                    index_config,
                    cancel_registry,
                    query_mode,
                )
                .await?;
                Box::new(b)
            }
            "pg_pinecone" => {
                let b = pg_pinecone::PgPineconeBackend::create(
                    conn,
                    table,
                    dimension,
                    metric,
                    index_config,
                    cancel_registry,
                )
                .await?;
                Box::new(b)
            }
            "paradedb" => {
                let b = paradedb::ParadedbBackend::create(
                    conn,
                    table,
                    dimension,
                    metric,
                    index_config,
                    cancel_registry,
                )
                .await?;
                Box::new(b)
            }
            t @ ("vchordrq" | "vchordrq-rabitq8" | "vchordrq-rabitq4") => {
                let variant = match t {
                    "vchordrq" => vchordrq::Variant::Plain,
                    "vchordrq-rabitq8" => vchordrq::Variant::Rabitq8,
                    "vchordrq-rabitq4" => vchordrq::Variant::Rabitq4Rerank,
                    _ => unreachable!(),
                };
                let b = vchordrq::VchordrqBackend::create(
                    conn,
                    table,
                    dimension,
                    metric,
                    index_config,
                    cancel_registry,
                    variant,
                )
                .await?;
                Box::new(b)
            }
            other => {
                return Err(Error::UnknownBackend {
                    backend_type: other.to_string(),
                })
            }
        };
        if let Some(tx) = progress {
            backend.pg_mut().set_progress(tx);
        }
        Ok(backend)
    }
}

/// Assemble a `CREATE INDEX` SQL statement. Pure function used by the
/// trait-default `build_index`; factored out so the formatting logic
/// is testable without a live PG connection.
fn build_create_index_sql(
    idx_name: &str,
    table: &str,
    method: &str,
    column: &str,
    opclass: &str,
    options: &[(&'static str, String)],
) -> String {
    let with_clause = if options.is_empty() {
        String::new()
    } else {
        let body = options
            .iter()
            .map(|(k, v)| format!("{k} = {v}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" WITH ({body})")
    };
    format!("CREATE INDEX {idx_name} ON {table} USING {method} ({column} {opclass}){with_clause}")
}

/// Shared helpers for *expression-index* quantized encodings — used by
/// both the pgvector (`halfvec`/`bit`) and vchordrq (`rabitq4`/`rabitq8`)
/// backends. The index is built over a quantize expression on `v` (e.g.
/// `binary_quantize(v)::bit(N)` or `(quantize_to_rabitq8(v))::rabitq8(N)`)
/// rather than a materialized column, so the shared rekall table is never
/// modified and other backends on the same table see the schema they
/// expect.
///
/// Each backend supplies the encoding-specific strings (`order_expr` over
/// `v`, the `$1` `bind` cast, and the index `order_op`); the query *shapes*
/// — expression-index target, single-stage scan, and two-stage rerank —
/// are common and live here.
pub(crate) mod expr_index {
    /// Parenthesized target for `CREATE INDEX ... ((<order_expr>) <opclass>)`.
    /// The parens are what make PG treat it as an expression index.
    pub(crate) fn index_target(order_expr: &str) -> String {
        format!("({order_expr})")
    }

    /// Single-stage quantized search: order directly by the quantized
    /// distance. Binds `$1` (query vector) and `$2` (`LIMIT`).
    pub(crate) fn search_sql(table: &str, order_expr: &str, order_op: &str, bind: &str) -> String {
        format!("SELECT id FROM {table} ORDER BY {order_expr} {order_op} {bind} LIMIT $2")
    }

    /// Two-stage rerank quantized search: over-fetch `$3` candidates by the
    /// quantized distance, then reorder that pool by exact `full_op`
    /// distance on full-precision `v`. Binds `$1` (query vector), `$2`
    /// (`LIMIT`), and `$3` (candidate-pool size).
    pub(crate) fn rerank_sql(
        table: &str,
        order_expr: &str,
        order_op: &str,
        bind: &str,
        full_op: &str,
    ) -> String {
        format!(
            "SELECT id FROM ( \
                 SELECT id, v FROM {table} \
                 ORDER BY {order_expr} {order_op} {bind} \
                 LIMIT $3 \
             ) candidates \
             ORDER BY v {full_op} $1 \
             LIMIT $2"
        )
    }
}

/// Shared interface for data loading (PG backends share this via PgConnection).
#[async_trait]
pub trait DataLoader: Send + Sync {
    async fn table_exists(&self) -> Result<bool>;
    async fn row_count(&self) -> Result<u64>;
    async fn create_table(&self) -> Result<()>;
    async fn create_meta_tables(&self) -> Result<()>;

    /// Load vectors from a channel of chunks. The caller is responsible for
    /// streaming chunks from the dataset reader (in a blocking thread) into
    /// the provided channel receiver.
    async fn load_data(
        &self,
        total: u64,
        chunk_rx: &mut tokio::sync::mpsc::Receiver<Result<crate::dataset::VectorChunk>>,
        progress: &ProgressTx,
    ) -> Result<u64>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_settings_keeps_explicit_options_and_adds_unset_ones() {
        let explicit = vec![IndexSetting::new("target_recall", "0.9", "option")];
        let reported = vec![
            IndexSetting::new("target_recall", "0.8999999761581421", "calibrated"),
            IndexSetting::new("nprobe", "12", "calibrated"),
        ];
        assert_eq!(
            merge_settings(explicit, reported),
            vec![
                IndexSetting::new("target_recall", "0.9", "option"),
                IndexSetting::new("nprobe", "12", "calibrated"),
            ]
        );
    }

    fn arm(name: &str, index_type: &str, physical_index: Option<&str>) -> IndexConfig {
        IndexConfig {
            name: name.to_string(),
            index_type: index_type.to_string(),
            params: toml::Value::Table(Default::default()),
            gucs: Default::default(),
            table_parallel_workers: None,
            physical_index: physical_index.map(str::to_string),
        }
    }

    #[test]
    fn two_building_paradedb_arms_are_rejected() {
        let err = validate_index_set(&[
            arm("pdb-a", "paradedb", None),
            arm("hnsw", "pgvector-hnsw", None),
            arm("pdb-b", "paradedb", None),
        ])
        .unwrap_err()
        .to_string();
        assert!(err.contains("'pdb-a', 'pdb-b'"), "{err}");
        assert!(err.contains("physical_index"), "{err}");
    }

    #[test]
    fn paradedb_arm_sharing_a_build_is_accepted() {
        validate_index_set(&[
            arm("pdb-a", "paradedb", None),
            arm("pdb-a-probe", "paradedb", Some("pdb-a")),
        ])
        .unwrap();
    }

    #[test]
    fn several_arms_of_other_backends_are_accepted() {
        validate_index_set(&[
            arm("hnsw-a", "pgvector-hnsw", None),
            arm("hnsw-b", "pgvector-hnsw", None),
            arm("pdb", "paradedb", None),
        ])
        .unwrap();
    }

    #[test]
    fn create_index_sql_no_options_omits_with_clause() {
        let sql = build_create_index_sql(
            "idx_rekall_t_hnsw",
            "t",
            "hnsw",
            "v",
            "vector_cosine_ops",
            &[],
        );
        assert_eq!(
            sql,
            "CREATE INDEX idx_rekall_t_hnsw ON t USING hnsw (v vector_cosine_ops)"
        );
    }

    #[test]
    fn create_index_sql_emits_with_clause_for_options() {
        let sql = build_create_index_sql(
            "idx_rekall_t_hnsw",
            "t",
            "hnsw",
            "v",
            "vector_cosine_ops",
            &[
                ("m", "16".to_string()),
                ("ef_construction", "200".to_string()),
            ],
        );
        assert_eq!(
            sql,
            "CREATE INDEX idx_rekall_t_hnsw ON t USING hnsw (v vector_cosine_ops) \
             WITH (m = 16, ef_construction = 200)"
        );
    }

    #[test]
    fn create_index_sql_uses_derived_column() {
        let sql = build_create_index_sql(
            "idx_rekall_t_halfvec",
            "t",
            "hnsw",
            "v_half",
            "halfvec_cosine_ops",
            &[("m", "16".to_string())],
        );
        assert!(sql.contains("(v_half halfvec_cosine_ops)"));
        assert!(!sql.contains(" v "));
    }

    #[test]
    fn create_index_sql_preserves_dollar_quoted_options_value() {
        // vchordrq packs its TOML config inside a single $$...$$ option.
        let toml_body = "residual_quantization = true\n[build.internal]\nlists = [1000]\n";
        let sql = build_create_index_sql(
            "idx_rekall_t_vchord",
            "t",
            "vchordrq",
            "v",
            "vector_cosine_ops",
            &[("options", format!("$${toml_body}$$"))],
        );
        assert!(sql.contains("WITH (options = $$residual_quantization"));
        assert!(sql.contains("lists = [1000]\n$$)"));
    }
}
