use std::{env, fs, path::PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use vibesql_consensus::LinearizableReadPolicy;

use crate::{observability::ObservabilityConfig, subscription::SubscriptionConfig};

/// Server configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    // Every section defaults when absent, so a file holding only e.g. the
    // documented `[storage]` snippet is a complete configuration.
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub subscriptions: SubscriptionConfig,
    #[serde(default)]
    pub replication: ReplicationConfig,
    #[serde(default)]
    pub storage: StorageConfig,
}

/// Durable standalone storage (#6773).
///
/// When `data_dir` is unset (the default) the standalone server keeps every
/// database in memory, exactly as before: a restart loses all data.
///
/// When `data_dir` is set, **every** database the server serves (the HTTP
/// `default` database and every name a pgwire client or `X-Database-Name`
/// header selects) is file-backed with a write-ahead log, using the same
/// on-disk layout and lifecycle as the `vibesql` CLI:
///
/// ```text
/// <data_dir>/<name>.lock          exclusive owner lock (one process per database)
/// <data_dir>/<name>.wal           active write-ahead log
/// <data_dir>/<name>-checkpoints/  checkpoint archive (checkpoint_*.vchk)
/// ```
///
/// Each database is recovered (newest checkpoint + WAL replay) before the
/// server answers requests against it; the `default` database and every name
/// in `databases` are recovered at startup, before the listeners bind.
///
/// Durable storage is a **standalone** feature: it is mutually exclusive with
/// `[replication] enabled = true`, which persists through
/// `replication.data_dir` (the Raft log and snapshots) instead. Setting both
/// fails startup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Directory holding the databases' WAL and checkpoint files. Unset
    /// (default): in-memory, nothing survives a restart. Created if missing.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    /// When an acknowledged write is made durable (checked at startup):
    ///
    /// - `"durable"` (default): every acknowledged autocommit write and every `COMMIT` is fsynced
    ///   (`sync_data`) to the WAL before the response is sent. Survives a process crash and, as
    ///   far as the device honors fsync, a power loss / kernel crash.
    /// - `"lazy"`: every acknowledged write is written to the WAL file (handed to the OS) before
    ///   the response, but fsync happens only at checkpoints and shutdown. Survives a process
    ///   crash (`kill -9`), **not** a power loss.
    #[serde(default = "default_storage_durability")]
    pub durability: String,
    /// Seconds between periodic checkpoints (default 60). A checkpoint is
    /// skipped when nothing was written since the last one, and deferred
    /// while an explicit transaction is open on that database. `0` disables
    /// periodic checkpoints; one is still written at graceful shutdown.
    #[serde(default = "default_checkpoint_interval_secs")]
    pub checkpoint_interval_secs: u64,
    /// Checkpoint files retained per database after each checkpoint
    /// (default 2, minimum 1).
    #[serde(default = "default_keep_checkpoints")]
    pub keep_checkpoints: usize,
    /// Recover from an older checkpoint when the newest one is unreadable
    /// (default false: an unreadable newest checkpoint fails the open).
    #[serde(default)]
    pub recover_fallback: bool,
    /// Database names the server will serve. Empty (default): any valid name
    /// is created (and persisted) on first use. Non-empty: only these names
    /// plus `default` are served — each is recovered at startup — and a
    /// request for any other name is rejected. Names must match
    /// `[a-z0-9_][a-z0-9_-]{0,62}` in durable mode (they become file names).
    #[serde(default)]
    pub databases: Vec<String>,
}

fn default_storage_durability() -> String {
    "durable".to_string()
}

fn default_checkpoint_interval_secs() -> u64 {
    60
}

fn default_keep_checkpoints() -> usize {
    vibesql_storage::wal::DEFAULT_KEEP_CHECKPOINTS
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            durability: default_storage_durability(),
            checkpoint_interval_secs: default_checkpoint_interval_secs(),
            keep_checkpoints: default_keep_checkpoints(),
            recover_fallback: false,
            databases: Vec::new(),
        }
    }
}

impl StorageConfig {
    /// Whether durable standalone storage is configured.
    pub fn is_durable(&self) -> bool {
        self.data_dir.is_some()
    }

    /// The configured durability mode. Only `durable` and `lazy` are
    /// accepted: `volatile` would silently acknowledge writes that are never
    /// logged, which is what leaving `data_dir` unset already means.
    pub fn durability_mode(&self) -> Result<vibesql_storage::wal::DurabilityMode> {
        use vibesql_storage::wal::DurabilityMode;
        match self.durability.trim().to_ascii_lowercase().as_str() {
            "durable" => Ok(DurabilityMode::Durable),
            "lazy" => Ok(DurabilityMode::Lazy),
            other => Err(anyhow::anyhow!(
                "invalid [storage] durability {other:?}: expected \"durable\" or \"lazy\""
            )),
        }
    }
}

