//! Multi-session single-writer semantics over the PostgreSQL wire protocol
//! (#6910): per-session transactions, one writer per database, busy timeout,
//! the read-then-write upgrade rule, and what readers see.

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::{start_test_server_with_config, test_config, TestServer};
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

async fn server(busy_timeout_ms: u64) -> TestServer {
    let mut config = test_config();
    config.server.busy_timeout_ms = busy_timeout_ms;
    start_test_server_with_config(config).await
}

async fn connect(server: &TestServer) -> Client {
    let (client, connection) = tokio_postgres::connect(
        &format!("host=127.0.0.1 port={} user=test dbname=test", server.addr().port()),
        NoTls,
    )
    .await
    .expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// First-column values of a query, as text.
async fn column(client: &Client, sql: &str) -> Vec<String> {
    client
        .simple_query(sql)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| match m {
            SimpleQueryMessage::Row(row) => row.get(0).map(str::to_string),
            _ => None,
        })
        .collect()
}

fn sqlstate(err: &tokio_postgres::Error) -> Option<&str> {
    err.as_db_error().map(|e| e.code().code())
}

/// A `BEGIN` + write; B's autocommit write waits for A's writer lock and
/// succeeds once A commits.
#[tokio::test(flavor = "multi_thread")]
async fn autocommit_write_waits_for_open_write_transaction_then_succeeds() {
    let server = server(5_000).await;
    let a = connect(&server).await;
    let b = Arc::new(connect(&server).await);
    a.simple_query("CREATE TABLE t (id INT)").await.unwrap();

    a.simple_query("BEGIN").await.unwrap();
    a.simple_query("INSERT INTO t VALUES (1)").await.unwrap();
    let b_write = {
        let b = Arc::clone(&b);
        tokio::spawn(async move { b.simple_query("INSERT INTO t VALUES (2)").await.map(|_| ()) })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!b_write.is_finished(), "B's write must wait for A's transaction");
    a.simple_query("COMMIT").await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), b_write).await.unwrap().unwrap().unwrap();
    assert_eq!(column(&a, "SELECT id FROM t ORDER BY id").await, ["1", "2"]);
}

/// The point of #6910: A's ROLLBACK undoes only A's changes. B's
/// acknowledged autocommit writes — one made before A's transaction, one
/// that waited for it — survive.
#[tokio::test(flavor = "multi_thread")]
async fn rollback_does_not_touch_other_sessions_committed_rows() {
    let server = server(5_000).await;
    let a = connect(&server).await;
    let b = Arc::new(connect(&server).await);
    a.simple_query("CREATE TABLE t (id INT)").await.unwrap();
    b.simple_query("INSERT INTO t VALUES (1)").await.unwrap();

    a.simple_query("BEGIN").await.unwrap();
    a.simple_query("DELETE FROM t").await.unwrap();
    a.simple_query("INSERT INTO t VALUES (99)").await.unwrap();
    let b_write = {
        let b = Arc::clone(&b);
        tokio::spawn(async move { b.simple_query("INSERT INTO t VALUES (2)").await.map(|_| ()) })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!b_write.is_finished(), "B's write must not join A's transaction");
    a.simple_query("ROLLBACK").await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), b_write).await.unwrap().unwrap().unwrap();
    assert_eq!(column(&b, "SELECT id FROM t ORDER BY id").await, ["1", "2"]);
}

/// Busy timeout expiry: B's write fails with SQLSTATE 55006 after the
/// configured timeout, nothing of it is applied, and B's own transaction
/// stays usable. `PRAGMA busy_timeout = 0` fails at once.
#[tokio::test(flavor = "multi_thread")]
async fn busy_timeout_expiry_returns_55006() {
    let server = server(250).await;
    let a = connect(&server).await;
    let b = connect(&server).await;
    a.simple_query("CREATE TABLE t (id INT)").await.unwrap();
    a.simple_query("BEGIN").await.unwrap();
    a.simple_query("INSERT INTO t VALUES (1)").await.unwrap();

    let started = Instant::now();
    let err = b.simple_query("INSERT INTO t VALUES (2)").await.unwrap_err();
    assert_eq!(sqlstate(&err), Some("55006"), "{err:?}");
    assert!(started.elapsed() >= Duration::from_millis(250), "must wait out the busy timeout");
    assert!(err.as_db_error().unwrap().message().contains("busy timeout"), "{err:?}");

    b.simple_query("PRAGMA busy_timeout = 0").await.unwrap();
    let started = Instant::now();
    let err = b.simple_query("UPDATE t SET id = 3").await.unwrap_err();
    assert_eq!(sqlstate(&err), Some("55006"), "{err:?}");
    assert!(started.elapsed() < Duration::from_millis(200));

    a.simple_query("COMMIT").await.unwrap();
    b.simple_query("INSERT INTO t VALUES (2)").await.unwrap();
    assert_eq!(column(&a, "SELECT id FROM t ORDER BY id").await, ["1", "2"]);
}

