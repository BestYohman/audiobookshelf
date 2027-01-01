//! Audiobookshelf server.
#![recursion_limit = "512"]


mod accounts;
mod audio;
mod auth;
mod authors;
mod backups;
mod book_scan;
mod cfg;
mod collections;
mod covers;
mod cron;
mod custom_providers;
mod db;
mod emails;
mod feeds;
mod ffmpeg;
mod files;
mod find;
mod folders;
mod html;
mod http;
mod items;
mod json;
mod libraries;
mod library;
mod log;
mod memory;
mod migrate;
mod misc;
mod names;
mod net;
mod notifications;
mod oidc;
mod pages;
mod parse;
mod playback;
mod podcast_scan;
mod podcasts;
mod providers;
mod query;
mod routes;
mod rss;
mod scan;
mod settings;
mod share;
mod socket;
mod stats;
mod stream;
mod tasks;
mod tools;
mod upgrade;
mod users;
mod util;
mod watch;
mod xml;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::connect_info::{ConnectInfo, IntoMakeServiceWithConnectInfo};
use axum::serve::ListenerExt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

fn main() {
    let cfg = cfg::init();
    log::init_level();
    std::panic::set_hook(Box::new(|panic| error!("[Server] Unexpected problem: {panic}")));
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_keep_alive(Duration::from_secs(5)).enable_all().build().expect("the system can make threads");
    info!("=== Starting Server ===");
    info!("[Server] Init v{} on {} {}", cfg::VERSION, std::env::consts::OS, std::env::consts::ARCH);
    info!("[Server] Options: CONFIG_PATH={}, METADATA_PATH={}, PORT={}, HOST={}, SOURCE={}", cfg.config, cfg.metadata, cfg.port, cfg.host.as_deref().unwrap_or(""), cfg.source);
    let result = runtime.block_on(run());
    if let Err(err) = result {
        error!("[Server] Stopped: {err:#}");
        std::process::exit(1);
    }
    info!("Server stopped. Exiting.");
    runtime.shutdown_timeout(Duration::from_secs(2));
}

async fn run() -> Result<()> {
    let cfg = cfg::cfg();
    for folder in [&cfg.config, &cfg.metadata] {
        std::fs::create_dir_all(folder).with_context(|| format!("Failed to make the folder \"{folder}\""))?;
    }
    stream::clean_up()?;
    db::init()?;
    settings::load()?;
    log::init()?;
    auth::init()?;
    covers::init()?;
    files::clean_temp_dir();
    users::clean_up()?;
    share::close_expired()?;
    feeds::clean_up()?;
    tools::find_programs().await;

    let routes = Arc::new(routes::all());
    let app = tower::service_fn(move |request: axum::http::Request<Body>| {
        let routes = routes.clone();
        async move {
            let remote = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
            Ok::<_, std::convert::Infallible>(http::handle(routes, request, remote).await)
        }
    });
    let (for_apps, for_pages) = socket::layers();
    let app = tower::ServiceBuilder::new().layer(for_apps).layer(for_pages).service(app);
    let app = axum::Router::new().fallback_service(app);

    #[cfg(unix)]
    if let Some(path) = cfg.host.as_ref().and_then(|h| h.strip_prefix("unix/")) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::remove_file(path);
        let listener = tokio::net::UnixListener::bind(path).with_context(|| format!("Failed to listen on \"{path}\""))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
        info!("Listening on unix socket {path}");
        start_work();
        return end(axum::serve(listener, app).with_graceful_shutdown(asked_to_stop()).await).await;
    }

    let listener = listen(cfg.host.as_deref(), &cfg.port)?;
    info!("Listening on port :{}", cfg.port);
    start_work();
    let app: IntoMakeServiceWithConnectInfo<_, SocketAddr> = app.into_make_service_with_connect_info();
    let listener = listener.tap_io(|stream| drop(stream.set_nodelay(true)));
    end(axum::serve(listener, app).with_graceful_shutdown(asked_to_stop()).await).await
}

/// What goes on besides the answers
fn start_work() {
    cron::start();
    watch::start();
}

fn listen(host: Option<&str>, port: &str) -> Result<tokio::net::TcpListener> {
    use socket2::{Domain, Socket, Type};
    let port: u16 = port.trim().parse().with_context(|| format!("Invalid port \"{port}\""))?;
    let open = |address: SocketAddr| -> std::io::Result<Socket> {
        let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
        if address.is_ipv6() {
            // Windows needs this to take both kinds of addresses
            let _ = socket.set_only_v6(false);
        }
        #[cfg(unix)]
        socket.set_reuse_address(true)?;
        socket.bind(&address.into())?;
        socket.listen(1024)?;
        socket.set_nonblocking(true)?;
        Ok(socket)
    };
    let socket = match host {
        Some(host) => {
            use std::net::ToSocketAddrs;
            let address = (host, port).to_socket_addrs().ok().and_then(|mut a| a.next()).with_context(|| format!("Unknown address \"{host}\""))?;
            open(address)
        }
        None => match open(SocketAddr::from(([0u16; 8], port))) {
            Err(err) if err.kind() != std::io::ErrorKind::AddrInUse => open(SocketAddr::from(([0u8; 4], port))),
            other => other,
        },
    };
    let socket = socket.with_context(|| format!("Failed to listen on port {port}"))?;
    Ok(tokio::net::TcpListener::from_std(socket.into())?)
}

async fn asked_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} },
            Err(_) => drop(tokio::signal::ctrl_c().await),
        }
    }
    #[cfg(windows)]
    {
        // The tray program closes the input of the server when it wants the server to stop
        let input_closed = async {
            if cfg::env("STOP_WHEN_INPUT_CLOSES").is_none() {
                return std::future::pending().await;
            }
            let _ = tokio::task::spawn_blocking(|| std::io::copy(&mut std::io::stdin(), &mut std::io::sink())).await;
        };
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = input_closed => {} }
    }
    info!("=== Stopping Server ===");
    watch::close();
    playback::close_all().await;
    socket::close();
    // Open streams must not hold up the end
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let _closed = db::close();
        info!("Server stopped. Exiting.");
        std::process::exit(0);
    });
}

async fn end(result: std::io::Result<()>) -> Result<()> {
    drop(db::close());
    Ok(result?)
}
