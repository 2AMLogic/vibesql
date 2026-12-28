# VibeSQL Server Configuration

This document describes the configuration options for the VibeSQL server (`vibesql-server`).

## Configuration File

The server looks for configuration in the following locations (in order):

1. `vibesql-server.toml` in the current directory
2. `~/.config/vibesql/vibesql-server.toml`
3. `/etc/vibesql/vibesql-server.toml`

If no configuration file is found, the server starts with the built-in
defaults (environment variable overrides still apply). A configuration file
that exists but cannot be read or parsed is a **startup error**, as is an
invalid combination of options (see `Config::validate`): the server never
silently falls back to defaults, which could turn a durable deployment into an
in-memory one.

Every section is optional and every key in `[server]`, `[auth]` and
`[logging]` has a default, so a file containing only a `[storage]` section is
a complete configuration.

## Environment Variable Overrides

Environment variables with the `VIBESQL_` prefix override configuration file values. This is useful for containerized deployments (Docker, Kubernetes) where configuration files may not be easily mounted, or when secrets should be injected via environment variables.

### Precedence

Configuration values are resolved in this order (highest to lowest priority):

1. **Environment variable** (highest priority)
2. **Configuration file**
3. **Default value** (lowest priority)

### Supported Environment Variables

| Environment Variable | Config Path | Example |
|---------------------|-------------|---------|
| `VIBESQL_SERVER_HOST` | `server.host` | `0.0.0.0` |
| `VIBESQL_SERVER_PORT` | `server.port` | `5432` |
| `VIBESQL_SERVER_MAX_CONNECTIONS` | `server.max_connections` | `100` |
| `VIBESQL_SERVER_SSL_ENABLED` | `server.ssl_enabled` | `true` |
| `VIBESQL_SERVER_SSL_CERT` | `server.ssl_cert` | `/path/to/cert.pem` |
| `VIBESQL_SERVER_SSL_KEY` | `server.ssl_key` | `/path/to/key.pem` |
| `VIBESQL_SERVER_BUSY_TIMEOUT_MS` | `server.busy_timeout_ms` | `5000` |
| `VIBESQL_SERVER_IDLE_IN_TRANSACTION_TIMEOUT_MS` | `server.idle_in_transaction_timeout_ms` | `30000` |
| `VIBESQL_AUTH_METHOD` | `auth.method` | `scram-sha-256` |
| `VIBESQL_AUTH_PASSWORD_FILE` | `auth.password_file` | `/etc/vibesql/passwords` |
| `VIBESQL_LOG_LEVEL` | `logging.level` | `info` |
| `VIBESQL_LOG_FILE` | `logging.file` | `/var/log/vibesql/server.log` |
| `VIBESQL_HTTP_ENABLED` | `http.enabled` | `true` |
| `VIBESQL_HTTP_HOST` | `http.host` | `0.0.0.0` |
| `VIBESQL_HTTP_PORT` | `http.port` | `8080` |
| `VIBESQL_HTTP_AUTH_ENABLED` | `http.auth.enabled` | `true` |
| `VIBESQL_HTTP_AUTH_METHODS` | `http.auth.methods` | `api_key,jwt,basic` |
| `VIBESQL_HTTP_AUTH_API_KEYS` | `http.auth.api_keys.keys` | `key1,key2,key3` |
| `VIBESQL_HTTP_AUTH_JWT_SECRET` | `http.auth.jwt.secret` | `your-secret-key` |
| `VIBESQL_HTTP_AUTH_JWT_ISSUER` | `http.auth.jwt.issuer` | `vibesql` |
| `VIBESQL_HTTP_AUTH_JWT_AUDIENCE` | `http.auth.jwt.audience` | `vibesql-api` |
| `VIBESQL_HTTP_AUTH_JWT_EXPIRATION` | `http.auth.jwt.expiration_secs` | `3600` |
| `VIBESQL_STORAGE_DATA_DIR` | `storage.data_dir` (empty value unsets it) | `/var/lib/vibesql` |
| `VIBESQL_STORAGE_DURABILITY` | `storage.durability` | `durable` |
| `VIBESQL_STORAGE_CHECKPOINT_INTERVAL_SECS` | `storage.checkpoint_interval_secs` | `60` |
| `VIBESQL_STORAGE_KEEP_CHECKPOINTS` | `storage.keep_checkpoints` | `2` |
| `VIBESQL_STORAGE_RECOVER_FALLBACK` | `storage.recover_fallback` | `false` |
| `VIBESQL_STORAGE_DATABASES` | `storage.databases` (comma-separated) | `app,audit` |