/// Two sessions both read, then both write, inside deferred transactions.
/// No deadlock: the second upgrade is refused at once with 55006 (SQLite's
/// SQLITE_BUSY_SNAPSHOT rule), the first commits, and the loser's retry
/// after ROLLBACK succeeds — no lost update.
#[tokio::test(flavor = "multi_thread")]
async fn read_then_write_in_two_sessions_does_not_deadlock() {
    let server = server(5_000).await;
    let a = connect(&server).await;
    let b = connect(&server).await;
    a.simple_query("CREATE TABLE counter (n INT)").await.unwrap();
    a.simple_query("INSERT INTO counter VALUES (0)").await.unwrap();

    let run = async {
        a.simple_query("BEGIN").await.unwrap();
        b.simple_query("BEGIN").await.unwrap();
        assert_eq!(column(&a, "SELECT n FROM counter").await, ["0"]);
        assert_eq!(column(&b, "SELECT n FROM counter").await, ["0"]);
        a.simple_query("UPDATE counter SET n = n + 1").await.unwrap();
        let err = b.simple_query("UPDATE counter SET n = n + 1").await.unwrap_err();
        assert_eq!(sqlstate(&err), Some("55006"), "{err:?}");
        a.simple_query("COMMIT").await.unwrap();
        b.simple_query("ROLLBACK").await.unwrap();

        // Retry: reads the committed value, upgrades, commits.
        b.simple_query("BEGIN").await.unwrap();
        assert_eq!(column(&b, "SELECT n FROM counter").await, ["1"]);
        b.simple_query("UPDATE counter SET n = n + 1").await.unwrap();
        b.simple_query("COMMIT").await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(3), run).await.expect("no deadlock");
    assert_eq!(column(&a, "SELECT n FROM counter").await, ["2"]);
}

/// Reads are not blocked by an open write transaction. Documented isolation
/// gap (no MVCC in default builds): rows are mutated in place, so another
/// session's read sees the writer's uncommitted row (READ UNCOMMITTED for
/// other sessions), and stops seeing it after the ROLLBACK.
#[tokio::test(flavor = "multi_thread")]
async fn readers_are_not_blocked_and_see_uncommitted_rows() {
    let server = server(5_000).await;
    let a = connect(&server).await;
    let b = connect(&server).await;
    a.simple_query("CREATE TABLE t (id INT)").await.unwrap();
    a.simple_query("INSERT INTO t VALUES (1)").await.unwrap();
    a.simple_query("BEGIN").await.unwrap();
    a.simple_query("INSERT INTO t VALUES (2)").await.unwrap();

    let read =
        tokio::time::timeout(Duration::from_secs(1), column(&b, "SELECT id FROM t ORDER BY id"))
            .await
            .expect("a read must not wait for the writer's transaction");
    assert_eq!(read, ["1", "2"], "READ UNCOMMITTED: the in-flight row is visible");
    // A read-only transaction is not blocked either.
    b.simple_query("BEGIN").await.unwrap();
    assert_eq!(column(&b, "SELECT COUNT(*) FROM t").await, ["2"]);
    b.simple_query("COMMIT").await.unwrap();

    a.simple_query("ROLLBACK").await.unwrap();
    assert_eq!(column(&b, "SELECT id FROM t").await, ["1"]);
}

/// A connection that disconnects while it holds the writer lock has its
/// transaction rolled back and the lock released; a waiting writer proceeds.
#[tokio::test(flavor = "multi_thread")]
async fn disconnect_releases_writer_lock() {
    let server = server(5_000).await;
    let b = Arc::new(connect(&server).await);
    b.simple_query("CREATE TABLE t (id INT)").await.unwrap();
    {
        let a = connect(&server).await;
        a.simple_query("BEGIN").await.unwrap();
        a.simple_query("INSERT INTO t VALUES (99)").await.unwrap();
        let b_write = {
            let b = Arc::clone(&b);
            tokio::spawn(
                async move { b.simple_query("INSERT INTO t VALUES (1)").await.map(|_| ()) },
            )
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!b_write.is_finished());
        drop(a);
        tokio::time::timeout(Duration::from_secs(4), b_write).await.unwrap().unwrap().unwrap();
    }
    assert_eq!(column(&b, "SELECT id FROM t").await, ["1"]);
}

async fn idle_timeout_server(idle_ms: u64) -> TestServer {
    let mut config = test_config();
    config.server.busy_timeout_ms = 5_000;
    config.server.idle_in_transaction_timeout_ms = idle_ms;
    start_test_server_with_config(config).await
}

/// Like [`connect`], but also returns the connection task, which resolves
/// with the error when the server ends the session on its own (#6920).
async fn connect_watched(
    server: &TestServer,
) -> (Client, tokio::task::JoinHandle<Result<(), tokio_postgres::Error>>) {
    let (client, connection) = tokio_postgres::connect(
        &format!("host=127.0.0.1 port={} user=test dbname=test", server.addr().port()),
        NoTls,
    )
    .await
    .expect("connect");
    (client, tokio::spawn(connection))
}