/// Replicated-mode configuration (#5383).
///
/// When `enabled`, the server boots one voter of a Raft cluster
/// (`MvccRaftNode`) from `cluster_config` (a `cluster.toml`, see
/// `vibesql_consensus::ClusterConfig`) and routes every PostgreSQL
/// session's writes through consensus. When disabled (the default), the
/// server runs standalone and today's execution path is untouched.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplicationConfig {
    /// Enable replicated mode (default: false — standalone).
    #[serde(default)]
    pub enabled: bool,
    /// Path to the cluster membership file (`cluster.toml`). Required
    /// when `enabled`.
    #[serde(default)]
    pub cluster_config: Option<PathBuf>,
    /// This node's id in the cluster config. Required when `enabled`.
    #[serde(default)]
    pub node_id: Option<u64>,
    /// Directory for the durable Raft log, vote, and snapshots. When
    /// absent the log is kept in memory (a restart forgets it) — fine
    /// for tests, not for production.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    /// Staleness-beacon interval in milliseconds (see
    /// `vibesql_consensus::RaftTuning::staleness_beacon_ms`). `0` (the
    /// default) disables the beacon; an idle cluster then ages out of
    /// bounded-staleness reads until the next write.
    #[serde(default)]
    pub staleness_beacon_ms: u64,
    /// How linearizable reads confirm leadership (#5389). See
    /// `vibesql_consensus::LinearizableReadPolicy`.
    ///
    /// - `"read_index"` (the default): one quorum heartbeat round per read. Clock-free.
    /// - `"lease_read"` (opt-in): the leader serves reads from its openraft leader lease while a
    ///   quorum acknowledgement is fresh, skipping the round. This assumes the nodes' monotonic
    ///   clocks agree in *rate* (bounded drift). Wall-clock offset and NTP steps do not affect the
    ///   lease. Do not enable it where hosts may be suspended or VMs frozen. The node logs a
    ///   `WARN` when it detects a clock step.
    #[serde(default)]
    pub linearizable_read_policy: LinearizableReadPolicy,
    /// LeaseRead only: margin in milliseconds subtracted from the
    /// 400 ms election-timeout maximum to get the read lease. Absent means
    /// `vibesql_consensus::DEFAULT_LEASE_READ_SAFETY_MARGIN_MS` (200 ms,
    /// a 200 ms lease). Must be 1..=300. An out-of-range value fails
    /// startup.
    #[serde(default)]
    pub lease_read_safety_margin_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Host to bind to (default: 0.0.0.0)
    pub host: String,
    /// Port to listen on (default: 5432)
    pub port: u16,
    /// Maximum concurrent connections (default: 100)
    pub max_connections: usize,
    /// Enable SSL/TLS (default: false)
    pub ssl_enabled: bool,
    /// SSL certificate file path
    pub ssl_cert: Option<PathBuf>,
    /// SSL key file path
    pub ssl_key: Option<PathBuf>,
    /// Allow the legacy GraphQL `where: "<raw sql>"` escape hatch
    /// (default: false).
    ///
    /// # Security
    ///
    /// The GraphQL surface accepts two WHERE forms. The structured form —
    /// `where: { ... }` — parameterizes every value and escapes every
    /// identifier, so it is injection-safe. The legacy raw form —
    /// `where: "<raw sql>"` — interpolates the client-supplied string
    /// **verbatim** into the generated SQL with no parameterization or
    /// escaping. That is a SQL-injection surface: any client that can reach
    /// the GraphQL endpoint can splice arbitrary SQL into the WHERE clause.
    ///
    /// This flag is therefore **off by default**. When disabled, a query
    /// that supplies a raw-string WHERE is rejected with a clear error and
    /// **no SQL is executed**; clients should migrate to the structured
    /// form, which covers the common comparison, string, list, null, and
    /// AND/OR/NOT cases. When explicitly enabled, the raw form works as
    /// before — an operator turning this on is consciously accepting the
    /// trusted-input-only risk for that endpoint.
    #[serde(default)]
    pub graphql_allow_raw_where: bool,
    /// Busy timeout for the per-database single-writer lock, in milliseconds
    /// (default: 5000; standalone mode, #6910).
    ///
    /// Each standalone database has one writer at a time: an autocommit
    /// write holds the writer lock for its statement, and a write
    /// transaction holds it from its first write until `COMMIT`/`ROLLBACK`.
    /// Another session's write waits up to this long for the lock, then
    /// fails with SQLSTATE `55006` (HTTP 409) and nothing is applied. `0`
    /// fails at once. A session can override it with
    /// `PRAGMA busy_timeout = <ms>`.
    pub busy_timeout_ms: u64,
    /// Idle-in-transaction timeout in milliseconds (default: 0, disabled;
    /// standalone mode, #6920).
    ///
    /// Applies to a pgwire session that holds its database's writer lock in
    /// an open transaction. If it sends nothing for this long, the server
    /// rolls the transaction back, releases the lock and ends the session
    /// with SQLSTATE `25P03`. Unlike `busy_timeout_ms`, which bounds how
    /// long another writer *waits* for the lock, this bounds how long an
    /// idle holder can *keep* it.
    pub idle_in_transaction_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    /// Authentication method: trust, password, md5, scram-sha-256
    pub method: String,
    /// Password file path (for file-based auth)
    pub password_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    /// Log level: trace, debug, info, warn, error
    pub level: String,
    /// Log file path (optional)
    pub file: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpConfig {
    /// Enable HTTP REST API (default: true)
    pub enabled: bool,
    /// HTTP server host (default: 0.0.0.0)
    pub host: String,
    /// HTTP server port (default: 8080)
    pub port: u16,
    /// HTTP authentication configuration
    #[serde(default)]
    pub auth: HttpAuthConfig,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            host: "0.0.0.0".to_string(),
            port: 8080,
            auth: HttpAuthConfig::default(),
        }
    }
}

/// HTTP API authentication configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpAuthConfig {
    /// Enable authentication for HTTP API (default: false for backward compatibility)
    pub enabled: bool,
    /// Allowed authentication methods: api_key, basic, jwt
    pub methods: Vec<HttpAuthMethod>,
    /// API key configuration
    #[serde(default)]
    pub api_keys: ApiKeyConfig,
    /// JWT configuration
    #[serde(default)]
    pub jwt: JwtConfig,
}

impl Default for HttpAuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            methods: vec![HttpAuthMethod::ApiKey, HttpAuthMethod::Basic],
            api_keys: ApiKeyConfig::default(),
            jwt: JwtConfig::default(),
        }
    }
}

/// Supported HTTP authentication methods
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpAuthMethod {
    /// API key authentication via Bearer token
    ApiKey,
    /// Basic HTTP authentication
    Basic,
    /// JWT authentication
    Jwt,
}

/// API key configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApiKeyConfig {
    /// List of valid API keys
    #[serde(default)]
    pub keys: Vec<String>,
}

/// JWT configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtConfig {
    /// Secret key for JWT signing/verification (HS256)
    #[serde(default)]
    pub secret: String,
    /// Expected issuer (iss claim)
    #[serde(default)]
    pub issuer: Option<String>,
    /// Expected audience (aud claim)
    #[serde(default)]
    pub audience: Option<String>,
    /// Token expiration time in seconds (default: 3600 = 1 hour)
    #[serde(default = "default_jwt_expiration")]
    pub expiration_secs: u64,
}

fn default_jwt_expiration() -> u64 {
    3600
}

impl Default for JwtConfig {
    fn default() -> Self {
        Self {
            secret: String::new(),
            issuer: Some("vibesql".to_string()),
            audience: Some("vibesql-api".to_string()),
            expiration_secs: default_jwt_expiration(),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: 5432,
            max_connections: 100,
            ssl_enabled: false,
            ssl_cert: None,
            ssl_key: None,
            graphql_allow_raw_where: false,
            busy_timeout_ms: vibesql_executor::DEFAULT_BUSY_TIMEOUT_MS,
            idle_in_transaction_timeout_ms: 0,
        }
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self { method: "trust".to_string(), password_file: None }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self { level: "info".to_string(), file: None }
    }
}

impl Config {
    /// Load configuration from file
    /// Searches for vibesql-server.toml in:
    /// 1. Current directory
    /// 2. $HOME/.config/vibesql/
    /// 3. /etc/vibesql/
    pub fn load() -> Result<Self> {
        for path in Self::search_paths() {
            if path.exists() {
                let contents = fs::read_to_string(&path)?;
                let mut config: Config = toml::from_str(&contents)?;
                config.apply_env_overrides();
                return Ok(config);
            }
        }

        // No config file found, return error
        Err(anyhow::anyhow!("No configuration file found"))
    }

