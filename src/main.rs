use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;

/// Nexus Remote server: rendezvous + relay.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Directory for the server key and device registry.
    #[arg(long, env = "NEXUS_DATA", default_value = "./data")]
    data: PathBuf,
    /// Rendezvous (QUIC) bind address.
    #[arg(long, env = "NEXUS_RDV_BIND", default_value = "0.0.0.0:7700")]
    rdv_bind: SocketAddr,
    /// Relay (UDP) bind address.
    #[arg(long, env = "NEXUS_RELAY_BIND", default_value = "0.0.0.0:7701")]
    relay_bind: SocketAddr,
    /// Relay address to announce, if it differs from the rendezvous host
    /// (e.g. relay on another machine). Default: same host, relay port.
    #[arg(long, env = "NEXUS_RELAY_PUBLIC")]
    relay_public: Option<SocketAddr>,
    /// Private mode: comma-separated registration tokens. Empty = open.
    #[arg(long, env = "NEXUS_TOKENS", value_delimiter = ',')]
    tokens: Vec<String>,
    /// Maximum concurrent relay allocations.
    #[arg(long, env = "NEXUS_MAX_RELAY", default_value_t = 1000)]
    max_relay: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,quinn=warn".into()),
        )
        .init();
    let a = Args::parse();
    std::fs::create_dir_all(&a.data)?;
    let tokens: std::collections::HashSet<String> = a
        .tokens
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let private = !tokens.is_empty();
    let running = nexus_server::start(nexus_server::Config {
        data_dir: Some(a.data.clone()),
        rdv_bind: a.rdv_bind,
        relay_bind: a.relay_bind,
        relay_public: a.relay_public,
        tokens,
        max_relay_sessions: a.max_relay,
    })
    .await?;

    println!("Nexus server v{}", env!("CARGO_PKG_VERSION"));
    println!("  rendezvous  udp {}", running.rdv_addr);
    println!("  relay       udp {}", running.relay_addr);
    println!(
        "  mode        {}",
        if private {
            "private (token required)"
        } else {
            "open"
        }
    );
    println!("  devices     {}", running.shared.registry.len());
    println!();
    println!("  Server key (put this into the clients' settings to pin the server):");
    println!("    {}", running.fingerprint.to_hex());
    println!("    short: {}", running.fingerprint);

    // `docker stop` and systemd send SIGTERM.
    let mut stop = std::pin::pin!(stop_signal());
    let mut stats = tokio::time::interval(std::time::Duration::from_secs(300));
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = stats.tick() => {
                let online = running.shared.online.lock().unwrap().len();
                let r = running.shared.relay.stats();
                tracing::info!("online {online}, relay allocations {} ({} paired)", r.allocations, r.paired);
            }
        }
    }
    tracing::info!("shutting down");
    running.shutdown();
    // Let the close frames out, so clients reconnect right away.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    Ok(())
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