/// #6920: a connected client that sits idle while holding the writer lock is
/// rolled back and disconnected, and a waiting writer proceeds. Sessions
/// outside a write transaction stay connected however long they idle.
#[tokio::test(flavor = "multi_thread")]
async fn idle_in_transaction_timeout_rolls_back_and_frees_the_writer() {
    let server = idle_timeout_server(500).await;
    let b = connect(&server).await;
    b.simple_query("CREATE TABLE t (id INT)").await.unwrap();
    b.simple_query("INSERT INTO t VALUES (1)").await.unwrap();

    // Controls: an idle session outside a transaction, and an idle
    // transaction that never took the writer lock.
    let idle = connect(&server).await;
    let reader = connect(&server).await;
    reader.simple_query("BEGIN").await.unwrap();
    reader.simple_query("SELECT id FROM t").await.unwrap();

    let (a, a_connection) = connect_watched(&server).await;
    a.simple_query("BEGIN").await.unwrap();
    a.simple_query("INSERT INTO t VALUES (99)").await.unwrap();

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(4), b.simple_query("INSERT INTO t VALUES (2)"))
        .await
        .expect("the idle holder must be timed out before B's busy timeout")
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300), "B must have waited for A");

    let err = tokio::time::timeout(Duration::from_secs(3), a_connection)
        .await
        .expect("the server must close A's connection")
        .unwrap()
        .expect_err("A must receive the timeout error");
    assert_eq!(sqlstate(&err), Some("25P03"), "{err:?}");
    let message = err.as_db_error().unwrap().message();
    assert!(message.contains("idle-in-transaction timeout"), "{message}");
    assert!(message.contains("rolled back"), "{message}");
    assert!(a.is_closed());

    assert_eq!(column(&b, "SELECT id FROM t ORDER BY id").await, ["1", "2"]);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(column(&idle, "SELECT COUNT(*) FROM t").await, ["2"]);
    assert_eq!(column(&reader, "SELECT COUNT(*) FROM t").await, ["2"]);
    reader.simple_query("COMMIT").await.unwrap();
}

/// The extended-query Sync response must leave the stream ready for the idle error.
#[tokio::test(flavor = "multi_thread")]
async fn idle_in_transaction_timeout_after_prepared_insert() {
    let server = idle_timeout_server(500).await;
    let observer = connect(&server).await;
    observer.simple_query("CREATE TABLE t (id INT)").await.unwrap();

    let (client, connection) = connect_watched(&server).await;
    client.simple_query("BEGIN").await.unwrap();
    let insert = client.prepare("INSERT INTO t VALUES (99)").await.unwrap();
    client.execute(&insert, &[]).await.unwrap();

    let err = tokio::time::timeout(Duration::from_secs(3), connection)
        .await
        .expect("the server must close the idle connection")
        .unwrap()
        .expect_err("the client must receive the timeout error");
    assert_eq!(sqlstate(&err), Some("25P03"), "{err:?}");
    assert_eq!(err.as_db_error().unwrap().severity(), "FATAL");
    assert!(client.is_closed());
    assert_eq!(column(&observer, "SELECT COUNT(*) FROM t").await, ["0"]);
}

/// #6920: each request restarts the idle interval, so a transaction that
/// stays busy outlives the timeout.
#[tokio::test(flavor = "multi_thread")]
async fn idle_in_transaction_timeout_restarts_on_client_activity() {
    let server = idle_timeout_server(1_000).await;
    let a = connect(&server).await;
    a.simple_query("CREATE TABLE t (id INT)").await.unwrap();
    a.simple_query("BEGIN").await.unwrap();
    a.simple_query("INSERT INTO t VALUES (1)").await.unwrap();
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(1_800) {
        tokio::time::sleep(Duration::from_millis(200)).await;
        a.simple_query("SELECT id FROM t").await.unwrap();
    }
    a.simple_query("COMMIT").await.unwrap();
    assert_eq!(column(&a, "SELECT id FROM t").await, ["1"]);
}

/// #6920: notifications about other connections' mutations (here on another
/// database, so they flow while A holds its writer lock) do not extend the
/// idle interval.
#[tokio::test(flavor = "multi_thread")]
async fn idle_in_transaction_timeout_is_not_extended_by_broadcasts() {
    let server = idle_timeout_server(500).await;
    let (other, other_connection) = tokio_postgres::connect(
        &format!("host=127.0.0.1 port={} user=test dbname=other", server.addr().port()),
        NoTls,
    )
    .await
    .expect("connect");
    tokio::spawn(other_connection);
    other.simple_query("CREATE TABLE noise (id INT)").await.unwrap();

    let (a, a_connection) = connect_watched(&server).await;
    a.simple_query("CREATE TABLE t (id INT)").await.unwrap();
    a.simple_query("BEGIN").await.unwrap();
    a.simple_query("INSERT INTO t VALUES (1)").await.unwrap();

    let noise = tokio::spawn(async move {
        loop {
            other.simple_query("INSERT INTO noise VALUES (1)").await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let err = tokio::time::timeout(Duration::from_secs(4), a_connection)
        .await
        .expect("broadcasts must not keep A alive")
        .unwrap()
        .expect_err("A must receive the timeout error");
    assert_eq!(sqlstate(&err), Some("25P03"), "{err:?}");
    assert!(!noise.is_finished(), "broadcasts were flowing throughout");
    noise.abort();
}