    /// Load the configuration the server binary runs with.
    ///
    /// Searches the same locations as [`Config::load`]. When no file exists
    /// the defaults are used (with environment overrides applied, so e.g.
    /// `VIBESQL_STORAGE_DATA_DIR` works without a file); the returned flag is
    /// `false` in that case. A file that exists but cannot be read or parsed
    /// is an **error**, never a silent fallback to defaults: falling back
    /// would, for instance, quietly turn a durable `[storage]` deployment into
    /// an in-memory one.
    pub fn load_or_default() -> Result<(Self, bool)> {
        for path in Self::search_paths() {
            if path.exists() {
                return Self::load_from(&path)
                    .map(|config| (config, true))
                    .map_err(|e| anyhow::anyhow!("invalid config file {}: {e}", path.display()));
            }
        }
        let mut config = Config::default();
        config.apply_env_overrides();
        Ok((config, false))
    }

    fn search_paths() -> Vec<PathBuf> {
        vec![
            PathBuf::from("vibesql-server.toml"),
            dirs::config_dir()
                .map(|p| p.join("vibesql").join("vibesql-server.toml"))
                .unwrap_or_default(),
            PathBuf::from("/etc/vibesql/vibesql-server.toml"),
        ]
    }

    /// Reject invalid or ambiguous combinations before anything starts.
    pub fn validate(&self) -> Result<()> {
        let storage = &self.storage;
        if storage.is_durable() && self.replication.enabled {
            return Err(anyhow::anyhow!(
                "[storage] data_dir (durable standalone mode) and [replication] enabled = true \
                 are mutually exclusive: replicated mode persists through \
                 [replication] data_dir. Unset one of them."
            ));
        }
        if !storage.is_durable() && !storage.databases.is_empty() {
            return Err(anyhow::anyhow!(
                "[storage] databases is set but [storage] data_dir is not: the database \
                 allow-list only applies to durable mode"
            ));
        }
        if storage.is_durable() {
            storage.durability_mode()?;
            for name in &storage.databases {
                crate::persistence::validate_database_name(name)?;
            }
        }
        Ok(())
    }

    /// Load configuration from specific file
    #[allow(dead_code)]
    pub fn load_from(path: &PathBuf) -> Result<Self> {
        let contents = fs::read_to_string(path)?;
        let mut config: Config = toml::from_str(&contents)?;
        config.apply_env_overrides();
        Ok(config)
    }

