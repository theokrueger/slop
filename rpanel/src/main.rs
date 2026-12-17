use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use axum::Router;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use clap::Parser;
use tokio::net::TcpListener;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

use rpanel::{
    app::router,
    config::{Config, ServerConfig},
    net::{NetworkHistory, RETENTION, SAMPLE_INTERVAL, save, spawn_sampler},
    route::build_routes,
    state::{AppState, PanelState, build_client},
};

#[derive(Debug, Parser)]
#[command(version, about = "Reverse proxy with a server-rendered status panel")]
struct Args {
    /// Path to the YAML configuration file.
    #[arg(short, long, value_name = "FILE", default_value_os_t = default_config_path())]
    config: PathBuf,

    /// Validate configuration values and exit without loading TLS files.
    #[arg(long)]
    check: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config = Config::load(&args.config)?;

    if args.check {
        println!("{}: ok", args.config.display());
        return Ok(());
    }

    let _log_guard = init_logging(&config.server)?;
    // axum-server is built without a default crypto provider; install ring
    // before loading any TLS configuration. An existing provider is fine.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    let addr = resolve_addr(&config.server).await?;
    let insecure = config.server.allow_insecure;
    let tls = if insecure {
        None
    } else {
        let cert = config
            .server
            .cert
            .as_ref()
            .context("server.cert is required")?;
        let key = config
            .server
            .key
            .as_ref()
            .context("server.key is required")?;
        Some(
            RustlsConfig::from_pem_file(cert, key)
                .await
                .with_context(|| {
                    format!(
                        "loading TLS certificate {} and key {}",
                        cert.display(),
                        key.display()
                    )
                })?,
        )
    };

    let routes = Arc::new(build_routes(&config.groups));
    let client = build_client(config.server.allow_insecure_upstream)?;
    let network = Arc::new(network_history(&config));

    let sample_network = config.panel.enable && config.panel.status.network;
    let panel_state = config.panel.enable.then(|| {
        Arc::new(PanelState {
            config: config.panel.clone(),
            network: network.clone(),
        })
    });

    tracing::info!(
        %addr,
        tls = !insecure,
        groups = config.groups.len(),
        "starting rpanel"
    );

    let state = Arc::new(AppState {
        config: Arc::new(config),
        routes,
        client,
        panel: panel_state,
    });

    let app = router(state);
    let handle = axum_server::Handle::<SocketAddr>::new();
    spawn_shutdown(handle.clone());
    serve(addr, tls, app, handle, network, sample_network).await
}

fn default_config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("rpanel.yaml")
}

fn default_state_path() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("rpanel")
        .join("network.yaml")
}

fn network_history(config: &Config) -> NetworkHistory {
    // Only persist when the panel will actually sample network counters;
    // otherwise there is nothing to remember across restarts.
    if !config.panel.enable || !config.panel.status.network {
        return NetworkHistory::new(RETENTION);
    }
    let path = config
        .panel
        .network_state
        .clone()
        .unwrap_or_else(default_state_path);
    NetworkHistory::with_state(RETENTION, path)
}

fn init_logging(server: &ServerConfig) -> Result<Option<WorkerGuard>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    match &server.log {
        Some(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating log directory {}", parent.display()))?;
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("opening log file {}", path.display()))?;
            let (writer, guard) = tracing_appender::non_blocking(file);
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_ansi(false)
                .init();
            Ok(Some(guard))
        }
        None => {
            tracing_subscriber::fmt().with_env_filter(filter).init();
            Ok(None)
        }
    }
}

async fn resolve_addr(server: &ServerConfig) -> Result<SocketAddr> {
    let mut addrs = tokio::net::lookup_host((server.host.as_str(), server.port))
        .await
        .with_context(|| format!("resolving {}:{}", server.host, server.port))?;
    let first = addrs
        .next()
        .with_context(|| format!("no address found for {}:{}", server.host, server.port))?;
    Ok(if first.is_ipv4() {
        first
    } else {
        addrs.find(SocketAddr::is_ipv4).unwrap_or(first)
    })
}

async fn serve(
    addr: SocketAddr,
    tls: Option<RustlsConfig>,
    app: Router,
    handle: axum_server::Handle<SocketAddr>,
    network: Arc<NetworkHistory>,
    sample_network: bool,
) -> Result<()> {
    // Don't sample or save if another process already owns the listen socket.
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    let server = axum_server::Server::from_listener(listener).handle(handle);
    let service = app.into_make_service_with_connect_info::<SocketAddr>();
    let sampler = sample_network.then(|| spawn_sampler(network.clone(), SAMPLE_INTERVAL));
    let result = match tls {
        Some(tls) => {
            server
                .acceptor(RustlsAcceptor::new(tls))
                .serve(service)
                .await
        }
        None => server.serve(service).await,
    };

    // Finish stopping the sampler before publishing the final snapshot.
    if let Some(sampler) = sampler {
        sampler.abort();
        if let Err(err) = sampler.await
            && !err.is_cancelled()
        {
            tracing::warn!(%err, "network sampler stopped unexpectedly");
        }
    }
    save(&network);

    result.map_err(Into::into)
}

fn spawn_shutdown(handle: axum_server::Handle<SocketAddr>) {
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        handle.graceful_shutdown(Some(Duration::from_secs(10)));
    });
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }

    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_bind_does_not_replace_an_existing_history() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let path =
            std::env::temp_dir().join(format!("rpanel-bind-error-{}.yaml", std::process::id()));
        let state = "version: 1\nlifetime: {rx: 10, tx: 20}\n";
        std::fs::write(&path, state).unwrap();
        let network = Arc::new(NetworkHistory::with_state(RETENTION, path.clone()));

        let result = serve(
            listener.local_addr().unwrap(),
            None,
            Router::new(),
            axum_server::Handle::new(),
            network,
            true,
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("binding"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), state);
        std::fs::remove_file(path).unwrap();
    }
}
