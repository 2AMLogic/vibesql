//! Real-process restart and crash tests for durable standalone mode (#6773).
//!
//! Each test launches the actual `vibesql-server` binary with a temporary
//! `[storage] data_dir` and ephemeral ports, writes through `POST /api/query`,
//! stops the process (SIGTERM or SIGKILL), restarts it on the same data
//! directory, and reads the rows back.
//!
//! Both listeners are configured with port 0, so the server itself picks the
//! ports, and the harness reads them back from that child's own log. Probing
//! for a free port up front would let another test or process take it before
//! the server binds (#6923).
#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use futures::future::join_all;
use serde_json::{json, Value};
use tempfile::TempDir;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// A test deployment: a config directory (the server's cwd) and a data dir.
struct Deployment {
    dir: TempDir,
    storage: String,
    replication: String,
    /// Extra `[server]` keys (e.g. `busy_timeout_ms = 300`).
    server_extra: String,
}

impl Deployment {
    fn new(storage_extra: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let data_dir = dir.path().join("data");
        let storage = format!("[storage]\ndata_dir = {:?}\n{storage_extra}\n", data_dir);
        Self { dir, storage, replication: String::new(), server_extra: String::new() }
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// Start the server and wait until `/health` answers.
    async fn start(&self) -> Server {
        let mut server = self.spawn();
        server.wait_ready().await;
        server
    }

    /// Spawn the server process without waiting for readiness.
    fn spawn(&self) -> Server {
        let config = format!(
            "[server]\nhost = \"127.0.0.1\"\nport = 0\nmax_connections = 50\n\
             ssl_enabled = false\n{}\n\n[auth]\nmethod = \"trust\"\n\n[logging]\nlevel = \"info\"\n\n\
             [http]\nenabled = true\nhost = \"127.0.0.1\"\nport = 0\n\n{}\n{}",
            self.server_extra, self.storage, self.replication
        );
        fs::write(self.dir.path().join("vibesql-server.toml"), config).unwrap();
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.path().join("server.log"))
            .unwrap();
        // The log is shared across restarts: this child's output starts here.
        let log_start = log.metadata().unwrap().len() as usize;
        let child = Command::new(env!("CARGO_BIN_EXE_vibesql-server"))
            .current_dir(self.dir.path())
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("spawn vibesql-server");
        Server {
            child: Some(child),
            pg_port: 0,
            http_port: 0,
            log_path: self.dir.path().join("server.log"),
            log_start,
        }
    }
}

struct Server {
    child: Option<Child>,
    /// Zero until `wait_ready` has read the child's bound ports.
    pg_port: u16,
    http_port: u16,
    log_path: PathBuf,
    /// Length of the log when this child was spawned.
    log_start: usize,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Server {
    fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("server already stopped")
    }

    /// The `(pgwire, http)` ports this child has reported binding, once it has
    /// reported both.
    fn bound_ports(&self) -> Option<(u16, u16)> {
        let log = fs::read(&self.log_path).ok()?;
        let log = String::from_utf8_lossy(log.get(self.log_start..)?);
        // Only complete lines, so a half-written port number is never read.
        let (complete, _) = log.rsplit_once('\n')?;
        let port_after = |prefix: &str| -> Option<u16> {
            let (_, rest) = complete.split_once(prefix)?;
            rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
        };
        Some((
            port_after("Server listening on 127.0.0.1:")?,
            port_after("HTTP REST API listening on http://127.0.0.1:")?,
        ))
    }