### Boolean Values

Boolean environment variables accept the following values (case-insensitive):
- **True**: `true`, `1`, `yes`, `on`
- **False**: any other value (e.g., `false`, `0`, `no`, `off`)

### List Values

Some environment variables accept comma-separated lists:

- **`VIBESQL_HTTP_AUTH_METHODS`**: Comma-separated list of authentication methods.
  - Valid values: `api_key`, `basic`, `jwt` (case-insensitive)
  - Invalid values are silently ignored
  - Example: `api_key,jwt` or `API_KEY, JWT, BASIC`

- **`VIBESQL_HTTP_AUTH_API_KEYS`**: Comma-separated list of valid API keys.
  - Values are trimmed of whitespace
  - Empty values are ignored
  - Example: `secret-key-1,secret-key-2,secret-key-3`

### Example: Docker Deployment

```bash
docker run -d \
  -e VIBESQL_SERVER_HOST=0.0.0.0 \
  -e VIBESQL_SERVER_PORT=5432 \
  -e VIBESQL_AUTH_METHOD=scram-sha-256 \
  -e VIBESQL_LOG_LEVEL=info \
  -e VIBESQL_HTTP_ENABLED=true \
  -e VIBESQL_HTTP_PORT=8080 \
  -e VIBESQL_HTTP_AUTH_METHODS=api_key,jwt \
  -e VIBESQL_HTTP_AUTH_API_KEYS=secret-key-1,secret-key-2 \
  vibesql-server
```

### Example: Kubernetes ConfigMap/Secret

```yaml
apiVersion: v1
kind: Pod
metadata:
  name: vibesql-server
spec:
  containers:
  - name: vibesql
    image: vibesql-server
    env:
    - name: VIBESQL_SERVER_HOST
      value: "0.0.0.0"
    - name: VIBESQL_SERVER_PORT
      value: "5432"
    - name: VIBESQL_AUTH_METHOD
      valueFrom:
        secretKeyRef:
          name: vibesql-secrets
          key: auth-method
    - name: VIBESQL_LOG_LEVEL
      valueFrom:
        configMapKeyRef:
          name: vibesql-config
          key: log-level
    - name: VIBESQL_HTTP_AUTH_ENABLED
      value: "true"
    - name: VIBESQL_HTTP_AUTH_METHODS
      value: "api_key,jwt"
    - name: VIBESQL_HTTP_AUTH_API_KEYS
      valueFrom:
        secretKeyRef:
          name: vibesql-secrets
          key: api-keys
    - name: VIBESQL_HTTP_AUTH_JWT_SECRET
      valueFrom:
        secretKeyRef:
          name: vibesql-secrets
          key: jwt-secret
    - name: VIBESQL_HTTP_AUTH_JWT_ISSUER
      value: "vibesql"
    - name: VIBESQL_HTTP_AUTH_JWT_AUDIENCE
      value: "vibesql-api"
```

## Configuration Format

