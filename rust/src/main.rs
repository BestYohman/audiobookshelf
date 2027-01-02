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
mod work;
mod xml;
mod zip_out;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::http::Request;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};

fn main() {
    let cfg = cfg::init();
    log::init_level();
    std::panic::set_hook(Box::new(|panic| error!("[Server] Unexpected problem: {panic}")));
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_keep_alive(Duration::from_secs(5)).enable_all().build().expect("the system can make threads");
    info!("=== Starting Server ===");
    info!("[Server] Init v{} on {} {}", cfg::VERSION, std::env::consts::OS, std::env::consts::ARCH);
    info!("[Server] Options: CONFIG_PATH={}, METADATA_PATH={}, PORT={}, HOST={}, SOURCE={}", cfg.config, cfg.metadata, cfg.port, cfg.host.as_deref().unwrap_or(""), cfg.source);
    #[cfg(windows)]
    end_together();
    let result = runtime.block_on(run());
    if let Err(err) = result {
        error!("[Server] Stopped: {err:#}");
        std::process::exit(1);
    }
    info!("Server stopped. Exiting.");
    runtime.shutdown_timeout(Duration::from_secs(2));
}

/// If this program is ended by force, its ffmpeg ends as well
#[cfg(windows)]
fn end_together() {
    use windows_sys::Win32::System::{JobObjects::*, Threading::GetCurrentProcess};
    // SAFETY: the structure has the size that is given. The job stays open until this program ends, which is its purpose.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        if !job.is_null() && SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size) != 0 {
            AssignProcessToJobObject(job, GetCurrentProcess());
        }
    }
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

    #[cfg(unix)]
    if let Some(path) = cfg.host.as_ref().and_then(|h| h.strip_prefix("unix/")) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::remove_file(path);
        let listener = tokio::net::UnixListener::bind(path).with_context(|| format!("Failed to listen on \"{path}\""))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
        info!("Listening on unix socket {path}");
        return serve(async || listener.accept().await.map(|(stream, _)| (stream, None))).await;
    }

    let listener = listen(cfg.host.as_deref(), &cfg.port)?;
    info!("Listening on port :{}", cfg.port);
    // Finds out if the other side is gone without a word, such as a phone without a network
    let alive = socket2::TcpKeepalive::new().with_time(Duration::from_secs(60)).with_interval(Duration::from_secs(15));
    serve(async || {
        let (stream, remote) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&alive);
        Ok((stream, Some(remote)))
    })
    .await
}

/// Answers until the server is asked to stop
async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(next: impl AsyncFn() -> std::io::Result<(S, Option<SocketAddr>)>) -> Result<()> {
    let routes = Arc::new(routes::all());
    let app = tower::service_fn(move |request: Request<Body>| {
        let remote = request.extensions().get::<SocketAddr>().copied();
        let routes = routes.clone();
        async move { Ok::<_, Infallible>(http::handle(routes, request, remote).await) }
    });
    let (for_apps, for_pages) = socket::layers();
    let app = tower::ServiceBuilder::new().layer(for_apps).layer(for_pages).service(app);
    // Before anything looks at the books
    let turn = work::write_turn().await;
    work::spawn(tools::finish_work(turn));
    cron::start();
    watch::start();

    let (stop, stopped) = tokio::sync::watch::channel(());
    let asked = asked_to_stop();
    tokio::pin!(asked);
    loop {
        let (stream, remote) = tokio::select! {
            next = next() => match next {
                Ok(connection) => connection,
                Err(err) => {
                    // Such as too many open files
                    debug!("[Server] A connection was not accepted: {err}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
            _ = &mut asked => break,
        };
        let (app, mut stopped) = (app.clone(), stopped.clone());
        let service = hyper::service::service_fn(move |mut request: Request<Incoming>| {
            if let Some(remote) = remote {
                request.extensions_mut().insert(remote);
            }
            socket::with_cors(app.clone(), request.map(Body::new))
        });
        // The time counts while a request begins, and between two requests. Proxies keep connections for about a minute.
        let connection = http1::Builder::new().timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(75)).serve_connection(TokioIo::new(stream), service).with_upgrades();
        tokio::spawn(async move {
            tokio::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => {}
                _ = stopped.changed() => {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.await;
                }
            }
        });
    }

    info!("=== Stopping Server ===");
    let start = Instant::now();
    drop((stop.send(()), stopped));
    watch::close();
    playback::close_all().await;
    socket::close();
    work::stop().await;
    // Open streams must not hold up the end
    let _ = tokio::time::timeout(Duration::from_secs(5).saturating_sub(start.elapsed()), stop.closed()).await;
    drop(db::close());
    Ok(())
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
        // Windows ends this program after the tray program, which closes the input when somebody signs out
        // SAFETY: two numbers
        unsafe { windows_sys::Win32::System::Threading::SetProcessShutdownParameters(0x200, 0) };
        let shut_down = async {
            match tokio::signal::windows::ctrl_shutdown() {
                Ok(mut signal) => drop(signal.recv().await),
                Err(_) => std::future::pending().await,
            }
        };
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = input_closed => {}, _ = shut_down => {} }
    }
}
