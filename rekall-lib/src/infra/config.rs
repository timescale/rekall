// Copyright (c) 2026 Tiger Data, Inc.
// Licensed under the PostgreSQL License. See LICENSE for details.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

fn default_provider() -> String {
    "aws".to_string()
}

fn default_region() -> String {
    "us-east-1".to_string()
}

fn default_instance_type() -> String {
    "r7g.2xlarge".to_string()
}

fn default_disk_size() -> u32 {
    1000
}

fn default_pg_version() -> u32 {
    18
}

fn default_name_prefix() -> String {
    "rekall".to_string()
}

fn default_pg_port() -> u16 {
    5432
}

fn default_ubuntu_version() -> String {
    "26.04".to_string()
}

fn default_git_ref() -> String {
    "main".to_string()
}

/// Spot instances are the default: they cost ~60-80% less than on-demand
/// and run the same hardware, so benchmark numbers are comparable. Set
/// `spot = false` in a config that will be driven by `infra resize`.
fn default_spot() -> bool {
    true
}

/// `maintenance_work_mem` in MB: 40% of RAM, floored at 256 MB.
///
/// The 40% is a ceiling as much as a target -- pgvector's parallel HNSW build
/// places its graph in a DSM segment, and DSM comes out of /dev/shm, which is
/// 50% of RAM. Going above 2*RAM/5 reintroduced "could not resize shared
/// memory segment: No space left on device".
fn maintenance_work_mem_mb(ram_gb: u32) -> u32 {
    ((ram_gb as u64 * 1024 * 2 / 5) as u32).max(256)
}

/// Parse a PG memory-size string (e.g. "8GB", "256MB", "1024kB") into bytes.
/// PG accepts kB/MB/GB/TB suffixes, case-insensitive. Bare numbers are treated
/// as bytes per PG convention.
fn parse_size_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    let upper = s.to_ascii_uppercase();
    let (num_part, mult): (&str, u64) = if let Some(n) = upper.strip_suffix("TB") {
        (&s[..n.len()], 1024u64.pow(4))
    } else if let Some(n) = upper.strip_suffix("GB") {
        (&s[..n.len()], 1024u64.pow(3))
    } else if let Some(n) = upper.strip_suffix("MB") {
        (&s[..n.len()], 1024u64.pow(2))
    } else if let Some(n) = upper.strip_suffix("KB") {
        (&s[..n.len()], 1024)
    } else {
        (s, 1)
    };
    num_part.trim().parse::<u64>().ok().map(|n| n * mult)
}

/// Path to the machine-wide infra defaults (`~/.config/rekall/infra.toml`).
///
/// Same flat format as a committed instance file, so a field can be moved
/// between the two by copy-paste. Kept separate from `config.toml` (which
/// configures benchmark runs) because these settings describe the AWS
/// account and SSH identity, not a workload.
pub fn global_infra_config_path() -> std::path::PathBuf {
    dirs::config_dir()
        .map(|d| d.join("rekall/infra.toml"))
        .unwrap_or_else(|| std::path::PathBuf::from("~/.config/rekall/infra.toml"))
}

/// Machine-wide infra defaults as a raw TOML table, empty when absent.
///
/// A malformed file warns rather than failing: these are defaults, and a
/// stray character in an optional file should not make every instance
/// config unloadable.
fn global_infra_defaults() -> toml::Value {
    let path = global_infra_config_path();
    let Ok(content) = std::fs::read_to_string(&path) else {
        return toml::Value::Table(toml::map::Map::new());
    };
    match toml::from_str::<toml::Value>(&content) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Ignoring malformed {}: {e}", path.display());
            toml::Value::Table(toml::map::Map::new())
        }
    }
}