    /// Wait for the child to report its ports, then for `/health` to answer.
    async fn wait_ready(&mut self) {
        // A per-request timeout keeps a hung `/health` inside the deadline.
        let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(status) = self.child().try_wait().unwrap() {
                panic!("server exited during startup ({status}):\n{}", self.log());
            }
            if let Some((pg_port, http_port)) = self.bound_ports() {
                let url = format!("http://127.0.0.1:{http_port}/health");
                if let Ok(resp) = client.get(&url).send().await {
                    if resp.status().is_success() {
                        (self.pg_port, self.http_port) = (pg_port, http_port);
                        return;
                    }
                }
            }
            assert!(Instant::now() < deadline, "server not ready:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// `POST /api/query`; panics unless the response is a success.
    async fn query(&self, sql: &str) -> Value {
        let (status, body) = self.query_raw(sql, None).await;
        assert!(status.is_success(), "{sql} -> {status}: {body}\n{}", self.log());
        body
    }

    async fn query_raw(&self, sql: &str, database: Option<&str>) -> (reqwest::StatusCode, Value) {
        let mut request = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}/api/query", self.http_port))
            .header("content-type", "application/json")
            .body(json!({ "sql": sql }).to_string());
        if let Some(name) = database {
            request = request.header("X-Database-Name", name);
        }
        let resp = request.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn rows(&self, sql: &str) -> Vec<Value> {
        self.query(sql).await["rows"].as_array().cloned().unwrap_or_default()
    }

    /// SIGTERM and wait for a clean exit.
    fn stop_gracefully(mut self) -> String {
        let pid = self.child().id().to_string();
        assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
        let status = wait_with_timeout(self.child(), Duration::from_secs(30));
        let log = self.log();
        assert!(status.success(), "graceful stop failed ({status}):\n{log}");
        self.child = None;
        log
    }

    /// SIGKILL: no shutdown hook, no final checkpoint.
    fn crash(mut self) {
        let child = self.child();
        child.kill().unwrap();
        child.wait().unwrap();
        self.child = None;
    }
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("process did not exit within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn checkpoint_files(data_dir: &Path, name: &str) -> Vec<PathBuf> {
    fs::read_dir(data_dir.join(format!("{name}-checkpoints")))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "vchk"))
                .collect()
        })
        .unwrap_or_default()
}

fn latest_checkpoint_lsn(data_dir: &Path) -> u64 {
    vibesql_storage::wal::CheckpointWriter::new(data_dir.join("default-checkpoints"))
        .unwrap()
        .latest_checkpoint()
        .unwrap()
        .map(|info| info.lsn)
        .unwrap_or(0)
}

/// The workload every test writes: DDL, an index, INSERT, UPDATE, DELETE.
async fn write_workload(server: &Server) {
    server.query("CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, score INTEGER)").await;
    server.query("CREATE INDEX idx_users_email ON users (email)").await;
    server.query("INSERT INTO users VALUES (1, 'a@x.io', 10), (2, 'b@x.io', 20)").await;
    server.query("INSERT INTO users VALUES (3, 'c@x.io', 30)").await;
    server.query("UPDATE users SET score = 21, email = 'b2@x.io' WHERE id = 2").await;
    server.query("DELETE FROM users WHERE id = 1").await;
}

/// The exact state `write_workload` leaves, via a table scan and an
/// indexed lookup.
async fn assert_workload(server: &Server) {
    let rows = server.rows("SELECT id, email, score FROM users ORDER BY id").await;
    assert_eq!(rows, vec![json!([2, "b2@x.io", 21]), json!([3, "c@x.io", 30])], "{}", server.log());
    let by_index = server.rows("SELECT id FROM users WHERE email = 'b2@x.io'").await;
    assert_eq!(by_index, vec![json!([2])]);
    assert!(server.rows("SELECT id FROM users WHERE email = 'b@x.io'").await.is_empty());
    assert!(server.rows("SELECT id FROM users WHERE email = 'a@x.io'").await.is_empty());
}

