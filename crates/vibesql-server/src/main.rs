use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::Result;
use bytes::BytesMut;
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::broadcast};
use tracing::{error, info, warn};
use vibesql_server::{
    auth::PasswordStore,
    config::Config,
    connection::{ConnectionHandler, TableMutationNotification},
    http::{create_http_router, DEFAULT_DATABASE_NAME},
    observability::ObservabilityProvider,
    persistence::PersistentStore,
    protocol::BackendMessage,
    registry::DatabaseRegistry,
    replication::ReplicationHandle,
    subscription::SubscriptionManager,
};

/// Worker-thread stack size for the server's tokio runtime.
///
/// Trigger recursion executes as native Rust call-stack recursion on whatever
/// thread runs the DML (~8.7 KiB/level in release; see
/// `vibesql_executor`'s `MAX_TRIGGER_RECURSION_DEPTH`, capped at 700). Query
/// execution — including trigger-firing INSERT/UPDATE/DELETE and the openraft
/// replicated-apply path — runs *synchronously* on tokio worker threads
/// (connection handlers are `tokio::spawn`ed; the consensus state machine
/// applies on this same runtime). tokio's default worker stack is 2 MiB, which
/// overflows at depth ~240 — a remote client driving a self-recursive trigger
/// could crash the process (SIGABRT) before the 700 cap ever fires (a DoS).
///
/// We therefore size the worker stack at 8 MiB, matching the CLI's main-thread
/// stack, so the 700 cap (~6.1 MiB at peak) errors cleanly everywhere instead
/// of overflowing. The cost is modest: 8 MiB of *address space* reserved per
/// worker (pages are committed lazily on use). See #5479 and #5533.
const SERVER_WORKER_STACK_SIZE: usize = 8 * 1024 * 1024;

/// How long a graceful shutdown waits for in-flight HTTP requests before it
/// checkpoints anyway (long-lived SSE subscriptions never finish on their
/// own). Safe to cut short: the final checkpoint takes each database's write
/// lock, so it never races a statement, and every acknowledged write has
/// already passed its WAL barrier.
const HTTP_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(SERVER_WORKER_STACK_SIZE)
        .build()?;
    let result = runtime.block_on(async_main());
    // After a durable shutdown, connection tasks may still be parked on the
    // database locks the final checkpoint keeps; do not wait for them.
    runtime.shutdown_background();
    result
}

/// Resolves on SIGINT (Ctrl-C) or, on Unix, SIGTERM.
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => tokio::select! {
                _ = tokio::signal::ctrl_c() => "SIGINT",
                _ = term.recv() => "SIGTERM",
            },
            Err(e) => {
                warn!(
                    "Cannot install SIGTERM handler ({e}); only SIGINT triggers a clean shutdown"
                );
                let _ = tokio::signal::ctrl_c().await;
                "SIGINT"
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl-C"
    }
}