fn deep_merge(base: &mut toml::Value, overlay: toml::Value) {
    match (base.as_table_mut(), overlay) {
        (Some(base_table), toml::Value::Table(overlay_table)) => {
            for (key, overlay_val) in overlay_table {
                if let Some(base_val) = base_table.get_mut(&key) {
                    deep_merge(base_val, overlay_val);
                } else {
                    base_table.insert(key, overlay_val);
                }
            }
        }
        (_, overlay) => {
            *base = overlay;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InfraConfig {
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default = "default_region")]
    pub region: String,
    #[serde(default = "default_instance_type")]
    pub instance_type: String,
    #[serde(default = "default_disk_size")]
    pub disk_size_gb: u32,
    #[serde(default)]
    pub disk_iops: Option<u32>,
    #[serde(default)]
    pub disk_throughput: Option<u32>,
    /// Launch as an EC2 Spot instance for ~60-80% lower cost. **Defaults to
    /// true** -- Spot is the same hardware as on-demand, so benchmark
    /// numbers are comparable, and one-shot runs are the common case. The
    /// tradeoff: AWS can reclaim the instance with a two-minute warning, in
    /// which case it is terminated (one-time request, not stopped) and the
    /// run must be redone.
    ///
    /// Set `spot = false` when you need `infra resize`: a Spot instance
    /// cannot be stopped or have its type changed, so the resize (stop ->
    /// modify type -> start) fails with a clear error. A build ladder that
    /// resizes down the rungs must therefore run on-demand.
    #[serde(default = "default_spot")]
    pub spot: bool,
    /// Optional Spot max price per hour in USD (e.g. "0.10"). Omit to cap
    /// at the on-demand price, which is AWS's default and almost always
    /// what you want -- a lower cap only raises the chance the request is
    /// unfulfillable or interrupted, for a saving Spot already provides.
    #[serde(default)]
    pub spot_max_price: Option<String>,
    #[serde(default = "default_pg_version")]
    pub pg_version: u32,
    #[serde(default = "default_pg_port")]
    pub pg_port: u16,
    /// Ubuntu LTS version for the AMI (e.g., "24.04", "26.04").
    /// Defaults to the latest LTS (26.04 "resolute"). Pinning an older
    /// version changes the kernel/glibc/compiler baseline and can shift
    /// benchmark numbers, so hold it fixed across a comparison.
    #[serde(default = "default_ubuntu_version")]
    pub ubuntu_version: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub pg_config: HashMap<String, String>,
    /// Enable huge pages: pre-allocates kernel huge-page pool sized to
    /// shared_buffers, disables THP, and sets PG `huge_pages = on`.
    /// Reduces TLB pressure for vector-index workloads on large
    /// shared_buffers but reserves the pool from normal RAM regardless
    /// of PG usage — so leave off if you want a fair A/B comparison.
    #[serde(default)]
    pub huge_pages: bool,
    /// Swap size in GB on NVMe instance store. Requires an instance
    /// type with local NVMe (e.g. r7gd, m7gd, i4i). The provisioning
    /// script auto-discovers the ephemeral device and creates a
    /// swapfile on it. Ignored if no instance store is found.
    /// vm.swappiness is set to 1 so swap only activates under memory
    /// pressure. Set to 0 or omit to disable.
    #[serde(default)]
    pub swap_gb: u32,
    /// Put the PostgreSQL data directory on the local NVMe instance
    /// store (i4i/c6id/... families). Ephemeral by nature -- survives
    /// reboots, not stops -- which matches the published disk-oriented
    /// benchmark setups this exists to reproduce (the dataset is
    /// reloaded per benchmark anyway). Default false: PGDATA stays on
    /// the EBS root volume.
    #[serde(default)]
    pub pg_on_instance_store: bool,
    #[serde(default)]
    pub rekall: Option<GitSourceConfig>,
    #[serde(default)]
    pub pg_vectorsearch: Option<GitSourceConfig>,
    #[serde(default)]
    pub pgvector: Option<ExtVersionConfig>,
    #[serde(default)]
    pub vectorchord: Option<ExtVersionConfig>,
    /// pg_pinecone release to build from source when `extensions` lists
    /// `pg_pinecone`. The version selects the `v<version>` tag.
    #[serde(default)]
    pub pg_pinecone: Option<ExtVersionConfig>,
    /// pg_search release to install when `extensions` has "paradedb".
    #[serde(default)]
    pub paradedb: Option<ExtVersionConfig>,
    /// Path to the user's SSH public key for instance access.
    /// Uploaded to AWS for the key pair. The corresponding private key
    /// (same path without .pub) is used locally for SSH connections.
    /// Required for `infra up`, but optional in config parsing so that
    /// the value can live in a gitignored .local.toml override.
    #[serde(default)]
    pub ssh_key: Option<String>,
    /// S3 bucket for datasets. Used to scope the IAM policy template.
    #[serde(default)]
    pub s3_bucket: Option<String>,
    /// S3 bucket the publish step writes run archives to. Scopes the IAM
    /// policy's write permission. Defaults to `rekall-bench`; keep it in sync
    /// with `[publish].s3_bucket` in the benchmark config.
    #[serde(default)]
    pub results_bucket: Option<String>,
    /// Pre-created IAM instance profile name. If set, rekall uses this
    /// instead of creating IAM resources (which requires iam:CreateRole).
    /// Generate the template with `rekall infra iam-policy`.
    #[serde(default)]
    pub iam_instance_profile: Option<String>,
    #[serde(default = "default_name_prefix")]
    pub name_prefix: String,
}

impl Default for InfraConfig {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            region: default_region(),
            instance_type: default_instance_type(),
            disk_size_gb: default_disk_size(),
            disk_iops: None,
            disk_throughput: None,
            spot: default_spot(),
            spot_max_price: None,
            pg_version: default_pg_version(),
            pg_port: default_pg_port(),
            ubuntu_version: default_ubuntu_version(),
            extensions: Vec::new(),
            pg_config: HashMap::new(),
            huge_pages: false,
            swap_gb: 0,
            pg_on_instance_store: false,
            rekall: None,
            pg_vectorsearch: None,
            pgvector: None,
            vectorchord: None,
            pg_pinecone: None,
            paradedb: None,
            ssh_key: None,
            s3_bucket: None,
            results_bucket: None,
            iam_instance_profile: None,
            name_prefix: default_name_prefix(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtVersionConfig {
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitSourceConfig {
    pub git_url: String,
    #[serde(default = "default_git_ref")]
    pub git_ref: String,
}

impl InfraConfig {
    /// Results/publish bucket the IAM policy grants write to. Defaults to
    /// `rekall-bench`.
    pub fn results_bucket(&self) -> &str {
        self.results_bucket.as_deref().unwrap_or("rekall-bench")
    }

    /// Load infra config from a standalone TOML file.
    /// Supports .local.toml overrides (same as benchmark configs).
    pub fn from_file(path: &std::path::Path) -> std::result::Result<Self, String> {
        // A .local.toml is an overlay, not a config: loading one as the
        // base skips the committed instance file entirely, so every field
        // it doesn't set silently falls back to defaults — no `extensions`
        // (pgvector never installed), default instance_type, etc. Refuse
        // and point at the committed file, which merges the overlay.
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if let Some(base_name) = name.strip_suffix(".local.toml") {
            return Err(format!(
                "'{}' is a local override file, not a launchable config: \
                 loading it standalone would drop everything the committed \
                 file defines (extensions, instance_type, ...). Use \
                 '{}' instead — it merges the .local.toml automatically.",
                path.display(),
                path.with_file_name(format!("{base_name}.toml")).display(),
            ));
        }

        // Merge order: global infra defaults -> committed instance file ->
        // sibling .local.toml. The global layer exists so the values that
        // are identical for every box on a machine (iam_instance_profile,
        // ssh_key, the pg_vectorsearch/rekall git URLs) are stated once instead of
        // copied into a .local.toml per instance. A .local.toml is then
        // only needed where a box genuinely differs -- benchmarking a
        // pg_vectorsearch feature branch, a bigger disk, a different profile.
        let mut base = global_infra_defaults();

        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("Cannot read '{}': {e}", path.display()))?;
        let committed: toml::Value = toml::from_str(&content)
            .map_err(|e| format!("Invalid TOML '{}': {e}", path.display()))?;
        deep_merge(&mut base, committed);

        // Check for .local.toml override
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let parent = path.parent().unwrap_or(std::path::Path::new("."));
        let local_path = parent.join(format!("{stem}.local.toml"));
        if local_path.exists() {
            let local_content = std::fs::read_to_string(&local_path)
                .map_err(|e| format!("Cannot read '{}': {e}", local_path.display()))?;
            let local: toml::Value = toml::from_str(&local_content)
                .map_err(|e| format!("Invalid TOML '{}': {e}", local_path.display()))?;
            deep_merge(&mut base, local);
        }

        base.try_into()
            .map_err(|e| format!("Invalid infra config: {e}"))
    }

    pub fn pgvector_version(&self) -> &str {
        self.pgvector
            .as_ref()
            .and_then(|c| c.version.as_deref())
            .unwrap_or("v0.8.2")
    }

    pub fn vectorchord_version(&self) -> &str {
        self.vectorchord
            .as_ref()
            .and_then(|c| c.version.as_deref())
            .unwrap_or("1.1.1")
    }

    pub fn pg_pinecone_version(&self) -> &str {
        self.pg_pinecone
            .as_ref()
            .and_then(|c| c.version.as_deref())
            .unwrap_or("0.11.0")
    }

    /// pg_search release, without the leading `v` of its git tag.
    pub fn paradedb_version(&self) -> &str {
        self.paradedb
            .as_ref()
            .and_then(|c| c.version.as_deref())
            .unwrap_or("0.27.0")
    }

    pub fn has_extension(&self, name: &str) -> bool {
        self.extensions.iter().any(|e| e == name)
    }

    /// Reject `extensions` that provisioning would not install as asked:
    /// an unknown name would be skipped without a word. pg_pinecone builds
    /// its opclasses over pgvector's `vector` type and supports only
    /// PostgreSQL 17 and 18.
    pub fn validate_extensions(&self) -> std::result::Result<(), String> {
        const KNOWN: &[&str] = &[
            "pgvector",
            "pg_vectorsearch",
            "vectorchord",
            "paradedb",
            "pg_pinecone",
        ];
        if let Some(unknown) = self
            .extensions
            .iter()
            .find(|e| !KNOWN.contains(&e.as_str()))
        {
            let hint = if unknown == "pg_search" {
                " (ParadeDB's pg_search is listed as \"paradedb\")"
            } else {
                ""
            };
            return Err(format!(
                "Unknown extension '{unknown}'{hint}. Supported: {}",
                KNOWN.join(", ")
            ));
        }
        if self.has_extension("pg_pinecone") {
            if !self.has_extension("pgvector") {
                return Err("extensions lists \"pg_pinecone\" without \"pgvector\": \
                     pg_pinecone needs pgvector installed"
                    .to_string());
            }
            if !matches!(self.pg_version, 17 | 18) {
                return Err(format!(
                    "pg_pinecone supports PostgreSQL 17 and 18, not pg_version = {}",
                    self.pg_version
                ));
            }
        }
        if self.has_extension("paradedb") {
            if self.provider == "terraform" {
                return Err("extension \"paradedb\" is installed by provision.sh, \
                            which the terraform backend does not run; use \
                            provider = \"aws\""
                    .to_string());
            }
            // ParadeDB publishes pg_search .debs for noble and resolute only.
            if !matches!(self.ubuntu_version.as_str(), "24.04" | "26.04") {
                return Err(format!(
                    "ParadeDB packages require Ubuntu 24.04 or 26.04, not {}",
                    self.ubuntu_version
                ));
            }
            if !(15..=18).contains(&self.pg_version) {
                return Err(format!(
                    "ParadeDB provisioning supports PostgreSQL 15 through 18, not {}",
                    self.pg_version
                ));
            }
            let version = self.paradedb_version();
            let is_release = version.split('.').count() == 3
                && version
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()));
            if !is_release {
                return Err(format!(
                    "[paradedb] version '{version}' is not a release version \
                     such as \"0.27.0\""
                ));
            }
        }
        Ok(())
    }

    /// Ubuntu codename for the configured `ubuntu_version`. Used in the AMI
    /// name pattern (e.g. `ubuntu-noble-24.04-...`). Falls back to "noble"
    /// for unknown versions; `validate_ubuntu_version` catches those upfront.
    pub fn ubuntu_codename(&self) -> &'static str {
        match self.ubuntu_version.as_str() {
            "22.04" => "jammy",
            "24.04" => "noble",
            "26.04" => "resolute",
            _ => "noble",
        }
    }

    /// Reject `ubuntu_version` values we haven't tested. Adding a new LTS
    /// here also means trying the AMI search and full provision once.
    pub fn validate_ubuntu_version(&self) -> std::result::Result<(), String> {
        match self.ubuntu_version.as_str() {
            "22.04" | "24.04" | "26.04" => Ok(()),
            v => Err(format!(
                "Unsupported ubuntu_version '{v}'. Supported: 22.04 (jammy), \
                 24.04 (noble), 26.04 (resolute)"
            )),
        }
    }

    pub fn is_graviton(&self) -> bool {
        let ty = &self.instance_type;
        ty.contains("g.") || ty.contains("gd.") || ty.contains("gen.")
    }

    pub fn needs_github_access(&self) -> bool {
        let is_ssh_url = |url: &str| url.starts_with("git@") || url.starts_with("ssh://");
        if let Some(ref r) = self.rekall {
            if is_ssh_url(&r.git_url) {
                return true;
            }
        }
        if let Some(ref m) = self.pg_vectorsearch {
            if is_ssh_url(&m.git_url) {
                return true;
            }
        }
        false
    }

    pub fn private_repo_names(&self) -> Vec<String> {
        let is_ssh_url = |url: &str| url.starts_with("git@") || url.starts_with("ssh://");
        let mut names = Vec::new();
        if let Some(ref r) = self.rekall {
            if is_ssh_url(&r.git_url) {
                names.push("rekall".to_string());
            }
        }
        if let Some(ref m) = self.pg_vectorsearch {
            if is_ssh_url(&m.git_url) {
                names.push("pg_vectorsearch".to_string());
            }
        }
        names
    }

    /// Default SSH public key path when `ssh_key` is not set in config.
    /// Matches the standard ed25519 location used by ssh and git.
    const DEFAULT_SSH_KEY: &'static str = "~/.ssh/id_ed25519.pub";

    pub fn ssh_public_key_path(&self) -> String {
        let raw = self.ssh_key.as_deref().unwrap_or(Self::DEFAULT_SSH_KEY);
        let expanded = shellexpand::tilde(raw).to_string();
        if expanded.ends_with(".pub") {
            expanded
        } else {
            format!("{expanded}.pub")
        }
    }

    pub fn ssh_private_key_path(&self) -> String {
        let raw = self.ssh_key.as_deref().unwrap_or(Self::DEFAULT_SSH_KEY);
        let expanded = shellexpand::tilde(raw).to_string();
        expanded.trim_end_matches(".pub").to_string()
    }

    pub fn require_ssh_key(&self) -> std::result::Result<(String, String), String> {
        Ok((self.ssh_public_key_path(), self.ssh_private_key_path()))
    }

    /// vCPU count parsed from the instance size suffix (e.g. `2xlarge` → 8).
    pub fn instance_vcpus(&self) -> Option<u32> {
        let size = self.instance_type.split('.').nth(1)?;
        Some(match size {
            "medium" => 1,
            "large" => 2,
            "xlarge" => 4,
            "2xlarge" => 8,
            "4xlarge" => 16,
            "8xlarge" => 32,
            "12xlarge" => 48,
            "16xlarge" => 64,
            "24xlarge" => 96,
            "metal" => 64,
            _ => return None,
        })
    }

    /// Estimate instance RAM in GB from instance type name.
    /// R-series: 8 GB/vCPU, M-series: 4 GB/vCPU, C-series: 2 GB/vCPU.
    pub fn instance_ram_gb(&self) -> Option<u32> {
        let family = self.instance_type.split('.').next()?;
        let gb_per_vcpu: u32 = if family.starts_with('r') || family.starts_with('x') {
            8
        } else if family.starts_with('m') {
            4
        } else if family.starts_with('c') {
            2
        } else {
            return None;
        };
        Some(gb_per_vcpu * self.instance_vcpus()?)
    }

    /// Build the effective pg_config by merging auto-computed defaults
    /// (from instance type) with explicit user overrides.
    pub fn effective_pg_config(&self) -> HashMap<String, String> {
        let mut config = HashMap::new();

        if let (Some(ram_gb), Some(vcpus)) = (self.instance_ram_gb(), self.instance_vcpus()) {
            let mut set = |k: &str, v: String| config.insert(k.to_string(), v);

            // Memory. shared_buffers = RAM/4 and effective_cache_size = 3·RAM/4
            // follow pgtune. maintenance_work_mem is set far above pgtune's 8 GB
            // cap deliberately, to let a pgvector HNSW build keep its whole
            // graph resident instead of spilling to the slow on-disk pass.
            //
            // BUT pgvector's *parallel* HNSW build places that graph in a
            // shared-memory (DSM) segment sized up to maintenance_work_mem, and
            // DSM lives in /dev/shm — a tmpfs capped at ~50% of RAM. Setting
            // maintenance_work_mem = RAM/2 made the build request the entire
            // /dev/shm and fail with "could not resize shared memory segment:
            // No space left on device". So cap it at 2·RAM/5 (40%): still large,
            // but safely under the 50% /dev/shm ceiling with headroom.
            set("shared_buffers", format!("{}GB", ram_gb / 4));
            set("effective_cache_size", format!("{}GB", ram_gb * 3 / 4));
            // Computed in MB, not GB. `(ram_gb * 2 / 5)` is integer division,
            // so it truncated toward zero and lost up to 0.8 GB -- a 4 GiB box
            // got 1 GB instead of 1.6 GB. Worse, `.max(1)` pushed a 2 GiB box
            // UP to 1 GB, i.e. 50% of RAM, defeating the very ceiling this
            // formula exists to respect: the cap is 2*RAM/5 precisely so
            // pgvector's parallel-build DSM segment fits under /dev/shm, which
            // is 50% of RAM. Truncating in MB keeps the intent at every size.
            set(
                "maintenance_work_mem",
                format!("{}MB", maintenance_work_mem_mb(ram_gb)),
            );
            set("work_mem", "256MB".to_string());

            // WAL: fewer, larger checkpoints during bulk load + build.
            set("max_wal_size", "16GB".to_string());
            set("min_wal_size", "2GB".to_string());
            set("checkpoint_completion_target", "0.9".to_string());

            // Parallelism. pgvector's HNSW build uses
            // max_parallel_maintenance_workers DIRECTLY as its worker count.
            // Pin it to PHYSICAL cores — Graviton has no SMT (vCPU = cores),
            // Intel/AMD run 2 threads/core — because the build is CPU- and
            // lock-bound and SMT siblings mostly contend. Cap at 32: HNSW build
            // scaling is sublinear (workers share one graph under locking), so
            // returns flatten beyond that and extra workers just burn cores.
            // (This reproduces the hand-tuned r8i values — 4 on the 8-vCPU box,
            // 32 on the 96-vCPU box.) max_parallel_workers / max_worker_processes
            // must exceed it for the workers to actually launch.
            let physical_cores = if self.is_graviton() {
                vcpus.saturating_sub(1)
            } else {
                vcpus / 2
            };
            set(
                "max_parallel_maintenance_workers",
                physical_cores.clamp(1, 32).to_string(),
            );
            set("max_parallel_workers", vcpus.to_string());
            set("max_worker_processes", (vcpus * 2).to_string());
            set(
                "max_parallel_workers_per_gather",
                vcpus.div_ceil(2).to_string(),
            );

            // The search phase's concurrency test opens up to 2×vCPU query
            // clients (`search.clients` default "2x"); the extra 50 covers
            // rekall's own management and monitor connections and psql.
            set("max_connections", (vcpus * 2 + 50).to_string());

            // EBS gp3 / NVMe-class storage; JIT off for vector workloads (its
            // compile cost rarely pays off for ANN queries) — both per jkatz.
            set("effective_io_concurrency", "200".to_string());
            set("maintenance_io_concurrency", "200".to_string());
            set("random_page_cost", "1.1".to_string());
            set("jit", "off".to_string());
        }

        if self.huge_pages {
            config.insert("huge_pages".to_string(), "on".to_string());
        }

        for (k, v) in &self.pg_config {
            config.insert(k.clone(), v.clone());
        }

        // Invariant (all instance types, even with explicit overrides):
        // maintenance_work_mem must stay under the /dev/shm ceiling (~50% of
        // RAM), since pgvector's parallel HNSW build allocates a DSM segment up
        // to maintenance_work_mem there. Clamp the effective value to 2·RAM/5
        // (40%) so nothing — a future formula tweak or a user override — can
        // reintroduce the "could not resize shared memory segment" failure.
        if let Some(ram_gb) = self.instance_ram_gb() {
            // Same formula as the auto-computed value, so an explicit
            // override is checked against the real ceiling rather than a
            // truncated one.
            let ceiling_mb = maintenance_work_mem_mb(ram_gb);
            let ceiling_bytes = ceiling_mb as u64 * 1024u64.pow(2);
            if let Some(mwm) = config.get("maintenance_work_mem") {
                if parse_size_bytes(mwm).is_some_and(|b| b > ceiling_bytes) {
                    tracing::warn!(
                        "maintenance_work_mem={mwm} exceeds 2·RAM/5 ({ceiling_mb}MB); \
                         capping to keep pgvector parallel builds within /dev/shm"
                    );
                    config.insert(
                        "maintenance_work_mem".to_string(),
                        format!("{ceiling_mb}MB"),
                    );
                }
            }
        }

        config
    }

    /// Number of 2MB kernel huge pages to reserve, sized to shared_buffers
    /// with ~10% overhead for PG's other shared-memory allocations
    /// (lock tables, WAL buffers, etc.). Returns None if huge_pages is
    /// disabled or shared_buffers can't be parsed.
    pub fn nr_huge_pages(&self) -> Option<u64> {
        if !self.huge_pages {
            return None;
        }
        let pg = self.effective_pg_config();
        let bytes = parse_size_bytes(pg.get("shared_buffers")?)?;
        let pages = bytes / (2 * 1024 * 1024);
        Some(pages * 110 / 100)
    }

    pub fn to_tfvars(&self) -> serde_json::Value {
        let arch = if self.is_graviton() {
            "arm64"
        } else {
            "x86_64"
        };
        let mut vars = serde_json::json!({
            "region": self.region,
            "instance_type": self.instance_type,
            "arch": arch,
            "disk_size_gb": self.disk_size_gb,
            "pg_version": self.pg_version,
            "pg_port": self.pg_port,
            "ubuntu_version": self.ubuntu_version,
            "ubuntu_codename": self.ubuntu_codename(),
            "name_prefix": self.name_prefix,
        });

        if let Some(iops) = self.disk_iops {
            vars["disk_iops"] = serde_json::json!(iops);
        }
        if let Some(throughput) = self.disk_throughput {
            vars["disk_throughput"] = serde_json::json!(throughput);
        }
        // Spot defaults to true; emit it unconditionally so the terraform
        // backend matches the aws_native default rather than its own.
        vars["spot"] = serde_json::json!(self.spot);
        if let Some(ref p) = self.spot_max_price {
            vars["spot_max_price"] = serde_json::json!(p);
        }
        if let Some(ref profile) = self.iam_instance_profile {
            vars["iam_instance_profile"] = serde_json::json!(profile);
        }
        if let Some(ref rekall) = self.rekall {
            vars["rekall_git_url"] = serde_json::json!(rekall.git_url);
            vars["rekall_git_ref"] = serde_json::json!(rekall.git_ref);
        }
        if let Some(ref pg_vectorsearch) = self.pg_vectorsearch {
            vars["pg_vectorsearch_git_url"] = serde_json::json!(pg_vectorsearch.git_url);
            vars["pg_vectorsearch_git_ref"] = serde_json::json!(pg_vectorsearch.git_ref);
        }

        vars
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let cfg = InfraConfig::default();
        assert_eq!(cfg.provider, "aws");
        assert_eq!(cfg.region, "us-east-1");
        assert_eq!(cfg.instance_type, "r7g.2xlarge");
        assert_eq!(cfg.disk_size_gb, 1000);
        assert_eq!(cfg.pg_version, 18);
        assert_eq!(cfg.pg_port, 5432);
        assert!(cfg.ssh_key.is_none());
    }

    #[test]
    fn pg_on_instance_store_defaults_off_and_parses() {
        let cfg = InfraConfig::default();
        assert!(!cfg.pg_on_instance_store);
        let cfg: InfraConfig = toml::from_str("pg_on_instance_store = true").unwrap();
        assert!(cfg.pg_on_instance_store);
    }

    #[test]
    fn spot_defaults_on_and_can_be_disabled() {
        // Spot is the default (cost saving); resize-ladder configs opt out.
        assert!(InfraConfig::default().spot);
        let cfg: InfraConfig = toml::from_str("").unwrap();
        assert!(cfg.spot, "an empty config launches Spot by default");
        let cfg: InfraConfig = toml::from_str("spot = false").unwrap();
        assert!(!cfg.spot);
    }

    #[test]
    fn spot_max_price_defaults_none_and_parses() {
        assert!(InfraConfig::default().spot_max_price.is_none());
        let cfg: InfraConfig = toml::from_str("spot_max_price = \"0.10\"").unwrap();
        assert_eq!(cfg.spot_max_price.as_deref(), Some("0.10"));
    }

    #[test]
    fn from_file_refuses_local_toml() {
        // Loading an overlay as the base config silently drops everything
        // the committed file defines (extensions → empty → no pgvector,
        // default instance_type, ...) — refuse with a pointer to the
        // committed file. The check fires before any file access.
        let err = InfraConfig::from_file(std::path::Path::new(
            "infra/instances/r8i.12xlarge.local.toml",
        ))
        .unwrap_err();
        assert!(err.contains("local override file"));
        assert!(err.contains("infra/instances/r8i.12xlarge.toml"));
    }

    #[test]
    fn global_infra_defaults_are_ignored_when_absent() {
        // The global layer is optional: a committed file with no sibling
        // .local.toml and no ~/.config/rekall/infra.toml must still load.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("box.toml");
        std::fs::write(&f, "instance_type = \"c8g.large\"\n").unwrap();
        let cfg = InfraConfig::from_file(&f).unwrap();
        assert_eq!(cfg.instance_type, "c8g.large");
    }

    #[test]
    fn local_toml_wins_over_committed_which_wins_over_defaults() {
        // Merge order is global -> committed -> .local.toml. The global
        // layer cannot be written from a test without touching the user's
        // real config dir, so this pins the two layers that can be: a
        // .local.toml overrides the committed file it sits beside.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("box.toml");
        std::fs::write(&f, "instance_type = \"c8g.large\"\ndisk_size_gb = 100\n").unwrap();
        std::fs::write(
            dir.path().join("box.local.toml"),
            "disk_size_gb = 500\n[pg_vectorsearch]\ngit_url = \"git@x:y.git\"\ngit_ref = \"feat/z\"\n",
        )
        .unwrap();
        let cfg = InfraConfig::from_file(&f).unwrap();
        assert_eq!(cfg.instance_type, "c8g.large", "committed value survives");
        assert_eq!(cfg.disk_size_gb, 500, "local overrides committed");
        assert_eq!(cfg.pg_vectorsearch.unwrap().git_ref, "feat/z");
    }

    #[test]
    fn from_file_merges_sibling_local_toml() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("box.toml");
        std::fs::write(
            &base,
            "extensions = [\"pgvector\", \"pg_vectorsearch\"]\ninstance_type = \"r8i.12xlarge\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("box.local.toml"), "disk_size_gb = 1000\n").unwrap();

        let cfg = InfraConfig::from_file(&base).unwrap();
        // Overlay applied on top of the committed values, not instead of.
        assert_eq!(cfg.disk_size_gb, 1000);
        assert_eq!(cfg.instance_type, "r8i.12xlarge");
        assert_eq!(cfg.extensions, vec!["pgvector", "pg_vectorsearch"]);
    }

    #[test]
    fn parse_minimal() {
        let toml_str = r#"
extensions = ["pgvector"]
"#;
        let cfg: InfraConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.extensions, vec!["pgvector"]);
        assert_eq!(cfg.region, "us-east-1");
        assert!(cfg.ssh_key.is_none());
    }

    #[test]
    fn parse_full() {
        let toml_str = r#"
provider = "aws"
region = "eu-west-1"
instance_type = "r6i.4xlarge"
disk_size_gb = 200
pg_version = 17
pg_port = 5433
extensions = ["pgvector", "pg_vectorsearch"]
name_prefix = "bench"
ssh_key = "~/.ssh/bench_key"


[pg_config]
shared_buffers = "8GB"
maintenance_work_mem = "4GB"

[pg_vectorsearch]
git_url = "git@github.com:timescale/pg_vectorsearch.git"
git_ref = "feat/parallel-build"
"#;
        let cfg: InfraConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.region, "eu-west-1");
        assert_eq!(cfg.instance_type, "r6i.4xlarge");
        assert_eq!(cfg.disk_size_gb, 200);
        assert_eq!(cfg.pg_version, 17);
        assert_eq!(cfg.pg_port, 5433);
        assert_eq!(cfg.pg_config["shared_buffers"], "8GB");
        assert!(cfg.needs_github_access());
        let pg_vectorsearch = cfg.pg_vectorsearch.unwrap();
        assert_eq!(pg_vectorsearch.git_ref, "feat/parallel-build");
    }

    #[test]
    fn needs_github_ssh() {
        let mut cfg = InfraConfig::default();
        assert!(!cfg.needs_github_access());

        cfg.pg_vectorsearch = Some(GitSourceConfig {
            git_url: "https://github.com/pgvector/pgvector.git".to_string(),
            git_ref: "main".to_string(),
        });
        assert!(!cfg.needs_github_access());

        cfg.pg_vectorsearch = Some(GitSourceConfig {
            git_url: "git@github.com:timescale/pg_vectorsearch.git".to_string(),
            git_ref: "main".to_string(),
        });
        assert!(cfg.needs_github_access());
    }

    #[test]
    fn to_tfvars() {
        let cfg = InfraConfig {
            extensions: vec!["pgvector".to_string()],
            ..Default::default()
        };
        let vars = cfg.to_tfvars();
        assert_eq!(vars["region"], "us-east-1");
        // extensions, pg_config, huge_pages are now baked into the pre-rendered
        // user-data and no longer need to be tfvars.
        assert!(vars.get("extensions").is_none());
        assert!(vars.get("pg_config").is_none());
        assert!(vars.get("ssh_private_key_path").is_none());
    }

    #[test]
    fn auto_pg_config_r7g_2xlarge() {
        let cfg = InfraConfig {
            instance_type: "r7g.2xlarge".to_string(),
            ..Default::default()
        };
        assert_eq!(cfg.instance_ram_gb(), Some(64));
        let pg = cfg.effective_pg_config();
        // 64 GB / 8 vCPU, Graviton (no SMT).
        assert_eq!(pg["shared_buffers"], "16GB"); // RAM/4
        assert_eq!(pg["maintenance_work_mem"], "26214MB"); // 2·RAM/5 (40%)
        assert_eq!(pg["effective_cache_size"], "48GB"); // 3·RAM/4
        assert_eq!(pg["max_parallel_maintenance_workers"], "7"); // vCPU-1 (no SMT)
        assert_eq!(pg["max_parallel_workers"], "8");
        assert_eq!(pg["max_worker_processes"], "16");
        assert_eq!(pg["max_connections"], "66"); // 2·8 clients + 50
        assert_eq!(pg["maintenance_io_concurrency"], "200");
        assert_eq!(pg["jit"], "off");
    }

    #[test]
    fn auto_pg_config_intel_uses_physical_cores_and_caps() {
        // Intel/AMD run 2 threads/core, so maintenance workers = vCPU/2,
        // capped at 32. These reproduce the hand-tuned r8i overrides.
        let small = InfraConfig {
            instance_type: "r8i.2xlarge".to_string(), // 8 vCPU / 64 GB
            ..Default::default()
        };
        let pg = small.effective_pg_config();
        assert_eq!(pg["max_parallel_maintenance_workers"], "4"); // 8/2
        assert_eq!(pg["maintenance_work_mem"], "26214MB"); // 2·RAM/5

        let big = InfraConfig {
            instance_type: "r8i.24xlarge".to_string(), // 96 vCPU / 768 GB
            ..Default::default()
        };
        let pg = big.effective_pg_config();
        assert_eq!(pg["max_parallel_maintenance_workers"], "32"); // 96/2 → cap 32
        assert_eq!(pg["max_connections"], "242"); // 2·96 clients + 50
        assert_eq!(pg["maintenance_work_mem"], "314572MB"); // 2·RAM/5
    }

    #[test]
    fn ubuntu_version_default_is_latest_lts() {
        let cfg = InfraConfig::default();
        assert_eq!(cfg.ubuntu_version, "26.04");
        assert_eq!(cfg.ubuntu_codename(), "resolute");
        assert!(cfg.validate_ubuntu_version().is_ok());
    }

    #[test]
    fn ubuntu_version_26_04_maps_to_resolute() {
        let cfg = InfraConfig {
            ubuntu_version: "26.04".to_string(),
            ..Default::default()
        };
        assert_eq!(cfg.ubuntu_codename(), "resolute");
        assert!(cfg.validate_ubuntu_version().is_ok());
        let vars = cfg.to_tfvars();
        assert_eq!(vars["ubuntu_version"], "26.04");
        assert_eq!(vars["ubuntu_codename"], "resolute");
    }

    fn with_extensions(extensions: &[&str]) -> InfraConfig {
        InfraConfig {
            extensions: extensions.iter().map(|e| e.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn paradedb_version_defaults_and_pins() {
        assert_eq!(InfraConfig::default().paradedb_version(), "0.27.0");
        let cfg: InfraConfig =
            toml::from_str("extensions = [\"paradedb\"]\n[paradedb]\nversion = \"0.27.1\"\n")
                .unwrap();
        assert_eq!(cfg.paradedb_version(), "0.27.1");
        assert!(cfg.has_extension("paradedb"));
    }

    #[test]
    fn committed_extension_sets_are_valid() {
        assert!(
            with_extensions(&["pgvector", "pg_vectorsearch", "vectorchord"])
                .validate_extensions()
                .is_ok()
        );
        assert!(with_extensions(&["pgvector", "paradedb"])
            .validate_extensions()
            .is_ok());
    }

    /// Reads only the files git tracks, not untracked local configs next to
    /// them or the machine's global infra.toml.
    #[test]
    fn committed_instance_configs_list_known_extensions() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../infra/instances");
        let tracked = match std::process::Command::new("git")
            .args(["ls-files", "-z", "--", "*.toml"])
            .current_dir(&dir)
            .output()
        {
            Ok(out) if out.status.success() => out.stdout,
            _ => {
                eprintln!("Skipping: {} is not a git checkout", dir.display());
                return;
            }
        };
        let mut checked = 0;
        for name in String::from_utf8(tracked).unwrap().split_terminator('\0') {
            if name.ends_with(".local.toml") {
                continue;
            }
            let path = dir.join(name);
            let cfg: InfraConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap())
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            cfg.validate_extensions()
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            checked += 1;
        }
        assert!(
            checked > 0,
            "no instance configs found in {}",
            dir.display()
        );
    }

    #[test]
    fn unknown_extension_is_rejected_with_paradedb_hint() {
        let err = with_extensions(&["pgvector", "pg_search"])
            .validate_extensions()
            .unwrap_err();
        assert!(err.contains("'pg_search'"), "{err}");
        assert!(err.contains("\"paradedb\""), "{err}");
    }

    #[test]
    fn paradedb_on_jammy_is_rejected() {
        let cfg = InfraConfig {
            ubuntu_version: "22.04".to_string(),
            ..with_extensions(&["paradedb"])
        };
        let err = cfg.validate_extensions().unwrap_err();
        assert!(err.contains("22.04"), "{err}");
        // Without ParadeDB, jammy stays supported.
        let cfg = InfraConfig {
            ubuntu_version: "22.04".to_string(),
            ..with_extensions(&["pgvector"])
        };
        assert!(cfg.validate_extensions().is_ok());
    }

    #[test]
    fn paradedb_needs_the_aws_backend() {
        let cfg = InfraConfig {
            provider: "terraform".to_string(),
            ..with_extensions(&["paradedb"])
        };
        let err = cfg.validate_extensions().unwrap_err();
        assert!(err.contains("terraform"), "{err}");
    }

    #[test]
    fn paradedb_version_must_be_a_release() {
        // The version ends up in a shell command and a download URL.
        for bad in ["", "0.27.0; false", "v0.27.0", "latest", "0..0"] {
            let cfg = InfraConfig {
                paradedb: Some(ExtVersionConfig {
                    version: Some(bad.to_string()),
                }),
                ..with_extensions(&["paradedb"])
            };
            let err = cfg.validate_extensions().unwrap_err();
            assert!(err.contains("[paradedb] version"), "{bad}: {err}");
        }
    }

    #[test]
    fn pg_pinecone_version_defaults_and_overrides() {
        let mut cfg = InfraConfig::default();
        assert_eq!(cfg.pg_pinecone_version(), "0.11.0");
        cfg = toml::from_str("[pg_pinecone]\nversion = \"0.10.0\"\n").unwrap();
        assert_eq!(cfg.pg_pinecone_version(), "0.10.0");
    }

    #[test]
    fn pg_pinecone_requires_pgvector_and_pg_17_or_18() {
        let with = |exts: &[&str], pg_version: u32| InfraConfig {
            extensions: exts.iter().map(|e| e.to_string()).collect(),
            pg_version,
            ..Default::default()
        };
        assert!(with(&["pgvector"], 16).validate_extensions().is_ok());
        assert!(with(&["pgvector", "pg_pinecone"], 18)
            .validate_extensions()
            .is_ok());
        assert!(with(&["pgvector", "pg_pinecone"], 17)
            .validate_extensions()
            .is_ok());
        let err = with(&["pg_pinecone"], 18)
            .validate_extensions()
            .unwrap_err();
        assert!(err.contains("pgvector"), "{err}");
        let err = with(&["pgvector", "pg_pinecone"], 16)
            .validate_extensions()
            .unwrap_err();
        assert!(err.contains("pg_version = 16"), "{err}");
    }

    #[test]
    fn ubuntu_version_unknown_is_rejected() {
        let cfg = InfraConfig {
            ubuntu_version: "24.10".to_string(),
            ..Default::default()
        };
        let err = cfg.validate_ubuntu_version().unwrap_err();
        assert!(err.contains("24.10"));
        assert!(err.contains("22.04"));
        assert!(err.contains("24.04"));
        assert!(err.contains("26.04"));
    }

    #[test]
    fn auto_pg_config_r8g_4xlarge() {
        let cfg = InfraConfig {
            instance_type: "r8g.4xlarge".to_string(),
            ..Default::default()
        };
        assert_eq!(cfg.instance_ram_gb(), Some(128));
        let pg = cfg.effective_pg_config();
        // 128 GB / 16 vCPU, Graviton (no SMT).
        assert_eq!(pg["shared_buffers"], "32GB"); // RAM/4
        assert_eq!(pg["maintenance_work_mem"], "52428MB"); // 2·RAM/5
        assert_eq!(pg["effective_cache_size"], "96GB"); // 3·RAM/4
        assert_eq!(pg["max_parallel_maintenance_workers"], "15"); // vCPU-1 (no SMT)
        assert_eq!(pg["max_parallel_workers_per_gather"], "8"); // ceil(vCPU/2)
    }

    #[test]
    fn explicit_pg_config_overrides_auto() {
        let mut pg_config = HashMap::new();
        pg_config.insert("shared_buffers".to_string(), "8GB".to_string());
        pg_config.insert("huge_pages".to_string(), "try".to_string());

        let cfg = InfraConfig {
            instance_type: "r7g.2xlarge".to_string(),
            pg_config,
            ..Default::default()
        };
        let pg = cfg.effective_pg_config();
        assert_eq!(pg["shared_buffers"], "8GB"); // explicit override wins
        assert_eq!(pg["maintenance_work_mem"], "26214MB"); // auto 2·RAM/5
        assert_eq!(pg["huge_pages"], "try");
    }

    #[test]
    fn maintenance_work_mem_override_clamped_under_dev_shm() {
        // An explicit override above 2·RAM/5 (the /dev/shm-safe ceiling) is
        // capped, so pgvector parallel builds can't exhaust /dev/shm.
        let mut pg_config = HashMap::new();
        pg_config.insert("maintenance_work_mem".to_string(), "60GB".to_string()); // ~RAM/2 on 128GB
        let cfg = InfraConfig {
            instance_type: "r8g.4xlarge".to_string(), // 128 GB
            pg_config,
            ..Default::default()
        };
        // 128·2/5 = 51 GB ceiling.
        assert_eq!(cfg.effective_pg_config()["maintenance_work_mem"], "52428MB");

        // A below-ceiling override is left untouched.
        let mut pg_config = HashMap::new();
        pg_config.insert("maintenance_work_mem".to_string(), "16GB".to_string());
        let cfg = InfraConfig {
            instance_type: "r8g.4xlarge".to_string(),
            pg_config,
            ..Default::default()
        };
        assert_eq!(cfg.effective_pg_config()["maintenance_work_mem"], "16GB");
    }

    #[test]
    fn huge_pages_enabled_sets_pg_and_nr_pages() {
        let cfg = InfraConfig {
            instance_type: "r7g.2xlarge".to_string(),
            huge_pages: true,
            ..Default::default()
        };
        let pg = cfg.effective_pg_config();
        assert_eq!(pg["huge_pages"], "on");
        // 16GB shared_buffers / 2MB = 8192 pages, +10% overhead = 9011
        assert_eq!(cfg.nr_huge_pages(), Some(9011));
    }

    #[test]
    fn huge_pages_disabled_yields_none() {
        let cfg = InfraConfig {
            instance_type: "r7g.2xlarge".to_string(),
            ..Default::default()
        };
        let pg = cfg.effective_pg_config();
        assert!(!pg.contains_key("huge_pages"));
        assert_eq!(cfg.nr_huge_pages(), None);
    }

    #[test]
    fn huge_pages_user_override_wins() {
        let mut pg_config = HashMap::new();
        pg_config.insert("huge_pages".to_string(), "try".to_string());
        let cfg = InfraConfig {
            instance_type: "r7g.2xlarge".to_string(),
            huge_pages: true,
            pg_config,
            ..Default::default()
        };
        let pg = cfg.effective_pg_config();
        assert_eq!(pg["huge_pages"], "try");
        // Kernel pool still reserved — the flag drives the OS side regardless.
        // 16GB shared_buffers / 2MB = 8192 pages, +10% = 9011.
        assert_eq!(cfg.nr_huge_pages(), Some(9011));
    }

    #[test]
    fn parse_size_bytes_accepts_pg_suffixes() {
        assert_eq!(parse_size_bytes("8GB"), Some(8 * 1024u64.pow(3)));
        assert_eq!(parse_size_bytes("256MB"), Some(256 * 1024u64.pow(2)));
        assert_eq!(parse_size_bytes("1024kB"), Some(1024 * 1024));
        assert_eq!(parse_size_bytes("1024"), Some(1024));
        assert_eq!(parse_size_bytes("bogus"), None);
    }

    #[test]
    fn ssh_key_defaults_to_id_ed25519() {
        let cfg = InfraConfig::default();
        let (pub_path, priv_path) = cfg.require_ssh_key().unwrap();
        assert!(pub_path.ends_with("/.ssh/id_ed25519.pub"));
        assert!(priv_path.ends_with("/.ssh/id_ed25519"));
        assert!(!priv_path.ends_with(".pub"));
    }

    #[test]
    fn require_ssh_key_present() {
        let cfg = InfraConfig {
            ssh_key: Some("~/.ssh/mykey".to_string()),
            ..Default::default()
        };
        let (pub_path, priv_path) = cfg.require_ssh_key().unwrap();
        assert!(pub_path.contains("mykey.pub"));
        assert!(priv_path.contains("mykey"));
        assert!(!priv_path.contains(".pub"));
    }

    #[test]
    fn ssh_key_with_pub_extension() {
        let cfg = InfraConfig {
            ssh_key: Some("~/.ssh/mykey.pub".to_string()),
            ..Default::default()
        };
        let (pub_path, priv_path) = cfg.require_ssh_key().unwrap();
        assert!(pub_path.ends_with("mykey.pub"));
        assert!(priv_path.ends_with("mykey"));
    }
}