    /// Apply environment variable overrides to the configuration.
    ///
    /// Environment variables with the `VIBESQL_` prefix override configuration file values.
    /// This follows the precedence: environment variable > config file > default.
    ///
    /// # Supported Environment Variables
    ///
    /// | Environment Variable | Config Path |
    /// |---------------------|-------------|
    /// | `VIBESQL_SERVER_HOST` | `server.host` |
    /// | `VIBESQL_SERVER_PORT` | `server.port` |
    /// | `VIBESQL_SERVER_MAX_CONNECTIONS` | `server.max_connections` |
    /// | `VIBESQL_SERVER_SSL_ENABLED` | `server.ssl_enabled` |
    /// | `VIBESQL_SERVER_SSL_CERT` | `server.ssl_cert` |
    /// | `VIBESQL_SERVER_SSL_KEY` | `server.ssl_key` |
    /// | `VIBESQL_SERVER_GRAPHQL_ALLOW_RAW_WHERE` | `server.graphql_allow_raw_where` |
    /// | `VIBESQL_SERVER_BUSY_TIMEOUT_MS` | `server.busy_timeout_ms` |
    /// | `VIBESQL_SERVER_IDLE_IN_TRANSACTION_TIMEOUT_MS` | `server.idle_in_transaction_timeout_ms` |
    /// | `VIBESQL_AUTH_METHOD` | `auth.method` |
    /// | `VIBESQL_AUTH_PASSWORD_FILE` | `auth.password_file` |
    /// | `VIBESQL_LOG_LEVEL` | `logging.level` |
    /// | `VIBESQL_LOG_FILE` | `logging.file` |
    /// | `VIBESQL_HTTP_ENABLED` | `http.enabled` |
    /// | `VIBESQL_HTTP_HOST` | `http.host` |
    /// | `VIBESQL_HTTP_PORT` | `http.port` |
    /// | `VIBESQL_HTTP_AUTH_ENABLED` | `http.auth.enabled` |
    /// | `VIBESQL_HTTP_AUTH_METHODS` | `http.auth.methods` |
    /// | `VIBESQL_HTTP_AUTH_API_KEYS` | `http.auth.api_keys.keys` |
    /// | `VIBESQL_HTTP_AUTH_JWT_SECRET` | `http.auth.jwt.secret` |
    /// | `VIBESQL_HTTP_AUTH_JWT_ISSUER` | `http.auth.jwt.issuer` |
    /// | `VIBESQL_HTTP_AUTH_JWT_AUDIENCE` | `http.auth.jwt.audience` |
    /// | `VIBESQL_HTTP_AUTH_JWT_EXPIRATION` | `http.auth.jwt.expiration_secs` |
    /// | `VIBESQL_REPLICATION_ENABLED` | `replication.enabled` |
    /// | `VIBESQL_REPLICATION_CLUSTER_CONFIG` | `replication.cluster_config` |
    /// | `VIBESQL_REPLICATION_NODE_ID` | `replication.node_id` |
    /// | `VIBESQL_REPLICATION_DATA_DIR` | `replication.data_dir` |
    /// | `VIBESQL_REPLICATION_STALENESS_BEACON_MS` | `replication.staleness_beacon_ms` |
    /// | `VIBESQL_REPLICATION_LINEARIZABLE_READ_POLICY` | `replication.linearizable_read_policy` |
    /// | `VIBESQL_REPLICATION_LEASE_READ_SAFETY_MARGIN_MS` | `replication.lease_read_safety_margin_ms` |
    /// | `VIBESQL_STORAGE_DATA_DIR` | `storage.data_dir` (empty value unsets it) |
    /// | `VIBESQL_STORAGE_DURABILITY` | `storage.durability` (validated at startup) |
    /// | `VIBESQL_STORAGE_CHECKPOINT_INTERVAL_SECS` | `storage.checkpoint_interval_secs` |
    /// | `VIBESQL_STORAGE_KEEP_CHECKPOINTS` | `storage.keep_checkpoints` |
    /// | `VIBESQL_STORAGE_RECOVER_FALLBACK` | `storage.recover_fallback` |
    /// | `VIBESQL_STORAGE_DATABASES` | `storage.databases` (comma-separated) |
    pub fn apply_env_overrides(&mut self) {
        // Server configuration
        if let Ok(val) = env::var("VIBESQL_SERVER_HOST") {
            self.server.host = val;
        }
        if let Ok(val) = env::var("VIBESQL_SERVER_PORT") {
            if let Ok(port) = val.parse() {
                self.server.port = port;
            }
        }
        if let Ok(val) = env::var("VIBESQL_SERVER_MAX_CONNECTIONS") {
            if let Ok(max_conn) = val.parse() {
                self.server.max_connections = max_conn;
            }
        }
        if let Ok(val) = env::var("VIBESQL_SERVER_SSL_ENABLED") {
            self.server.ssl_enabled = parse_bool(&val);
        }
        if let Ok(val) = env::var("VIBESQL_SERVER_SSL_CERT") {
            self.server.ssl_cert = Some(PathBuf::from(val));
        }
        if let Ok(val) = env::var("VIBESQL_SERVER_SSL_KEY") {
            self.server.ssl_key = Some(PathBuf::from(val));
        }
        if let Ok(val) = env::var("VIBESQL_SERVER_GRAPHQL_ALLOW_RAW_WHERE") {
            self.server.graphql_allow_raw_where = parse_bool(&val);
        }
        if let Ok(val) = env::var("VIBESQL_SERVER_BUSY_TIMEOUT_MS") {
            if let Ok(ms) = val.parse() {
                self.server.busy_timeout_ms = ms;
            }
        }
        if let Ok(val) = env::var("VIBESQL_SERVER_IDLE_IN_TRANSACTION_TIMEOUT_MS") {
            if let Ok(ms) = val.parse() {
                self.server.idle_in_transaction_timeout_ms = ms;
            }
        }

        // Auth configuration
        if let Ok(val) = env::var("VIBESQL_AUTH_METHOD") {
            self.auth.method = val;
        }
        if let Ok(val) = env::var("VIBESQL_AUTH_PASSWORD_FILE") {
            self.auth.password_file = Some(PathBuf::from(val));
        }

        // Logging configuration
        if let Ok(val) = env::var("VIBESQL_LOG_LEVEL") {
            self.logging.level = val;
        }
        if let Ok(val) = env::var("VIBESQL_LOG_FILE") {
            self.logging.file = Some(PathBuf::from(val));
        }

        // HTTP configuration
        if let Ok(val) = env::var("VIBESQL_HTTP_ENABLED") {
            self.http.enabled = parse_bool(&val);
        }
        if let Ok(val) = env::var("VIBESQL_HTTP_HOST") {
            self.http.host = val;
        }
        if let Ok(val) = env::var("VIBESQL_HTTP_PORT") {
            if let Ok(port) = val.parse() {
                self.http.port = port;
            }
        }

        // HTTP Auth configuration
        if let Ok(val) = env::var("VIBESQL_HTTP_AUTH_ENABLED") {
            self.http.auth.enabled = parse_bool(&val);
        }
        if let Ok(val) = env::var("VIBESQL_HTTP_AUTH_METHODS") {
            let methods: Vec<HttpAuthMethod> = val
                .split(',')
                .filter_map(|s| match s.trim().to_lowercase().as_str() {
                    "api_key" => Some(HttpAuthMethod::ApiKey),
                    "basic" => Some(HttpAuthMethod::Basic),
                    "jwt" => Some(HttpAuthMethod::Jwt),
                    _ => None,
                })
                .collect();
            if !methods.is_empty() {
                self.http.auth.methods = methods;
            }
        }
        if let Ok(val) = env::var("VIBESQL_HTTP_AUTH_API_KEYS") {
            let keys: Vec<String> =
                val.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            if !keys.is_empty() {
                self.http.auth.api_keys.keys = keys;
            }
        }

        // JWT configuration
        if let Ok(val) = env::var("VIBESQL_HTTP_AUTH_JWT_SECRET") {
            self.http.auth.jwt.secret = val;
        }
        if let Ok(val) = env::var("VIBESQL_HTTP_AUTH_JWT_ISSUER") {
            self.http.auth.jwt.issuer = Some(val);
        }
        if let Ok(val) = env::var("VIBESQL_HTTP_AUTH_JWT_AUDIENCE") {
            self.http.auth.jwt.audience = Some(val);
        }
        if let Ok(val) = env::var("VIBESQL_HTTP_AUTH_JWT_EXPIRATION") {
            if let Ok(secs) = val.parse() {
                self.http.auth.jwt.expiration_secs = secs;
            }
        }

        // Replication configuration
        if let Ok(val) = env::var("VIBESQL_REPLICATION_ENABLED") {
            self.replication.enabled = parse_bool(&val);
        }
        if let Ok(val) = env::var("VIBESQL_REPLICATION_CLUSTER_CONFIG") {
            self.replication.cluster_config = Some(PathBuf::from(val));
        }
        if let Ok(val) = env::var("VIBESQL_REPLICATION_NODE_ID") {
            if let Ok(id) = val.parse() {
                self.replication.node_id = Some(id);
            }
        }
        if let Ok(val) = env::var("VIBESQL_REPLICATION_DATA_DIR") {
            self.replication.data_dir = Some(PathBuf::from(val));
        }
        if let Ok(val) = env::var("VIBESQL_REPLICATION_STALENESS_BEACON_MS") {
            if let Ok(ms) = val.parse() {
                self.replication.staleness_beacon_ms = ms;
            }
        }
        if let Ok(val) = env::var("VIBESQL_REPLICATION_LINEARIZABLE_READ_POLICY") {
            // An unrecognized value keeps the current (by default the safe
            // ReadIndex) policy, like the other malformed overrides here.
            if let Ok(policy) = val.parse() {
                self.replication.linearizable_read_policy = policy;
            }
        }
        if let Ok(val) = env::var("VIBESQL_REPLICATION_LEASE_READ_SAFETY_MARGIN_MS") {
            if let Ok(ms) = val.parse() {
                self.replication.lease_read_safety_margin_ms = Some(ms);
            }
        }

        // Durable standalone storage (#6773)
        if let Ok(val) = env::var("VIBESQL_STORAGE_DATA_DIR") {
            let val = val.trim();
            self.storage.data_dir = (!val.is_empty()).then(|| PathBuf::from(val));
        }
        if let Ok(val) = env::var("VIBESQL_STORAGE_DURABILITY") {
            // Kept verbatim: an invalid value fails `validate()` at startup
            // instead of silently keeping the configured mode.
            self.storage.durability = val;
        }
        if let Ok(val) = env::var("VIBESQL_STORAGE_CHECKPOINT_INTERVAL_SECS") {
            if let Ok(secs) = val.parse() {
                self.storage.checkpoint_interval_secs = secs;
            }
        }
        if let Ok(val) = env::var("VIBESQL_STORAGE_KEEP_CHECKPOINTS") {
            if let Ok(keep) = val.parse() {
                self.storage.keep_checkpoints = keep;
            }
        }
        if let Ok(val) = env::var("VIBESQL_STORAGE_RECOVER_FALLBACK") {
            self.storage.recover_fallback = parse_bool(&val);
        }
        if let Ok(val) = env::var("VIBESQL_STORAGE_DATABASES") {
            self.storage.databases =
                val.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }
    }
}

