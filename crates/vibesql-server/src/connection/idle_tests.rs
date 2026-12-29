//! Exercise the query loop with a real subscription frame larger than either TCP buffer.

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket},
    time::{sleep, timeout},
};

use super::*;
use crate::{protocol::SubscriptionUpdateType, session::ExecutionResult};

const IDLE: Duration = Duration::from_secs(1);
const PAYLOAD_LEN: usize = 256 * 1024;

async fn subscribed_writer() -> (TcpStream, Session, tokio::task::JoinHandle<Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(16 * 1024).unwrap();
    let mut client = socket.connect(listener.local_addr().unwrap()).await.unwrap();
    let (stream, addr) = listener.accept().await.unwrap();
    socket2::SockRef::from(&stream).set_send_buffer_size(16 * 1024).unwrap();

    let mut config = Config::default();
    config.server.idle_in_transaction_timeout_ms = IDLE.as_millis() as u64;
    let observability = ObservabilityProvider::init(&config.observability).unwrap();
    let (broadcast, _) = broadcast::channel(4);
    let mut handler = ConnectionHandler::new(
        stream,
        addr,
        Arc::new(config),
        Arc::new(observability),
        None,
        Arc::new(AtomicUsize::new(1)),
        DatabaseRegistry::new(),
        Arc::new(SubscriptionManager::new()),
        broadcast.clone(),
    );
    let mut holder = Session::new_standalone("test".into(), "holder".into());
    let observer = Session::new("test".into(), "observer".into(), holder.shared_database().clone());
    holder.execute("CREATE TABLE t (payload TEXT)").await.unwrap();
    holder.execute("BEGIN").await.unwrap();
    holder.execute(&format!("INSERT INTO t VALUES ('{}')", "x".repeat(PAYLOAD_LEN))).await.unwrap();
    handler.session = Some(holder);

    // A subscription with no previous result sends one full frame on refresh.
    let tables = HashSet::from(["t".to_owned()]);
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    handler
        .subscription_manager
        .subscribe_for_connection(
            "SELECT payload FROM t".into(),
            tx,
            handler.connection_id.clone(),
            [1; 16],
            tables.clone(),
            None,
        )
        .unwrap();
    broadcast.send(TableMutationNotification { affected_tables: tables }).unwrap();
    let server = tokio::spawn(async move { handler.process_queries().await });
    assert_eq!(client.read_u8().await.unwrap(), 0xF2);
    (client, observer, server)
}

#[tokio::test]
async fn commit_during_subscription_write() {
    timeout(Duration::from_secs(10), async {
        let (mut client, mut observer, server) = subscribed_writer().await;
        let frame_len = client.read_u32().await.unwrap() as usize;
        sleep(IDLE / 2).await;
        client.write_all(b"Q\x00\x00\x00\x0bCOMMIT\x00").await.unwrap();

        // The original deadline passes while the frame is still in flight.
        sleep(IDLE * 3 / 4).await;
        let mut payload = vec![0; frame_len - 4];
        client.read_exact(&mut payload).await.unwrap();
        let mut expected = BytesMut::new();
        BackendMessage::SubscriptionData {
            subscription_id: [1; 16],
            update_type: SubscriptionUpdateType::Full,
            rows: vec![vec![Some(vec![b'x'; PAYLOAD_LEN])]],
        }
        .encode(&mut expected);
        assert_eq!(payload.as_slice(), &expected[5..]);
        let mut response = [0; 18];
        client.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"C\x00\x00\x00\x0bCOMMIT\x00Z\x00\x00\x00\x05I");
        client.shutdown().await.unwrap();
        server.await.unwrap().unwrap();

        let ExecutionResult::Select { rows, .. } =
            observer.execute("SELECT COUNT(*) FROM t").await.unwrap()
        else {
            panic!("expected a row count")
        };
        assert_eq!(rows[0].values[0].to_string(), "1");
    })
    .await
    .expect("both the notification and COMMIT must finish");
}

#[tokio::test]
async fn idle_during_subscription_write_releases_writer() {
    timeout(Duration::from_secs(4), async {
        let (unread_client, mut observer, server) = subscribed_writer().await;
        observer.execute("INSERT INTO t VALUES ('next')").await.unwrap();
        let ExecutionResult::Select { rows, .. } =
            observer.execute("SELECT payload FROM t").await.unwrap()
        else {
            panic!("expected the committed payload")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values[0].to_string(), "next");
        drop(unread_client);
        server.await.unwrap().unwrap();
    })
    .await
    .expect("the idle writer must release the gate while the notification is blocked");
}