/// Servers started (and restarted) concurrently each serve their own data on
/// both protocols: a harness that reached another child's listener would read
/// the wrong rows (#6923).
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_starts_use_their_own_endpoints() {
    let deployments: Vec<_> =
        (0..8).map(|_| Deployment::new("checkpoint_interval_secs = 0")).collect();

    let servers = join_all(deployments.iter().map(Deployment::start)).await;
    for (id, server) in servers.iter().enumerate() {
        server.query("CREATE TABLE who (id INTEGER PRIMARY KEY)").await;
        server.query(&format!("INSERT INTO who VALUES ({id})")).await;
    }
    for server in servers {
        server.crash();
    }

    let servers = join_all(deployments.iter().map(Deployment::start)).await;
    for (id, server) in servers.iter().enumerate() {
        assert_eq!(server.rows("SELECT id FROM who").await, vec![json!([id])]);
        let (client, _connection) = pg_connect(server).await;
        let messages = client.simple_query("SELECT id FROM who").await.unwrap();
        let ids: Vec<_> = messages
            .iter()
            .filter_map(|message| match message {
                tokio_postgres::SimpleQueryMessage::Row(row) => row.get(0),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec![id.to_string()], "{}", server.log());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_restart_preserves_rows() {
    let deployment = Deployment::new("checkpoint_interval_secs = 0");
    let server = deployment.start().await;
    write_workload(&server).await;
    let log = server.stop_gracefully();
    assert!(log.contains("final checkpoint written"), "{log}");
    assert!(!checkpoint_files(&deployment.data_dir(), "default").is_empty());

    let server = deployment.start().await;
    assert_workload(&server).await;
    // Still writable after a recovered restart.
    server.query("INSERT INTO users VALUES (4, 'd@x.io', 40)").await;
    assert_eq!(server.rows("SELECT COUNT(*) FROM users").await, vec![json!([3])]);
}

async fn kill9_before_any_checkpoint(durability: &str) {
    let deployment =
        Deployment::new(&format!("durability = \"{durability}\"\ncheckpoint_interval_secs = 0"));
    let server = deployment.start().await;
    write_workload(&server).await;
    server.crash();
    assert!(
        checkpoint_files(&deployment.data_dir(), "default").is_empty(),
        "no checkpoint may exist: the rows must come from the WAL tail alone"
    );

    let server = deployment.start().await;
    assert_workload(&server).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn kill9_recovers_acknowledged_writes_from_wal_durable() {
    kill9_before_any_checkpoint("durable").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn kill9_recovers_acknowledged_writes_from_wal_lazy() {
    kill9_before_any_checkpoint("lazy").await;
}

async fn wait_for_checkpoint_past(server: &Server, data_dir: &Path, lsn: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let latest = latest_checkpoint_lsn(data_dir);
        if latest > lsn {
            return latest;
        }
        assert!(Instant::now() < deadline, "no checkpoint past LSN {lsn}:\n{}", server.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Checkpoint → INSERT/UPDATE/DELETE → crash → recover; then checkpoint →
/// more writes → crash → recover again. LSNs must keep advancing across
/// restarts.
#[tokio::test(flavor = "multi_thread")]
async fn checkpoint_then_writes_then_crash() {
    let deployment = Deployment::new("checkpoint_interval_secs = 1");
    let data_dir = deployment.data_dir();

    let server = deployment.start().await;
    server.query("CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, score INTEGER)").await;
    server.query("CREATE INDEX idx_users_email ON users (email)").await;
    server.query("INSERT INTO users VALUES (1, 'a@x.io', 10), (2, 'b@x.io', 20)").await;
    server.query("INSERT INTO users VALUES (3, 'c@x.io', 30)").await;
    server.query("UPDATE users SET score = 21 WHERE id = 2").await;
    let first_lsn = wait_for_checkpoint_past(&server, &data_dir, 0).await;
    // Writes after the checkpoint live only in the WAL tail.
    server.query("INSERT INTO users VALUES (5, 'e@x.io', 50)").await;
    server.query("UPDATE users SET score = 31, email = 'c2@x.io' WHERE id = 3").await;
    server.query("DELETE FROM users WHERE id = 2").await;
    server.crash();

    let server = deployment.start().await;
    let expect =
        vec![json!([1, "a@x.io", 10]), json!([3, "c2@x.io", 31]), json!([5, "e@x.io", 50])];
    assert_eq!(server.rows("SELECT id, email, score FROM users ORDER BY id").await, expect);
    assert_eq!(server.rows("SELECT id FROM users WHERE email = 'c2@x.io'").await, vec![json!([3])]);
    assert!(server.rows("SELECT id FROM users WHERE email = 'c@x.io'").await.is_empty());

    // The recovered state is checkpointed again (replayed entries force it).
    let second_lsn = wait_for_checkpoint_past(&server, &data_dir, first_lsn).await;
    server.query("INSERT INTO users VALUES (6, 'f@x.io', 60)").await;
    server.crash();

    let server = deployment.start().await;
    assert_eq!(
        server.rows("SELECT id FROM users ORDER BY id").await,
        vec![json!([1]), json!([3]), json!([5]), json!([6])]
    );
    server.query("INSERT INTO users VALUES (7, 'g@x.io', 70)").await;
    let log = server.stop_gracefully();
    assert!(
        latest_checkpoint_lsn(&data_dir) > second_lsn,
        "checkpoint LSNs must keep advancing across restarts:\n{log}"
    );
}

/// Regression for #6905: the table has a deleted row (tombstone) when the
/// checkpoint is taken; post-checkpoint UPDATE/DELETE WAL entries must still
/// replay against the right rows after a crash (rowid-keyed replay, #6906).
#[tokio::test(flavor = "multi_thread")]
async fn checkpoint_after_delete_then_crash_replays_by_stale_row_id() {
    let deployment = Deployment::new("checkpoint_interval_secs = 1");
    let data_dir = deployment.data_dir();

    let server = deployment.start().await;
    write_workload(&server).await; // ends with a DELETE: a tombstone at checkpoint time
    wait_for_checkpoint_past(&server, &data_dir, 0).await;
    server.query("INSERT INTO users VALUES (5, 'e@x.io', 50)").await;
    server.query("UPDATE users SET score = 31 WHERE id = 3").await;
    server.query("DELETE FROM users WHERE id = 2").await;
    server.crash();

    let server = deployment.start().await;
    assert_eq!(
        server.rows("SELECT id, email, score FROM users ORDER BY id").await,
        vec![json!([3, "c@x.io", 31]), json!([5, "e@x.io", 50])]
    );
}

/// Writes over the PostgreSQL wire protocol, from several concurrent
/// connections, are acknowledged only once durable: they survive `kill -9`.
/// An invalid database name is refused at startup with FATAL 3D000.
#[tokio::test(flavor = "multi_thread")]
async fn pgwire_writes_survive_kill9() {
    let deployment = Deployment::new("checkpoint_interval_secs = 0");
    let server = deployment.start().await;
    server.query("CREATE TABLE events (id INTEGER PRIMARY KEY, conn INTEGER)").await;

    let connect =
        |dbname: &str| format!("host=127.0.0.1 port={} user=app dbname={dbname}", server.pg_port);
    let mut tasks = Vec::new();
    for conn in 0..4i64 {
        let (client, connection) =
            tokio_postgres::connect(&connect("default"), tokio_postgres::NoTls).await.unwrap();
        tokio::spawn(connection);
        tasks.push(tokio::spawn(async move {
            for i in 0..10i64 {
                let id = conn * 100 + i;
                client
                    .simple_query(&format!("INSERT INTO events VALUES ({id}, {conn})"))
                    .await
                    .unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }

    let err = tokio_postgres::connect(&connect("Bad.Name"), tokio_postgres::NoTls)
        .await
        .err()
        .expect("an invalid database name must be refused");
    assert_eq!(err.code().map(|c| c.code()), Some("3D000"), "{err}");

    server.crash();
    let server = deployment.start().await;
    assert_eq!(server.rows("SELECT COUNT(*) FROM events").await, vec![json!([40])]);
}

async fn pg_connect(server: &Server) -> (tokio_postgres::Client, tokio::task::JoinHandle<()>) {
    let (client, connection) = tokio_postgres::connect(
        &format!("host=127.0.0.1 port={} user=app dbname=default", server.pg_port),
        tokio_postgres::NoTls,
    )
    .await
    .unwrap();
    let task = tokio::spawn(async move {
        let _ = connection.await;
    });
    (client, task)
}

/// Regression for the #6773 review's `review_orphaned_begin_then_graceful_restart`:
/// a `BEGIN` over stateless HTTP used to leave the database's transaction open
/// forever, so every later acknowledged write was discarded on restart
/// (COUNT 3 before SIGTERM, 1 after). Transaction control over HTTP is now
/// refused with 400 and nothing is left open.
#[tokio::test(flavor = "multi_thread")]
async fn review_orphaned_begin_then_graceful_restart() {
    let deployment = Deployment::new("checkpoint_interval_secs = 0");
    let server = deployment.start().await;
    server.query("CREATE TABLE t (id INTEGER PRIMARY KEY)").await;
    server.query("INSERT INTO t VALUES (1)").await;
    for sql in ["BEGIN", "SAVEPOINT s"] {
        let (status, body) = server.query_raw(sql, None).await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{sql}: {body}");
    }
    server.query("INSERT INTO t VALUES (2)").await;
    server.query("INSERT INTO t VALUES (3)").await;
    assert_eq!(server.rows("SELECT COUNT(*) FROM t").await, vec![json!([3])]);
    let log = server.stop_gracefully();
    assert!(log.contains("final checkpoint written"), "{log}");
    assert!(!log.contains("still open at shutdown"), "{log}");

    let server = deployment.start().await;
    assert_eq!(server.rows("SELECT COUNT(*) FROM t").await, vec![json!([3])]);
}

/// True once the default database's WAL holds a `TxnBegin` entry.
fn wal_has_txn_begin(data_dir: &Path) -> bool {
    use vibesql_storage::wal::{ReadResult, WalOp, WalReader};

    let Ok(file) = fs::File::open(data_dir.join("default.wal")) else { return false };
    let Ok(mut reader) = WalReader::open(std::io::BufReader::new(file)) else { return false };
    while let Ok(ReadResult::Entry(entry)) = reader.read_entry() {
        if matches!(entry.op, WalOp::TxnBegin { .. }) {
            return true;
        }
    }
    false
}

/// Regression for #6921 (the reviewer's scenario): `kill -9` inside a pgwire
/// transaction leaves a dangling `TxnBegin` in the WAL. After a restart an
/// HTTP autocommit INSERT is acknowledged (fsynced), then the server is
/// killed again. Recovery used to attribute that INSERT to the dead
/// transaction and discard it, leaving only `[1]`.
#[tokio::test(flavor = "multi_thread")]
async fn kill9_inside_transaction_then_acknowledged_write_then_kill9() {
    let deployment = Deployment::new("checkpoint_interval_secs = 0");
    let data_dir = deployment.data_dir();
    let server = deployment.start().await;
    server.query("CREATE TABLE t (id INTEGER PRIMARY KEY)").await;
    server.query("INSERT INTO t VALUES (1)").await;

    let (client, _connection) = pg_connect(&server).await;
    client.simple_query("BEGIN").await.unwrap();
    client.simple_query("INSERT INTO t VALUES (100)").await.unwrap();
    // The WAL writer flushes on a short timer: wait until the open
    // transaction's `TxnBegin` is in the file before killing.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !wal_has_txn_begin(&data_dir) {
        assert!(Instant::now() < deadline, "TxnBegin never reached the WAL:\n{}", server.log());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.crash();
    drop(client);

    let server = deployment.start().await;
    assert_eq!(server.rows("SELECT id FROM t ORDER BY id").await, vec![json!([1])]);
    server.query("INSERT INTO t VALUES (2)").await;
    server.crash();
    assert!(
        checkpoint_files(&data_dir, "default").is_empty(),
        "no checkpoint may exist: row 2 must come from the WAL tail alone"
    );

    let server = deployment.start().await;
    assert_eq!(
        server.rows("SELECT id FROM t ORDER BY id").await,
        vec![json!([1]), json!([2])],
        "the acknowledged write of 2 was lost:\n{}",
        server.log()
    );
}

/// A pgwire client that disconnects abnormally (no Terminate) in the middle of
/// a transaction: its transaction is rolled back when the connection ends,
/// and an autocommit write that queued behind it is applied outside it and
/// survives the restart.
#[tokio::test(flavor = "multi_thread")]
async fn pgwire_disconnect_mid_transaction_rolls_back() {
    let deployment = Deployment::new("checkpoint_interval_secs = 0");
    let server = deployment.start().await;
    server.query("CREATE TABLE t (id INTEGER PRIMARY KEY)").await;
    server.query("INSERT INTO t VALUES (1)").await;

    let (client, connection) = pg_connect(&server).await;
    client.simple_query("BEGIN").await.unwrap();
    client.simple_query("INSERT INTO t VALUES (99)").await.unwrap();

    // An autocommit write from another client queues behind the transaction.
    let port = server.http_port;
    let queued = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/api/query"))
            .header("content-type", "application/json")
            .body(json!({ "sql": "INSERT INTO t VALUES (2)" }).to_string())
            .send()
            .await
            .unwrap()
            .status()
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!queued.is_finished(), "the write must wait, not join the open transaction");

    // Abnormal disconnect: drop the socket without a Terminate message.
    connection.abort();
    drop(client);
    let status = tokio::time::timeout(Duration::from_secs(4), queued).await.unwrap().unwrap();
    assert!(status.is_success(), "{status}");
    assert_eq!(server.rows("SELECT id FROM t ORDER BY id").await, vec![json!([1]), json!([2])]);

    let log = server.stop_gracefully();
    assert!(log.contains("rolled back a transaction abandoned by a closed session"), "{log}");
    let server = deployment.start().await;
    assert_eq!(server.rows("SELECT id FROM t ORDER BY id").await, vec![json!([1]), json!([2])]);
}

/// An autocommit write blocked by another session's write transaction for
/// longer than the busy timeout (`[server] busy_timeout_ms`) is refused (409,
/// SQLSTATE 55006) — never acknowledged inside the other transaction. A plain
/// `BEGIN` (DEFERRED) takes no lock, so it blocks nobody until it writes.
#[tokio::test(flavor = "multi_thread")]
async fn autocommit_write_refused_while_foreign_transaction_open() {
    let mut deployment = Deployment::new("checkpoint_interval_secs = 0");
    deployment.server_extra = "busy_timeout_ms = 300".to_string();
    let server = deployment.start().await;
    server.query("CREATE TABLE t (id INTEGER PRIMARY KEY)").await;

    let (client, _connection) = pg_connect(&server).await;
    client.simple_query("BEGIN").await.unwrap();
    server.query("INSERT INTO t VALUES (1)").await; // BEGIN alone holds no lock
    client.simple_query("INSERT INTO t VALUES (99)").await.unwrap();
    let started = Instant::now();
    let (status, body) = server.query_raw("INSERT INTO t VALUES (2)", None).await;
    assert_eq!(status, reqwest::StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], json!("55006"), "{body}");
    assert!(started.elapsed() >= Duration::from_millis(300), "waits out the busy timeout");
    client.simple_query("ROLLBACK").await.unwrap();
    assert_eq!(server.rows("SELECT id FROM t").await, vec![json!([1])]);
}

/// #6910 in durable mode: A `BEGIN` + write; B's autocommit write (pgwire)
/// waits for A's writer lock. After A commits, B's write is acknowledged;
/// after a second A transaction rolls back, a later B write is still
/// acknowledged and A's rolled-back row is gone. A `kill -9` then keeps every
/// acknowledged write — A's committed row and both of B's.
#[tokio::test(flavor = "multi_thread")]
async fn single_writer_crash_keeps_committed_and_acknowledged_writes() {
    let deployment = Deployment::new("checkpoint_interval_secs = 0");
    let server = deployment.start().await;
    server.query("CREATE TABLE t (id INTEGER PRIMARY KEY)").await;
    let (a, _a_conn) = pg_connect(&server).await;
    let (b, _b_conn) = pg_connect(&server).await;
    let b = std::sync::Arc::new(b);

    for (a_row, b_row, end) in [(1, 2, "COMMIT"), (99, 3, "ROLLBACK")] {
        a.simple_query("BEGIN").await.unwrap();
        a.simple_query(&format!("INSERT INTO t VALUES ({a_row})")).await.unwrap();
        let b_write = {
            let b = std::sync::Arc::clone(&b);
            tokio::spawn(async move {
                b.simple_query(&format!("INSERT INTO t VALUES ({b_row})")).await.map(|_| ())
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!b_write.is_finished(), "B must wait for A's writer lock");
        a.simple_query(end).await.unwrap();
        tokio::time::timeout(Duration::from_secs(4), b_write).await.unwrap().unwrap().unwrap();
    }
    assert_eq!(
        server.rows("SELECT id FROM t ORDER BY id").await,
        vec![json!([1]), json!([2]), json!([3])]
    );

    server.crash();
    let server = deployment.start().await;
    assert_eq!(
        server.rows("SELECT id FROM t ORDER BY id").await,
        vec![json!([1]), json!([2]), json!([3])]
    );
}

/// SIGTERM while a pgwire transaction is open: the uncommitted changes are
/// rolled back, the committed state is checkpointed, the log says so, and
/// every acknowledged write survives.
#[tokio::test(flavor = "multi_thread")]
async fn graceful_shutdown_with_open_transaction() {
    let deployment = Deployment::new("checkpoint_interval_secs = 0");
    let server = deployment.start().await;
    server.query("CREATE TABLE t (id INTEGER PRIMARY KEY)").await;
    server.query("INSERT INTO t VALUES (1)").await;
    let (client, _connection) = pg_connect(&server).await;
    client.simple_query("BEGIN").await.unwrap();
    client.simple_query("INSERT INTO t VALUES (99)").await.unwrap();

    let log = server.stop_gracefully();
    assert!(log.contains("still open at shutdown: rolling back"), "{log}");
    assert!(log.contains("final checkpoint written"), "{log}");
    assert!(!log.contains("no changes since the last checkpoint"), "{log}");
    drop(client);

    let server = deployment.start().await;
    assert_eq!(server.rows("SELECT id FROM t").await, vec![json!([1])]);
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_storage_and_replication_are_rejected_together() {
    let mut deployment = Deployment::new("");
    deployment.replication = "[replication]\nenabled = true\nnode_id = 1\n".to_string();
    let mut server = deployment.spawn();
    let status = wait_with_timeout(server.child(), Duration::from_secs(30));
    server.child = None;
    assert!(!status.success());
    assert!(server.log().contains("mutually exclusive"), "{}", server.log());
}

#[tokio::test(flavor = "multi_thread")]
async fn second_server_on_same_data_dir_fails() {
    let deployment = Deployment::new("");
    let first = deployment.start().await;
    first.query("CREATE TABLE t (id INTEGER)").await;

    let second = Deployment {
        dir: TempDir::new().unwrap(),
        storage: deployment.storage.clone(),
        replication: String::new(),
        server_extra: String::new(),
    };
    let mut second = second.spawn();
    let status = wait_with_timeout(second.child(), Duration::from_secs(30));
    second.child = None;
    assert!(!status.success());
    assert!(second.log().contains("locked by another process"), "{}", second.log());

    // The first server is unaffected.
    first.query("INSERT INTO t VALUES (1)").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn database_names_are_policed_and_persisted() {
    let deployment = Deployment::new("databases = [\"app\"]");
    let server = deployment.start().await;

    // An allow-listed database is durable and independent of `default`.
    let (status, body) = server.query_raw("CREATE TABLE a (id INTEGER)", Some("app")).await;
    assert!(status.is_success(), "{body}");
    let (status, _) = server.query_raw("INSERT INTO a VALUES (7)", Some("app")).await;
    assert!(status.is_success());

    // Unknown and invalid names are refused — never a volatile database.
    let (status, body) = server.query_raw("SELECT 1", Some("other")).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
    let (status, _) = server.query_raw("SELECT 1", Some("../etc")).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert!(!deployment.data_dir().join("other.wal").exists());

    server.crash();
    let server = deployment.start().await;
    let (status, body) = server.query_raw("SELECT id FROM a", Some("app")).await;
    assert!(status.is_success(), "{body}");
    assert_eq!(body["rows"], json!([[7]]));
}

#[tokio::test(flavor = "multi_thread")]
async fn unwritable_data_dir_fails_startup() {
    use std::os::unix::fs::PermissionsExt;
    let deployment = Deployment::new("");
    let data_dir = deployment.data_dir();
    fs::create_dir_all(&data_dir).unwrap();
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(data_dir.join("probe"), b"").is_ok() {
        eprintln!("skipping: running as root");
        return;
    }
    let mut server = deployment.spawn();
    let status = wait_with_timeout(server.child(), Duration::from_secs(30));
    server.child = None;
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!status.success());
    assert!(server.log().contains("not writable"), "{}", server.log());
}