/// Parse a string value as a boolean.
/// Accepts "true", "1", "yes", "on" as true (case-insensitive).
/// All other values are considered false.
fn parse_bool(val: &str) -> bool {
    matches!(val.to_lowercase().as_str(), "true" | "1" | "yes" | "on")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    // Environment variable tests must be serialized to avoid interference
    static ENV_TEST_MUTEX: Mutex<()> = Mutex::new(());

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.server.host, "0.0.0.0");
        assert_eq!(config.server.port, 5432);
        assert_eq!(config.server.max_connections, 100);
        assert!(!config.server.ssl_enabled);
        assert_eq!(config.auth.method, "trust");
    }

    #[test]
    fn test_graphql_allow_raw_where_defaults_off() {
        // The legacy raw-WHERE escape hatch must be opt-in (#5448).
        let config = Config::default();
        assert!(!config.server.graphql_allow_raw_where);
    }

    #[test]
    fn test_graphql_allow_raw_where_from_toml() {
        let toml_str = r#"
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false
graphql_allow_raw_where = true

[auth]
method = "trust"

[logging]
level = "info"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(config.server.graphql_allow_raw_where);
    }

    #[test]
    fn test_graphql_allow_raw_where_toml_default_when_absent() {
        // Omitting the field must fall back to the safe default (off).
        let toml_str = r#"
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "info"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(!config.server.graphql_allow_raw_where);
    }

    #[test]
    fn test_env_override_graphql_allow_raw_where() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert!(!config.server.graphql_allow_raw_where);

        env::set_var("VIBESQL_SERVER_GRAPHQL_ALLOW_RAW_WHERE", "true");
        config.apply_env_overrides();
        assert!(config.server.graphql_allow_raw_where);
        env::remove_var("VIBESQL_SERVER_GRAPHQL_ALLOW_RAW_WHERE");
    }

    #[test]
    fn test_linearizable_read_policy_defaults_to_read_index() {
        // LeaseRead must be opt-in (#5389).
        let config = Config::default();
        assert_eq!(config.replication.linearizable_read_policy, LinearizableReadPolicy::ReadIndex);
        assert_eq!(config.replication.lease_read_safety_margin_ms, None);

        let toml_str = r#"
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "info"

[replication]
enabled = true
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.replication.linearizable_read_policy, LinearizableReadPolicy::ReadIndex);
    }

    #[test]
    fn test_linearizable_read_policy_from_toml() {
        let toml_str = r#"
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "info"

[replication]
enabled = true
linearizable_read_policy = "lease_read"
lease_read_safety_margin_ms = 150
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.replication.linearizable_read_policy, LinearizableReadPolicy::LeaseRead);
        assert_eq!(config.replication.lease_read_safety_margin_ms, Some(150));

        let bad = toml_str.replace("\"lease_read\"", "\"sometimes\"");
        assert!(toml::from_str::<Config>(&bad).is_err(), "unknown policies must not parse");
    }

    #[test]
    fn test_env_override_linearizable_read_policy() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();

        env::set_var("VIBESQL_REPLICATION_LINEARIZABLE_READ_POLICY", "lease_read");
        env::set_var("VIBESQL_REPLICATION_LEASE_READ_SAFETY_MARGIN_MS", "120");
        config.apply_env_overrides();
        assert_eq!(config.replication.linearizable_read_policy, LinearizableReadPolicy::LeaseRead);
        assert_eq!(config.replication.lease_read_safety_margin_ms, Some(120));

        // Garbage keeps the current value rather than guessing.
        env::set_var("VIBESQL_REPLICATION_LINEARIZABLE_READ_POLICY", "fastest");
        config.apply_env_overrides();
        assert_eq!(config.replication.linearizable_read_policy, LinearizableReadPolicy::LeaseRead);

        env::remove_var("VIBESQL_REPLICATION_LINEARIZABLE_READ_POLICY");
        env::remove_var("VIBESQL_REPLICATION_LEASE_READ_SAFETY_MARGIN_MS");
    }

    const MINIMAL_TOML: &str = r#"
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "info"
"#;

    #[test]
    fn test_storage_defaults_to_in_memory() {
        let config = Config::default();
        assert!(!config.storage.is_durable());
        assert_eq!(config.storage.durability, "durable");
        assert_eq!(config.storage.checkpoint_interval_secs, 60);
        assert_eq!(config.storage.keep_checkpoints, 2);
        config.validate().unwrap();

        let config: Config = toml::from_str(MINIMAL_TOML).unwrap();
        assert!(!config.storage.is_durable());
        config.validate().unwrap();
    }

    /// The documented `[storage]`-only snippet is a complete config file
    /// (#6773 review): every other section defaults when absent.
    #[test]
    fn test_storage_only_config_file_parses() {
        let config: Config =
            toml::from_str("[storage]\ndata_dir = \"/var/lib/vibesql\"\n").unwrap();
        assert_eq!(config.storage.data_dir, Some(PathBuf::from("/var/lib/vibesql")));
        assert_eq!(config.server.port, 5432);
        assert_eq!(config.server.host, "0.0.0.0");
        assert_eq!(config.auth.method, "trust");
        assert_eq!(config.logging.level, "info");
        config.validate().unwrap();

        // Partial sections fill in the rest too.
        let config: Config = toml::from_str("[server]\nport = 6543\n").unwrap();
        assert_eq!(config.server.port, 6543);
        assert_eq!(config.server.max_connections, 100);
        assert!(toml::from_str::<Config>("").is_ok());
    }

    #[test]
    fn test_storage_from_toml() {
        let toml_str = format!(
            "{MINIMAL_TOML}\n[storage]\ndata_dir = \"/var/lib/vibesql\"\ndurability = \"lazy\"\n\
             checkpoint_interval_secs = 5\nkeep_checkpoints = 3\ndatabases = [\"app\", \"audit_log\"]\n"
        );
        let config: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(config.storage.data_dir, Some(PathBuf::from("/var/lib/vibesql")));
        assert_eq!(
            config.storage.durability_mode().unwrap(),
            vibesql_storage::wal::DurabilityMode::Lazy
        );
        assert_eq!(config.storage.checkpoint_interval_secs, 5);
        assert_eq!(config.storage.keep_checkpoints, 3);
        assert_eq!(config.storage.databases, vec!["app", "audit_log"]);
        config.validate().unwrap();
    }

    #[test]
    fn test_storage_and_replication_are_mutually_exclusive() {
        let mut config = Config::default();
        config.storage.data_dir = Some(PathBuf::from("/tmp/x"));
        config.replication.enabled = true;
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("mutually exclusive"), "{err}");

        // Replication alone keeps validating exactly as before.
        config.storage.data_dir = None;
        config.validate().unwrap();
    }

    #[test]
    fn test_storage_rejects_invalid_values() {
        let mut config = Config::default();
        config.storage.data_dir = Some(PathBuf::from("/tmp/x"));
        for bad in ["volatile", "paranoid", "fast", ""] {
            config.storage.durability = bad.to_string();
            assert!(config.validate().is_err(), "durability {bad:?} must be rejected");
        }
        config.storage.durability = "DURABLE".to_string();
        config.validate().unwrap();

        config.storage.databases = vec!["../etc".to_string()];
        assert!(config.validate().is_err());
        config.storage.databases = vec!["App".to_string()];
        assert!(config.validate().is_err(), "upper case collides on case-insensitive filesystems");

        // An allow-list without a data_dir is a misconfiguration.
        config.storage.data_dir = None;
        config.storage.databases = vec!["app".to_string()];
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_env_override_storage() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();

        env::set_var("VIBESQL_STORAGE_DATA_DIR", "/data/vibesql");
        env::set_var("VIBESQL_STORAGE_DURABILITY", "lazy");
        env::set_var("VIBESQL_STORAGE_CHECKPOINT_INTERVAL_SECS", "0");
        env::set_var("VIBESQL_STORAGE_KEEP_CHECKPOINTS", "4");
        env::set_var("VIBESQL_STORAGE_RECOVER_FALLBACK", "true");
        env::set_var("VIBESQL_STORAGE_DATABASES", "app, other ,");
        config.apply_env_overrides();
        assert_eq!(config.storage.data_dir, Some(PathBuf::from("/data/vibesql")));
        assert_eq!(config.storage.durability, "lazy");
        assert_eq!(config.storage.checkpoint_interval_secs, 0);
        assert_eq!(config.storage.keep_checkpoints, 4);
        assert!(config.storage.recover_fallback);
        assert_eq!(config.storage.databases, vec!["app", "other"]);
        config.validate().unwrap();

        // An empty data dir override unsets durable mode; a bad durability
        // value is kept so startup validation rejects it.
        env::set_var("VIBESQL_STORAGE_DATA_DIR", "");
        env::set_var("VIBESQL_STORAGE_DURABILITY", "sometimes");
        env::remove_var("VIBESQL_STORAGE_DATABASES");
        config.storage.databases.clear();
        config.apply_env_overrides();
        assert_eq!(config.storage.data_dir, None);
        config.storage.data_dir = Some(PathBuf::from("/data/vibesql"));
        assert!(config.validate().is_err());

        for var in [
            "VIBESQL_STORAGE_DATA_DIR",
            "VIBESQL_STORAGE_DURABILITY",
            "VIBESQL_STORAGE_CHECKPOINT_INTERVAL_SECS",
            "VIBESQL_STORAGE_KEEP_CHECKPOINTS",
            "VIBESQL_STORAGE_RECOVER_FALLBACK",
        ] {
            env::remove_var(var);
        }
    }

    #[test]
    fn test_config_serialization() {
        let config = Config::default();
        let toml_str = toml::to_string(&config).unwrap();
        let deserialized: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(config.server.port, deserialized.server.port);
    }

    #[test]
    fn test_selective_updates_config_defaults() {
        let config = Config::default();
        assert!(config.subscriptions.selective_updates.enabled);
        assert_eq!(config.subscriptions.selective_updates.min_changed_columns, 1);
        assert!(
            (config.subscriptions.selective_updates.max_changed_columns_ratio - 0.5).abs() < 0.001
        );
    }

    #[test]
    fn test_selective_updates_config_from_toml() {
        let toml_str = r#"
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "info"

[subscriptions.selective_updates]
enabled = false
min_changed_columns = 2
max_changed_columns_ratio = 0.75
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(!config.subscriptions.selective_updates.enabled);
        assert_eq!(config.subscriptions.selective_updates.min_changed_columns, 2);
        assert!(
            (config.subscriptions.selective_updates.max_changed_columns_ratio - 0.75).abs() < 0.001
        );
    }

    #[test]
    fn test_selective_updates_config_partial_override() {
        // Test that partial config falls back to defaults for unspecified fields
        let toml_str = r#"
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "info"

[subscriptions.selective_updates]
enabled = false
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(!config.subscriptions.selective_updates.enabled);
        // Other fields should use defaults
        assert_eq!(config.subscriptions.selective_updates.min_changed_columns, 1);
        assert!(
            (config.subscriptions.selective_updates.max_changed_columns_ratio - 0.5).abs() < 0.001
        );
    }

    #[test]
    fn test_selective_updates_config_serialization() {
        let config = Config::default();
        let toml_str = toml::to_string(&config).unwrap();
        let deserialized: Config = toml::from_str(&toml_str).unwrap();

        assert_eq!(
            config.subscriptions.selective_updates.enabled,
            deserialized.subscriptions.selective_updates.enabled
        );
        assert_eq!(
            config.subscriptions.selective_updates.min_changed_columns,
            deserialized.subscriptions.selective_updates.min_changed_columns
        );
        assert!(
            (config.subscriptions.selective_updates.max_changed_columns_ratio
                - deserialized.subscriptions.selective_updates.max_changed_columns_ratio)
                .abs()
                < 0.001
        );
    }

    #[test]
    fn test_parse_bool() {
        assert!(parse_bool("true"));
        assert!(parse_bool("TRUE"));
        assert!(parse_bool("True"));
        assert!(parse_bool("1"));
        assert!(parse_bool("yes"));
        assert!(parse_bool("YES"));
        assert!(parse_bool("on"));
        assert!(parse_bool("ON"));

        assert!(!parse_bool("false"));
        assert!(!parse_bool("0"));
        assert!(!parse_bool("no"));
        assert!(!parse_bool("off"));
        assert!(!parse_bool(""));
        assert!(!parse_bool("invalid"));
    }

    #[test]
    fn test_env_override_server_host() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.server.host, "0.0.0.0");

        env::set_var("VIBESQL_SERVER_HOST", "127.0.0.1");
        config.apply_env_overrides();
        assert_eq!(config.server.host, "127.0.0.1");
        env::remove_var("VIBESQL_SERVER_HOST");
    }

    #[test]
    fn test_env_override_server_port() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.server.port, 5432);

        env::set_var("VIBESQL_SERVER_PORT", "5433");
        config.apply_env_overrides();
        assert_eq!(config.server.port, 5433);
        env::remove_var("VIBESQL_SERVER_PORT");
    }

    #[test]
    fn test_env_override_server_port_invalid() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.server.port, 5432);

        // Invalid port should be ignored
        env::set_var("VIBESQL_SERVER_PORT", "not_a_number");
        config.apply_env_overrides();
        assert_eq!(config.server.port, 5432);
        env::remove_var("VIBESQL_SERVER_PORT");
    }

    #[test]
    fn test_env_override_max_connections() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.server.max_connections, 100);

        env::set_var("VIBESQL_SERVER_MAX_CONNECTIONS", "500");
        config.apply_env_overrides();
        assert_eq!(config.server.max_connections, 500);
        env::remove_var("VIBESQL_SERVER_MAX_CONNECTIONS");
    }

    #[test]
    fn test_busy_timeout_default_file_and_env_override() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.server.busy_timeout_ms, 5000);

        let from_file: Config = toml::from_str("[server]\nbusy_timeout_ms = 250\n").unwrap();
        assert_eq!(from_file.server.busy_timeout_ms, 250);

        env::set_var("VIBESQL_SERVER_BUSY_TIMEOUT_MS", "1500");
        config.apply_env_overrides();
        assert_eq!(config.server.busy_timeout_ms, 1500);
        env::set_var("VIBESQL_SERVER_BUSY_TIMEOUT_MS", "soon");
        config.apply_env_overrides();
        assert_eq!(config.server.busy_timeout_ms, 1500, "an invalid value is ignored");
        env::remove_var("VIBESQL_SERVER_BUSY_TIMEOUT_MS");
    }

    #[test]
    fn test_idle_in_transaction_timeout_default_file_and_env_override() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        const VAR: &str = "VIBESQL_SERVER_IDLE_IN_TRANSACTION_TIMEOUT_MS";
        assert_eq!(Config::default().server.idle_in_transaction_timeout_ms, 0);
        let omitted: Config = toml::from_str("[server]\nport = 5433\n").unwrap();
        assert_eq!(omitted.server.idle_in_transaction_timeout_ms, 0);

        let mut config: Config =
            toml::from_str("[server]\nidle_in_transaction_timeout_ms = 250\n").unwrap();
        assert_eq!(config.server.idle_in_transaction_timeout_ms, 250);

        env::set_var(VAR, "1500");
        config.apply_env_overrides();
        assert_eq!(config.server.idle_in_transaction_timeout_ms, 1500);
        env::set_var(VAR, "soon");
        config.apply_env_overrides();
        assert_eq!(config.server.idle_in_transaction_timeout_ms, 1500, "invalid is ignored");
        env::set_var(VAR, "0");
        config.apply_env_overrides();
        assert_eq!(config.server.idle_in_transaction_timeout_ms, 0, "0 disables a file value");
        env::remove_var(VAR);
    }

    #[test]
    fn test_env_override_ssl_enabled() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert!(!config.server.ssl_enabled);

        env::set_var("VIBESQL_SERVER_SSL_ENABLED", "true");
        config.apply_env_overrides();
        assert!(config.server.ssl_enabled);
        env::remove_var("VIBESQL_SERVER_SSL_ENABLED");
    }

    #[test]
    fn test_env_override_ssl_cert_and_key() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert!(config.server.ssl_cert.is_none());
        assert!(config.server.ssl_key.is_none());

        env::set_var("VIBESQL_SERVER_SSL_CERT", "/path/to/cert.pem");
        env::set_var("VIBESQL_SERVER_SSL_KEY", "/path/to/key.pem");
        config.apply_env_overrides();
        assert_eq!(config.server.ssl_cert, Some(PathBuf::from("/path/to/cert.pem")));
        assert_eq!(config.server.ssl_key, Some(PathBuf::from("/path/to/key.pem")));
        env::remove_var("VIBESQL_SERVER_SSL_CERT");
        env::remove_var("VIBESQL_SERVER_SSL_KEY");
    }

    #[test]
    fn test_env_override_auth_method() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.auth.method, "trust");

        env::set_var("VIBESQL_AUTH_METHOD", "scram-sha-256");
        config.apply_env_overrides();
        assert_eq!(config.auth.method, "scram-sha-256");
        env::remove_var("VIBESQL_AUTH_METHOD");
    }

    #[test]
    fn test_env_override_auth_password_file() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert!(config.auth.password_file.is_none());

        env::set_var("VIBESQL_AUTH_PASSWORD_FILE", "/etc/vibesql/passwords");
        config.apply_env_overrides();
        assert_eq!(config.auth.password_file, Some(PathBuf::from("/etc/vibesql/passwords")));
        env::remove_var("VIBESQL_AUTH_PASSWORD_FILE");
    }

    #[test]
    fn test_env_override_log_level() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.logging.level, "info");

        env::set_var("VIBESQL_LOG_LEVEL", "debug");
        config.apply_env_overrides();
        assert_eq!(config.logging.level, "debug");
        env::remove_var("VIBESQL_LOG_LEVEL");
    }

    #[test]
    fn test_env_override_log_file() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert!(config.logging.file.is_none());

        env::set_var("VIBESQL_LOG_FILE", "/var/log/vibesql/server.log");
        config.apply_env_overrides();
        assert_eq!(config.logging.file, Some(PathBuf::from("/var/log/vibesql/server.log")));
        env::remove_var("VIBESQL_LOG_FILE");
    }

    #[test]
    fn test_env_override_http_enabled() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert!(config.http.enabled);

        env::set_var("VIBESQL_HTTP_ENABLED", "false");
        config.apply_env_overrides();
        assert!(!config.http.enabled);
        env::remove_var("VIBESQL_HTTP_ENABLED");
    }

    #[test]
    fn test_env_override_http_host() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.http.host, "0.0.0.0");

        env::set_var("VIBESQL_HTTP_HOST", "localhost");
        config.apply_env_overrides();
        assert_eq!(config.http.host, "localhost");
        env::remove_var("VIBESQL_HTTP_HOST");
    }

    #[test]
    fn test_env_override_http_port() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.http.port, 8080);

        env::set_var("VIBESQL_HTTP_PORT", "9090");
        config.apply_env_overrides();
        assert_eq!(config.http.port, 9090);
        env::remove_var("VIBESQL_HTTP_PORT");
    }

    #[test]
    fn test_env_override_multiple_values() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();

        env::set_var("VIBESQL_SERVER_HOST", "192.168.1.1");
        env::set_var("VIBESQL_SERVER_PORT", "5433");
        env::set_var("VIBESQL_AUTH_METHOD", "md5");
        env::set_var("VIBESQL_LOG_LEVEL", "warn");
        env::set_var("VIBESQL_HTTP_PORT", "8081");

        config.apply_env_overrides();

        assert_eq!(config.server.host, "192.168.1.1");
        assert_eq!(config.server.port, 5433);
        assert_eq!(config.auth.method, "md5");
        assert_eq!(config.logging.level, "warn");
        assert_eq!(config.http.port, 8081);

        env::remove_var("VIBESQL_SERVER_HOST");
        env::remove_var("VIBESQL_SERVER_PORT");
        env::remove_var("VIBESQL_AUTH_METHOD");
        env::remove_var("VIBESQL_LOG_LEVEL");
        env::remove_var("VIBESQL_HTTP_PORT");
    }

    #[test]
    fn test_env_override_http_auth_enabled() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert!(!config.http.auth.enabled);

        env::set_var("VIBESQL_HTTP_AUTH_ENABLED", "true");
        config.apply_env_overrides();
        assert!(config.http.auth.enabled);
        env::remove_var("VIBESQL_HTTP_AUTH_ENABLED");
    }

    #[test]
    fn test_env_override_http_auth_enabled_false() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        config.http.auth.enabled = true;

        env::set_var("VIBESQL_HTTP_AUTH_ENABLED", "false");
        config.apply_env_overrides();
        assert!(!config.http.auth.enabled);
        env::remove_var("VIBESQL_HTTP_AUTH_ENABLED");
    }

    #[test]
    fn test_env_override_http_auth_methods() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        // Default methods are api_key and basic
        assert_eq!(config.http.auth.methods.len(), 2);
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::ApiKey));
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::Basic));

        env::set_var("VIBESQL_HTTP_AUTH_METHODS", "jwt,api_key");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.methods.len(), 2);
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::Jwt));
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::ApiKey));
        assert!(!config.http.auth.methods.contains(&HttpAuthMethod::Basic));
        env::remove_var("VIBESQL_HTTP_AUTH_METHODS");
    }

    #[test]
    fn test_env_override_http_auth_methods_case_insensitive() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();

        env::set_var("VIBESQL_HTTP_AUTH_METHODS", "JWT, API_KEY, BASIC");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.methods.len(), 3);
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::Jwt));
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::ApiKey));
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::Basic));
        env::remove_var("VIBESQL_HTTP_AUTH_METHODS");
    }

    #[test]
    fn test_env_override_http_auth_methods_invalid_ignored() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();

        // Invalid methods should be silently ignored
        env::set_var("VIBESQL_HTTP_AUTH_METHODS", "jwt,invalid_method,basic,unknown");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.methods.len(), 2);
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::Jwt));
        assert!(config.http.auth.methods.contains(&HttpAuthMethod::Basic));
        env::remove_var("VIBESQL_HTTP_AUTH_METHODS");
    }

    #[test]
    fn test_env_override_http_auth_methods_empty_preserves_default() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        let original_methods = config.http.auth.methods.clone();

        // Empty value should preserve default
        env::set_var("VIBESQL_HTTP_AUTH_METHODS", "");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.methods, original_methods);
        env::remove_var("VIBESQL_HTTP_AUTH_METHODS");
    }

    #[test]
    fn test_env_override_http_auth_methods_all_invalid_preserves_default() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        let original_methods = config.http.auth.methods.clone();

        // All invalid values should preserve default
        env::set_var("VIBESQL_HTTP_AUTH_METHODS", "invalid,unknown,bad");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.methods, original_methods);
        env::remove_var("VIBESQL_HTTP_AUTH_METHODS");
    }

    #[test]
    fn test_env_override_http_auth_api_keys() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert!(config.http.auth.api_keys.keys.is_empty());

        env::set_var("VIBESQL_HTTP_AUTH_API_KEYS", "key1,key2,key3");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.api_keys.keys.len(), 3);
        assert!(config.http.auth.api_keys.keys.contains(&"key1".to_string()));
        assert!(config.http.auth.api_keys.keys.contains(&"key2".to_string()));
        assert!(config.http.auth.api_keys.keys.contains(&"key3".to_string()));
        env::remove_var("VIBESQL_HTTP_AUTH_API_KEYS");
    }

    #[test]
    fn test_env_override_http_auth_api_keys_trims_whitespace() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();

        env::set_var("VIBESQL_HTTP_AUTH_API_KEYS", " key1 , key2 , key3 ");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.api_keys.keys.len(), 3);
        assert!(config.http.auth.api_keys.keys.contains(&"key1".to_string()));
        assert!(config.http.auth.api_keys.keys.contains(&"key2".to_string()));
        assert!(config.http.auth.api_keys.keys.contains(&"key3".to_string()));
        env::remove_var("VIBESQL_HTTP_AUTH_API_KEYS");
    }

    #[test]
    fn test_env_override_http_auth_api_keys_empty_values_ignored() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();

        // Empty values between commas should be ignored
        env::set_var("VIBESQL_HTTP_AUTH_API_KEYS", "key1,,key2,  ,key3");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.api_keys.keys.len(), 3);
        assert!(config.http.auth.api_keys.keys.contains(&"key1".to_string()));
        assert!(config.http.auth.api_keys.keys.contains(&"key2".to_string()));
        assert!(config.http.auth.api_keys.keys.contains(&"key3".to_string()));
        env::remove_var("VIBESQL_HTTP_AUTH_API_KEYS");
    }

    #[test]
    fn test_env_override_http_auth_api_keys_empty_preserves_default() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        // Pre-populate with a key
        config.http.auth.api_keys.keys = vec!["original-key".to_string()];

        // Empty value should preserve existing keys
        env::set_var("VIBESQL_HTTP_AUTH_API_KEYS", "");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.api_keys.keys, vec!["original-key".to_string()]);
        env::remove_var("VIBESQL_HTTP_AUTH_API_KEYS");
    }

    #[test]
    fn test_env_override_http_auth_api_keys_single_key() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();

        env::set_var("VIBESQL_HTTP_AUTH_API_KEYS", "single-key");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.api_keys.keys.len(), 1);
        assert_eq!(config.http.auth.api_keys.keys[0], "single-key");
        env::remove_var("VIBESQL_HTTP_AUTH_API_KEYS");
    }

    #[test]
    fn test_env_override_jwt_secret() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.http.auth.jwt.secret, "");

        env::set_var("VIBESQL_HTTP_AUTH_JWT_SECRET", "my-super-secret-key");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.jwt.secret, "my-super-secret-key");
        env::remove_var("VIBESQL_HTTP_AUTH_JWT_SECRET");
    }

    #[test]
    fn test_env_override_jwt_issuer() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.http.auth.jwt.issuer, Some("vibesql".to_string()));

        env::set_var("VIBESQL_HTTP_AUTH_JWT_ISSUER", "custom-issuer");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.jwt.issuer, Some("custom-issuer".to_string()));
        env::remove_var("VIBESQL_HTTP_AUTH_JWT_ISSUER");
    }

    #[test]
    fn test_env_override_jwt_audience() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.http.auth.jwt.audience, Some("vibesql-api".to_string()));

        env::set_var("VIBESQL_HTTP_AUTH_JWT_AUDIENCE", "custom-audience");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.jwt.audience, Some("custom-audience".to_string()));
        env::remove_var("VIBESQL_HTTP_AUTH_JWT_AUDIENCE");
    }

    #[test]
    fn test_env_override_jwt_expiration() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.http.auth.jwt.expiration_secs, 3600);

        env::set_var("VIBESQL_HTTP_AUTH_JWT_EXPIRATION", "7200");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.jwt.expiration_secs, 7200);
        env::remove_var("VIBESQL_HTTP_AUTH_JWT_EXPIRATION");
    }

    #[test]
    fn test_env_override_jwt_expiration_invalid() {
        let _lock = ENV_TEST_MUTEX.lock().unwrap();
        let mut config = Config::default();
        assert_eq!(config.http.auth.jwt.expiration_secs, 3600);

        // Invalid expiration should be ignored
        env::set_var("VIBESQL_HTTP_AUTH_JWT_EXPIRATION", "not_a_number");
        config.apply_env_overrides();
        assert_eq!(config.http.auth.jwt.expiration_secs, 3600);
        env::remove_var("VIBESQL_HTTP_AUTH_JWT_EXPIRATION");
    }
}