async fn async_main() -> Result<()> {
    // Load configuration first (needed for observability setup). A config
    // file that exists but is invalid is fatal: falling back to defaults
    // would, e.g., silently turn a durable deployment into an in-memory one.
    let (config, from_file) = Config::load_or_default()?;
    if !from_file {
        eprintln!("Warning: no configuration file found; using default configuration");
    }
    config.validate()?;

    // Initialize observability (this sets up tracing subscriber if configured)
    let observability = ObservabilityProvider::init(&config.observability)?;

    // Initialize basic tracing if observability didn't set it up
    if !config.observability.enabled || !config.observability.logs.bridge_tracing {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(
                |_| tracing_subscriber::EnvFilter::new(config.logging.level.to_lowercase()),
            ))
            .try_init()
            .ok(); // Ignore error if already initialized
    }

    info!("Starting VibeSQL Server v{}", env!("CARGO_PKG_VERSION"));
    info!("Configuration:");
    info!("  PostgreSQL Wire Protocol:");
    info!("    Host: {}", config.server.host);
    info!("    Port: {}", config.server.port);
    info!("    Max connections: {}", config.server.max_connections);
    info!("    SSL enabled: {}", config.server.ssl_enabled);
    info!("    Writer busy timeout: {} ms", config.server.busy_timeout_ms);
    info!(
        "    Idle-in-transaction timeout: {} ms (0 = disabled)",
        config.server.idle_in_transaction_timeout_ms
    );
    info!("  HTTP REST API:");
    info!("    Enabled: {}", config.http.enabled);
    if config.http.enabled {
        info!("    Host: {}", config.http.host);
        info!("    Port: {}", config.http.port);
    }
    info!("  Auth method: {}", config.auth.method);
    info!("  Observability enabled: {}", config.observability.enabled);
    info!("  Replication enabled: {}", config.replication.enabled);
    match &config.storage.data_dir {
        Some(dir) => info!(
            "  Storage: durable ({}), data_dir {}, checkpoint every {}s",
            config.storage.durability,
            dir.display(),
            config.storage.checkpoint_interval_secs
        ),
        None if config.replication.enabled => {
            info!("  Storage: replicated (see [replication] data_dir)")
        }
        None => info!("  Storage: in-memory (set [storage] data_dir to persist across restarts)"),
    }

    // Durable standalone storage (#6773): prepare the data directory now so
    // a misconfiguration fails startup before anything binds.
    let persistent_store = if config.storage.is_durable() {
        Some(PersistentStore::new(&config.storage)?)
    } else {
        None
    };

    // Boot the consensus voter when replicated mode is configured
    // (#5383). Sessions then route writes through it; standalone mode
    // (the default) is untouched.
    let replication = if config.replication.enabled {
        let handle = ReplicationHandle::start(&config.replication).await?;
        info!(
            "Replicated mode: node {} of a {}-node cluster (writes route through consensus)",
            handle.node_id(),
            handle.cluster_size(),
        );
        Some(handle)
    } else {
        None
    };

    // Load password store if password file is configured
    let password_store = if let Some(ref password_file) = config.auth.password_file {
        info!("Loading password file: {:?}", password_file);
        match PasswordStore::load_from_file(password_file) {
            Ok(store) => {
                info!("Password file loaded successfully");
                Some(Arc::new(store))
            }
            Err(e) => {
                error!("Failed to load password file: {}", e);
                if config.auth.method != "trust" {
                    return Err(e);
                }
                None
            }
        }
    } else {
        if config.auth.method != "trust" {
            error!("Password file not configured, but auth method is '{}'", config.auth.method);
            return Err(anyhow::anyhow!(
                "Password file required for '{}' authentication method",
                config.auth.method
            ));
        }
        None
    };

    // Create a shared database registry for wire protocol connections
    // Each database name maps to a shared Database instance. In durable mode
    // every database is file-backed under `[storage] data_dir`.
    // Writes are serialized per database by a single-writer lock (#6910);
    // other writers wait up to `[server] busy_timeout_ms` for it.
    let database_registry = match &persistent_store {
        Some(store) => DatabaseRegistry::with_persistence(Arc::clone(store)),
        None => DatabaseRegistry::new(),
    }
    .with_busy_timeout(std::time::Duration::from_millis(config.server.busy_timeout_ms));

    // Create the shared database for the standalone HTTP API and
    // subscriptions by registering it in the database registry under
    // `DEFAULT_DATABASE_NAME` (#6448). This is what makes `HttpState.db`
    // (`/api/tables`, subscriptions) the **same** instance
    // `registry.get_or_create(DEFAULT_DATABASE_NAME)` resolves for `/api/query`,
    // GraphQL, and the standalone blob storage router — a write through any of
    // those surfaces is immediately visible through any of the others.
    //
    // In durable mode this recovers the database (checkpoint + WAL replay)
    // before any listener binds, as it does every allow-listed database.
    let (db, change_rx) = database_registry
        .get_or_create_with(DEFAULT_DATABASE_NAME, |db| db.enable_change_events(1024))
        .await?;
    let change_rx = change_rx.expect("the default database is created at startup");
    if let Some(store) = &persistent_store {
        for name in store.startup_databases() {
            database_registry.get_or_create(&name).await?;
        }
    }
    let checkpoint_task = persistent_store.as_ref().and_then(|s| s.spawn_periodic_checkpoints());

    // Bind to address
    let addr: SocketAddr = format!("{}:{}", config.server.host, config.server.port)
        .parse()
        .expect("Invalid server address");

    let listener = TcpListener::bind(&addr).await?;
    // Log the bound address, not the configured one: with `port = 0` this is
    // the only way to learn which port the OS chose (#6923).
    info!("Server listening on {}", listener.local_addr()?);

    // Share configuration and observability across handlers
    let config = Arc::new(config);
    let observability = Arc::new(observability);

    // Track active connections
    let active_connections = Arc::new(AtomicUsize::new(0));

    // Create a broadcast channel for cross-connection subscription notifications
    // When one connection mutates data, other connections with subscriptions on
    // the affected tables need to be notified. The channel capacity should be
    // large enough to handle bursts of mutations without dropping messages.
    let (mutation_broadcast_tx, _mutation_broadcast_rx) =
        broadcast::channel::<TableMutationNotification>(1024);

    // Create the global subscription manager
    let subscription_manager = Arc::new(SubscriptionManager::new());
    let subscription_manager_for_handler = Arc::clone(&subscription_manager);

    // Spawn the subscription manager event loop in a background task.
    //
    // Standalone mode drives subscriptions from the local HTTP `Database`'s
    // change stream. Replicated mode (#5422) instead drives them from the
    // consensus **apply-path** change feed: every node — leader or follower —
    // emits a change event as it applies a committed entry, and the loop
    // re-runs affected subscriptions against the applied state machine. This is
    // what lets a subscriber on any node observe committed writes (the local
    // HTTP `Database` receives no replicated writes, so its change stream would
    // never fire). On a snapshot install the feed closes; the loop exits and is
    // restarted with a fresh receiver.
    let db_for_subscription_task = db.clone();
    let subscription_manager_for_loop = Arc::clone(&subscription_manager);
    let replication_for_subs = replication.clone();
    tokio::spawn(async move {
        match replication_for_subs {
            Some(handle) => {
                info!("Starting replicated (apply-path) subscription event loop");
                loop {
                    let Some(change_rx) = handle.subscribe_changes() else {
                        warn!("Apply-path change feed unavailable; subscriptions disabled");
                        break;
                    };
                    let handle_for_query = Arc::clone(&handle);
                    let query_fn = move |query: &str| {
                        handle_for_query.with_applied_db(|db| {
                            SubscriptionManager::execute_query_against(query, db)
                        })
                    };
                    subscription_manager_for_loop
                        .run_replicated_event_loop(change_rx, query_fn)
                        .await;
                    // The feed closed (snapshot install or shutdown). Re-subscribe
                    // to pick up the new state machine; if it is gone, stop.
                    info!("Apply-path change feed closed; re-subscribing");
                }
            }
            None => {
                info!("Starting subscription manager event loop");
                subscription_manager_for_loop
                    .run_event_loop(change_rx, db_for_subscription_task)
                    .await;
            }
        }
        info!("Subscription manager event loop stopped");
    });

    // Spawn HTTP server if enabled
    let (http_shutdown_tx, http_shutdown_rx) = tokio::sync::watch::channel(false);
    let mut http_task = None;
    if config.http.enabled {
        let http_addr: SocketAddr = format!("{}:{}", config.http.host, config.http.port)
            .parse()
            .expect("Invalid HTTP address");
        let db_for_http = db.clone();
        let subscription_manager_for_http = Arc::clone(&subscription_manager);
        // Share the database registry with the HTTP server
        let registry_for_http = database_registry.clone();

        let metrics_for_http = observability.metrics().cloned();
        let replication_for_http = replication.clone();
        let graphql_allow_raw_where = config.server.graphql_allow_raw_where;
        let mut http_shutdown_rx = http_shutdown_rx;
        http_task = Some(tokio::spawn(async move {
            let app = create_http_router(
                db_for_http,
                registry_for_http,
                subscription_manager_for_http,
                metrics_for_http,
                replication_for_http,
                graphql_allow_raw_where,
            );
            let listener = tokio::net::TcpListener::bind(&http_addr)
                .await
                .expect("Failed to bind HTTP server");

            let bound_addr = listener.local_addr().expect("HTTP listener has no local address");
            info!("HTTP REST API listening on http://{}", bound_addr);

            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = http_shutdown_rx.wait_for(|stop| *stop).await;
                })
                .await
                .expect("HTTP server error");
        }));
    }

    // Graceful shutdown on SIGTERM/SIGINT in durable mode (#6773). In-memory
    // mode keeps the default signal behavior: there is nothing to save.
    let durable = persistent_store.is_some();
    let shutdown = async move {
        if durable {
            shutdown_signal().await
        } else {
            std::future::pending().await
        }
    };
    tokio::pin!(shutdown);

    let shutdown_reason = loop {
        // Accept new connections (until a shutdown signal arrives)
        let accepted = tokio::select! {
            reason = &mut shutdown => break reason,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((mut stream, peer_addr)) => {
                info!("New connection from {}", peer_addr);

                // Check if we've reached the connection limit using compare_exchange
                let max_conns = config.server.max_connections;
                let mut current = active_connections.load(Ordering::Acquire);

                loop {
                    if current >= max_conns {
                        // At limit - reject connection
                        warn!(
                            "Connection limit reached ({}/{}), rejecting connection from {}",
                            current, max_conns, peer_addr
                        );

                        // Send PostgreSQL error response (53300 = too_many_connections)
                        let mut buf = BytesMut::new();
                        let mut fields = HashMap::new();
                        fields.insert(b'S', "FATAL".to_string());
                        fields.insert(b'V', "FATAL".to_string());
                        fields.insert(b'C', "53300".to_string());
                        fields.insert(
                            b'M',
                            format!(
                                "sorry, too many clients already (max_connections={})",
                                max_conns
                            ),
                        );
                        BackendMessage::ErrorResponse { fields }.encode(&mut buf);

                        // Try to send error and close connection
                        if let Err(e) = stream.write_all(&buf).await {
                            error!("Failed to send rejection error to {}: {}", peer_addr, e);
                        }
                        let _ = stream.shutdown().await;
                        break;
                    }

                    // Try to atomically increment the counter
                    match active_connections.compare_exchange_weak(
                        current,
                        current + 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            // Successfully incremented - proceed with connection
                            let config = Arc::clone(&config);
                            let observability = Arc::clone(&observability);
                            let password_store = password_store.clone();
                            let active_connections = Arc::clone(&active_connections);
                            let subscription_manager =
                                Arc::clone(&subscription_manager_for_handler);

                            // Record connection metric
                            if let Some(metrics) = observability.metrics() {
                                metrics.record_connection();
                            }

                            // Clone the database registry for this connection
                            let database_registry = database_registry.clone();

                            // Clone the mutation broadcast sender for this connection
                            let mutation_broadcast_tx = mutation_broadcast_tx.clone();

                            // Clone the replication handle for this connection
                            let replication = replication.clone();

                            // Spawn a new task for each connection
                            tokio::spawn(async move {
                                let mut handler = ConnectionHandler::new(
                                    stream,
                                    peer_addr,
                                    config,
                                    observability,
                                    password_store,
                                    active_connections,
                                    database_registry,
                                    subscription_manager,
                                    mutation_broadcast_tx,
                                );
                                if let Some(handle) = replication {
                                    handler = handler.with_replication(handle);
                                }
                                if let Err(e) = handler.handle().await {
                                    error!("Connection error from {}: {}", peer_addr, e);
                                }
                                info!("Connection closed: {}", peer_addr);
                            });
                            break;
                        }
                        Err(new_current) => {
                            // Another thread changed the value, retry
                            current = new_current;
                        }
                    }
                }
            }
            Err(e) => {
                error!("Failed to accept connection: {}", e);
            }
        }
    };

    // Durable shutdown: stop accepting, drain HTTP briefly, then checkpoint
    // every database under its write lock (which also waits for in-flight
    // statements) and keep those locks until the process exits.
    info!("Received {shutdown_reason}: shutting down");
    drop(listener);
    let _ = http_shutdown_tx.send(true);
    if let Some(task) = http_task {
        if tokio::time::timeout(HTTP_SHUTDOWN_GRACE, task).await.is_err() {
            warn!("HTTP requests still open after {:?}; checkpointing anyway", HTTP_SHUTDOWN_GRACE);
        }
    }
    if let Some(task) = checkpoint_task {
        task.abort();
    }
    let Some(store) = persistent_store else {
        return Ok(());
    };
    let (result, guards) = store.shutdown().await;
    // Hold every database's write lock until the process exits, so no
    // statement can apply after its final checkpoint.
    std::mem::forget(guards);
    match &result {
        Ok(()) => info!("Shutdown complete; all databases checkpointed"),
        Err(e) => error!("Shutdown finished with errors: {e:#}"),
    }
    result
}