The configuration file uses [TOML](https://toml.io) format.

## Complete Example

```toml
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false
busy_timeout_ms = 5000
# idle_in_transaction_timeout_ms = 30000  # default 0 (disabled)
# ssl_cert = "/path/to/cert.pem"
# ssl_key = "/path/to/key.pem"

[auth]
method = "trust"
# password_file = "/path/to/passwords"

[logging]
level = "info"
# file = "/var/log/vibesql/server.log"

[http]
enabled = true
host = "0.0.0.0"
port = 8080

[http.auth]
enabled = false
methods = ["api_key", "basic"]

[http.auth.api_keys]
keys = []

[http.auth.jwt]
secret = ""
issuer = "vibesql"
audience = "vibesql-api"
expiration_secs = 3600

[observability]
# See docs/observability/metrics.md for details

[subscriptions]
max_per_connection = 100
max_global = 10000
max_result_rows = 10000
rate_limit_per_second = 10
channel_buffer_size = 64
slow_consumer_threshold_percent = 80

[subscriptions.selective_updates]
enabled = true
min_changed_columns = 1
max_changed_columns_ratio = 0.5

[storage]
# Unset (the default): every database is in memory and lost on restart.
# Set: every database is WAL-backed under this directory (see "Durable
# Single-Node Deployment" below). Mutually exclusive with [replication].
# data_dir = "/var/lib/vibesql"
durability = "durable"          # or "lazy"
checkpoint_interval_secs = 60   # 0 = only at graceful shutdown
keep_checkpoints = 2
recover_fallback = false
databases = []                  # empty = any valid name, created on first use
```

## Configuration Sections

### Server (`[server]`)

Core server settings.

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `host` | string | `"0.0.0.0"` | Host address to bind to |
| `port` | integer | `5432` | Port to listen on (PostgreSQL wire protocol) |
| `max_connections` | integer | `100` | Maximum concurrent connections |
| `ssl_enabled` | boolean | `false` | Enable SSL/TLS encryption |
| `ssl_cert` | string | - | Path to SSL certificate file (required if SSL enabled) |
| `ssl_key` | string | - | Path to SSL private key file (required if SSL enabled) |
| `busy_timeout_ms` | integer | `5000` | How long a write waits for a standalone database's single-writer lock before failing with SQLSTATE `55006` ([details](#transactions-and-concurrency-standalone)) |
| `idle_in_transaction_timeout_ms` | integer | `0` (disabled) | How long a pgwire session holding the writer lock in an open transaction may stay idle before it is rolled back and disconnected with SQLSTATE `25P03` ([details](#transactions-and-concurrency-standalone)) |

### Authentication (`[auth]`)

PostgreSQL wire protocol authentication settings.

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `method` | string | `"trust"` | Authentication method: `trust`, `password`, `md5`, `scram-sha-256` |
| `password_file` | string | - | Path to password file (for file-based auth) |

### Logging (`[logging]`)

Logging configuration.

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `level` | string | `"info"` | Log level: `trace`, `debug`, `info`, `warn`, `error` |
| `file` | string | - | Path to log file (logs to stderr if not set) |

### HTTP API (`[http]`)

REST API and Server-Sent Events configuration.

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `enabled` | boolean | `true` | Enable HTTP REST API |
| `host` | string | `"0.0.0.0"` | HTTP server host |
| `port` | integer | `8080` | HTTP server port |

#### HTTP Authentication (`[http.auth]`)

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `enabled` | boolean | `false` | Enable authentication for HTTP API |
| `methods` | array | `["api_key", "basic"]` | Allowed auth methods: `api_key`, `basic`, `jwt` |

See [HTTP API documentation](http-api.md) for more details.

### Subscriptions (`[subscriptions]`)

Real-time subscription configuration for managing resource limits and behavior.

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `max_per_connection` | integer | `100` | Maximum subscriptions per connection |
| `max_global` | integer | `10000` | Maximum total subscriptions across all connections |
| `max_result_rows` | integer | `10000` | Maximum rows per subscription result set |
| `rate_limit_per_second` | integer | `10` | Maximum subscription creations per second per connection |
| `channel_buffer_size` | integer | `64` | Update channel buffer size per subscription |
| `slow_consumer_threshold_percent` | integer | `80` | Buffer fill percentage that triggers slow consumer warnings |

#### Selective Updates (`[subscriptions.selective_updates]`)

Controls when the server sends partial row updates (only changed columns) instead of full rows. This optimization reduces bandwidth for wide tables where only a few columns change frequently.

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `enabled` | boolean | `true` | Enable selective column updates |
| `min_changed_columns` | integer | `1` | Minimum columns that must change to use selective update |
| `max_changed_columns_ratio` | float | `0.5` | Maximum ratio of changed columns before falling back to full row |

**How selective updates work:**

When a subscription detects row updates, the server compares the old and new row values:

1. If `enabled` is `false`, always send full rows
2. If fewer than `min_changed_columns` columns changed, send full row
3. If the ratio of changed columns exceeds `max_changed_columns_ratio`, send full row
4. Otherwise, send only the changed columns (plus primary key columns for row identification)

**Use cases:**

- **Disable for debugging**: Set `enabled = false` to always see full row updates, making it easier to debug subscription behavior

- **Wide tables (many columns)**: Lower `max_changed_columns_ratio` (e.g., `0.3`) to be more aggressive about using selective updates, since bandwidth savings are larger

- **Narrow tables (few columns)**: Consider disabling or using a higher ratio, as the overhead of partial updates may not be worth the bandwidth savings

**Example configurations:**

```toml
# Disable selective updates (for debugging)
[subscriptions.selective_updates]
enabled = false

# Aggressive selective updates for wide tables
[subscriptions.selective_updates]
enabled = true
min_changed_columns = 1
max_changed_columns_ratio = 0.3

# Conservative selective updates
[subscriptions.selective_updates]
enabled = true
min_changed_columns = 2
max_changed_columns_ratio = 0.7
```

### Storage (`[storage]`)

Durable single-node storage for standalone mode (#6773). With `data_dir`
unset the server is in-memory, exactly as before.

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `data_dir` | path | unset | Directory for every database's WAL and checkpoints. Created if missing; must be writable. Unset = in-memory. |
| `durability` | string | `"durable"` | `"durable"`: each acknowledged write is fsynced. `"lazy"`: each acknowledged write is written to the WAL file but fsynced only at checkpoints/shutdown. |
| `checkpoint_interval_secs` | integer | `60` | Seconds between periodic checkpoints. Skipped when nothing changed, deferred while a transaction is open. `0` disables (a checkpoint is still written at graceful shutdown). |
| `keep_checkpoints` | integer | `2` | Checkpoint files kept per database (minimum 1). |
| `recover_fallback` | bool | `false` | Recover from an older checkpoint when the newest is unreadable (logged loudly). Off: an unreadable newest checkpoint fails startup. |
| `databases` | list | `[]` | Allow-list of database names. Empty: any valid name is served and persisted on first use. Non-empty: only these names plus `default` are served, all recovered at startup. |

Startup fails if `data_dir` is set together with `[replication] enabled = true`
(replicated mode persists through `[replication] data_dir` instead), if
`durability` is not `durable`/`lazy`, if `databases` names are invalid, or if
`databases` is set without `data_dir`.

## Durable Single-Node Deployment

A single `vibesql-server` process can keep its data across restarts and crashes
without running a Raft cluster.

```toml
# /etc/vibesql/vibesql-server.toml
[server]
host = "0.0.0.0"
port = 5432
max_connections = 100
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "info"

[http]
enabled = true
host = "0.0.0.0"
port = 8080

[storage]
data_dir = "/var/lib/vibesql"
durability = "durable"
checkpoint_interval_secs = 60
```

```bash
vibesql-server                                  # reads /etc/vibesql/vibesql-server.toml
# or, without a config file:
VIBESQL_STORAGE_DATA_DIR=/var/lib/vibesql vibesql-server
```

Stop it with `SIGTERM` (or Ctrl-C). The server stops accepting connections and
gives in-flight HTTP requests up to 5 s. It then rolls back any transaction a
pgwire client still has open, writes a final checkpoint of every database, and
exits 0.

### Which databases are persisted

All of them. The HTTP `default` database and every name selected by a pgwire
client (the startup `database` parameter, which defaults to the user name) or by
the `X-Database-Name` header is file-backed. Each database `<name>` uses the same
on-disk layout as the `vibesql` CLI's `<data_dir>/<name>.vbsql`, so a stopped
server's database can be inspected with `vibesql /var/lib/vibesql/default.vbsql`:

```text
<data_dir>/<name>.lock          exclusive owner lock
<data_dir>/<name>.wal           write-ahead log
<data_dir>/<name>-checkpoints/  checkpoint archive (checkpoint_*.vchk)
```

Names must match `[a-z0-9_][a-z0-9_-]{0,62}` because they become file names.
Upper case is rejected because `App` and `app` would share files on a
case-insensitive filesystem. With `databases` set, only the listed names plus
`default` are served. A request for any other or invalid name is refused (HTTP
400, pgwire FATAL `3D000`). A database that fails to open is also refused (HTTP
503, pgwire FATAL `58030`). Neither case falls back to a volatile database.

### Guarantees

- **Recovery before service.** `default` and every allow-listed database are recovered (newest
  checkpoint plus WAL replay) before the listeners bind. Other names are recovered on first use,
  before the first request against them runs.
- **Acknowledged means logged.** A write (an autocommit statement, `COMMIT`, or the outermost
  `RELEASE`) is acknowledged only after a WAL barrier covering it succeeds. In `durable` mode the
  barrier is an fsync (`sync_data`). In `lazy` mode it is a write to the OS. If the barrier fails,
  the client gets an error (HTTP 500, SQLSTATE `58030`) rather than a success. The change was
  applied in memory, but whether it is durable is unknown.
- **Process crash (`kill -9`).** Every acknowledged write survives in both modes, including the WAL
  tail not yet checkpointed. This is tested by restarting the real binary after `SIGKILL`, with
  INSERT, UPDATE and DELETE effects checked through a table scan and an indexed lookup.
- **Power loss.** Only `durable` mode fsyncs each acknowledged write, and only as far as the device
  honors fsync. The tests kill the process. They do not simulate power loss, so treat power-loss
  safety as designed for but not tested.
- **Single owner.** Each database is locked with an OS advisory lock (`<name>.lock`). A second
  server, or a CLI session, on the same files fails instead of interleaving WAL writes. The kernel
  releases the lock when the process dies. Advisory locks are unreliable on NFS.

### Checkpoints and concurrency

Every statement applies its change and emits its WAL entries while it holds the
database's write lock, so WAL order matches apply order. A checkpoint takes the
same write lock for its whole duration, so no write can land between the
checkpoint's LSN and its snapshot. Checkpoints are deferred while an explicit
transaction is open, because the snapshot would capture uncommitted rows. A
checkpoint truncates the WAL only after the checkpoint file is durably written.
If a checkpoint fails, it is logged and the WAL is left intact. LSNs resume past
the recovered state on every start, so checkpoints never regress.

Write transactions follow the single-writer model described in
[Transactions and Concurrency](#transactions-and-concurrency-standalone): a
write transaction never shares its storage transaction with another session, so
its `ROLLBACK` (or a crash before its `COMMIT`) can never discard another
session's acknowledged write. Periodic checkpoints of a database are deferred
while a write transaction is open. Graceful shutdown rolls an open transaction
back (its changes were never committed, so never acknowledged) and then writes
the final checkpoint.

### Known limitations

- **One writer at a time per database.** See
  [Transactions and Concurrency](#transactions-and-concurrency-standalone).
- **Transaction control over HTTP.** `BEGIN`/`COMMIT`/`ROLLBACK`/`SAVEPOINT`/`RELEASE` are
  rejected over the stateless HTTP API (400): each request is its own autocommit statement. Use a
  pgwire connection for multi-statement transactions.
- **Visible before durable.** Another session can read a write after it is applied and before its
  barrier completes.
- **Recovery time and memory.** The whole database is held in memory. Recovery time grows with the
  WAL written since the last checkpoint.

## Transactions and Concurrency (Standalone)

Standalone databases (in-memory or durable) use **SQLite-style single-writer**
semantics (#6910). Transactions are per session; writes are serialized per
database. Replicated mode is different: transactions are buffered per session
and proposed through consensus at `COMMIT`.

- **One writer per database.** Every write first takes the database's writer lock. An autocommit
  write holds it for that statement. A write inside an explicit transaction takes it at the
  transaction's first write and holds it until `COMMIT` or `ROLLBACK`. A `ROLLBACK` therefore
  undoes only that session's changes, never another session's acknowledged writes.
- **`BEGIN` is deferred.** Plain `BEGIN` takes no lock, like SQLite's default `BEGIN DEFERRED`.
  Drivers that wrap every statement in `BEGIN … COMMIT` (psycopg, JDBC with autocommit off) would
  otherwise serialize all of their readers. `BEGIN IMMEDIATE` and `BEGIN EXCLUSIVE` are not
  supported yet. To hold the lock from the start, make the transaction's first statement a write.
- **Busy timeout.** A write that finds the lock held waits for it, first come first served, for up
  to `[server] busy_timeout_ms` (default `5000`; env `VIBESQL_SERVER_BUSY_TIMEOUT_MS`). A session
  can change its own timeout with `PRAGMA busy_timeout = <ms>`, and `PRAGMA busy_timeout` reports
  it. When the timeout expires, the write fails with SQLSTATE `55006` (`object_in_use`; HTTP 409
  Conflict) and nothing is applied. The client may retry. With a timeout of `0`, the write fails
  at once.
- **Idle-in-transaction timeout.** By default a connected client may hold the writer lock for as
  long as it likes. `[server] idle_in_transaction_timeout_ms` (default `0`, disabled; env
  `VIBESQL_SERVER_IDLE_IN_TRANSACTION_TIMEOUT_MS`) bounds that. It applies only to a standalone
  pgwire session that holds the writer lock in an open transaction, and measures the time the
  client sends nothing. Data from the client restarts the interval, after the server has processed
  any request in it; subscription notifications the server sends do not. On expiry the server rolls
  the transaction back, releases the lock, sends a `FATAL` error with SQLSTATE `25P03`
  (`idle_in_transaction_session_timeout`) and closes the connection. Idle connections outside a
  transaction, transactions that have not written, and the time spent processing a request
  (including sending its response) are not limited. This differs from the busy timeout: that bounds
  how long *another* writer waits before giving up, and never ends the lock holder's session. Set
  the busy timeout above the idle timeout if waiting writers should outlast an idle holder.
- **Read-then-write transactions.** A transaction that reads before its first write becomes the
  writer only if no other session wrote, or was writing, since that first read. Otherwise its
  first write fails at once with `55006`, without waiting. This is SQLite's `SQLITE_BUSY_SNAPSHOT`
  rule: the transaction's reads may be stale, so it must `ROLLBACK` and retry. As a result, two
  sessions doing read-then-write never deadlock and never lose an update. One of them commits, and
  the other gets `55006` and retries.
- **What readers see.** Reads never take the writer lock and are never blocked by an open write
  transaction. A read waits only while a single write statement is being applied, and never sees
  a half-applied statement. Default builds have no MVCC, so rows are changed in place. **A read
  from another session can therefore see the uncommitted changes of an open write transaction.**
  That is READ UNCOMMITTED for other sessions' reads and for read-only transactions. A
  transaction that writes cannot commit writes based on such a read, because the read-then-write
  rule fails it. A session always sees its own uncommitted changes.
- **A failed `COMMIT`.** In durable mode, a `COMMIT` whose WAL fsync fails has usually already
  committed: the changes are applied, visible, and cannot be rolled back. It fails with SQLSTATE
  `58030` and the message "COMMIT applied but durability could not be confirmed". The
  transaction has ended and the writer lock is released, so do not retry it blindly. Only if the
  storage layer refused the commit before applying it does the transaction stay open, with the
  lock held, so you can fix it or `ROLLBACK`.
- **Disconnects and HTTP.** A session that disconnects while it is the writer has its transaction
  rolled back before the lock is released. pgwire sockets use TCP keepalive (first probe after
  60 s idle), so a client whose host vanished is eventually detected and its transaction rolled
  back. HTTP requests are single autocommit statements and reject transaction control.
- **A rollback that fails.** If a transaction cannot be rolled back (the rollback is retried
  once), the writer lock is never released over it. Writes to that database are then disabled and
  fail with SQLSTATE `55000`, while reads still work. This is logged as an error. Restart the
  server to recover: crash recovery discards the unfinished transaction.

## Minimal Configuration

For development or testing, a minimal configuration:

```toml
[server]
host = "127.0.0.1"
port = 5432
max_connections = 10
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "debug"
```

## Production Configuration

Recommended settings for production deployments:

```toml
[server]
host = "0.0.0.0"
port = 5432
max_connections = 500
ssl_enabled = true
ssl_cert = "/etc/vibesql/server.crt"
ssl_key = "/etc/vibesql/server.key"

[auth]
method = "scram-sha-256"
password_file = "/etc/vibesql/passwords"

[logging]
level = "info"
file = "/var/log/vibesql/server.log"

[http]
enabled = true
host = "0.0.0.0"
port = 8080

[http.auth]
enabled = true
methods = ["jwt"]

[http.auth.jwt]
secret = "your-secret-key-here"
issuer = "vibesql"
audience = "vibesql-api"
expiration_secs = 3600

[subscriptions]
max_per_connection = 50
max_global = 5000
max_result_rows = 10000
rate_limit_per_second = 5
channel_buffer_size = 128
slow_consumer_threshold_percent = 70

[subscriptions.selective_updates]
enabled = true
min_changed_columns = 1
max_changed_columns_ratio = 0.5
```

## Related Documentation

- [HTTP API](http-api.md) - REST API and SSE endpoints
- [Wire Protocol](../crates/vibesql-server/PROTOCOL.md) - PostgreSQL protocol extensions
- [Observability Metrics](observability/metrics.md) - Prometheus metrics reference
