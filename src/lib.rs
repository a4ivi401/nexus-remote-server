//! Nexus Remote self-hosted server: rendezvous (QUIC, UDP 7700) and blind
//! relay (UDP 7701) in one process.
//!
//! The server is deliberately *untrusted* by clients: it never sees session
//! content and cannot impersonate peers (see `nexus-protocol/PROTOCOL.md`).
#![forbid(unsafe_code)]

pub mod registry;
pub mod relay;
pub mod rendezvous;

use anyhow::{Context, Result};
use nexus_proto::identity::{DeviceId, Fingerprint};
use nexus_proto::tls::{self, Identity};
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{Endpoint, TransportConfig};
use registry::Registry;
use relay::Relay;
use rendezvous::Online;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Config {
    /// Where `server.key` and `devices.json` live. `None` = ephemeral (tests).
    pub data_dir: Option<PathBuf>,
    pub rdv_bind: SocketAddr,
    pub relay_bind: SocketAddr,
    /// Relay address announced to clients. Unspecified IP = "same host as
    /// the rendezvous server", which is right unless the relay runs elsewhere.
    pub relay_public: Option<SocketAddr>,
    /// Private mode: only clients presenting one of these tokens may register.
    pub tokens: HashSet<String>,
    pub max_relay_sessions: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: None,
            rdv_bind: ([0, 0, 0, 0], nexus_proto::DEFAULT_RDV_PORT).into(),
            relay_bind: ([0, 0, 0, 0], nexus_proto::DEFAULT_RELAY_PORT).into(),
            relay_public: None,
            tokens: HashSet::new(),
            max_relay_sessions: 1000,
        }
    }
}

pub struct Shared {
    pub cfg: Config,
    pub registry: Registry,
    pub relay: Relay,
    pub relay_public: SocketAddr,
    pub online: Mutex<HashMap<DeviceId, Online>>,
}

pub struct Running {
    pub rdv_addr: SocketAddr,
    pub relay_addr: SocketAddr,
    pub fingerprint: Fingerprint,
    pub shared: Arc<Shared>,
    endpoint: Endpoint,
}

impl Running {
    pub fn shutdown(&self) {
        self.endpoint.close(0u32.into(), b"shutdown");
    }
}

fn transport() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.max_idle_timeout(Some(Duration::from_secs(60).try_into().unwrap()));
    t.max_concurrent_bidi_streams(1u32.into());
    t.max_concurrent_uni_streams(0u32.into());
    Arc::new(t)
}

/// Bind sockets and spawn all services on the current Tokio runtime.
pub async fn start(cfg: Config) -> Result<Running> {
    let identity = match &cfg.data_dir {
        Some(dir) => {
            let (id, created) =
                Identity::load_or_create(&dir.join("server.key")).context("loading server key")?;
            if created {
                tracing::info!("generated new server key");
            }
            std::fs::write(
                dir.join("server.pub"),
                format!("{}\n", id.fingerprint().to_hex()),
            )?;
            id
        }
        None => Identity::generate()?,
    };
    let fingerprint = identity.fingerprint();
    let registry = Registry::open(cfg.data_dir.as_ref().map(|d| d.join("devices.json")))?;

    let relay_sock = tokio::net::UdpSocket::bind(cfg.relay_bind)
        .await
        .context("binding relay port")?;
    let relay_addr = relay_sock.local_addr()?;
    let relay = Relay::new(cfg.max_relay_sessions);
    tokio::spawn(relay.clone().run(relay_sock));

    let crypto = tls::server_config(&identity, nexus_proto::ALPN_RDV)?;
    let mut server =
        quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(crypto)?));
    server.transport_config(transport());
    let mut ep_cfg = quinn::EndpointConfig::default();
    ep_cfg.grease_quic_bit(false);
    let socket = std::net::UdpSocket::bind(cfg.rdv_bind).context("binding rendezvous port")?;
    let endpoint = Endpoint::new(
        ep_cfg,
        Some(server),
        socket,
        quinn::default_runtime().unwrap(),
    )?;
    let rdv_addr = endpoint.local_addr()?;

    let relay_public = cfg
        .relay_public
        .unwrap_or_else(|| SocketAddr::new([0, 0, 0, 0].into(), relay_addr.port()));
    let shared = Arc::new(Shared {
        cfg,
        registry,
        relay,
        relay_public,
        online: Mutex::default(),
    });

    let (ep, s) = (endpoint.clone(), shared.clone());
    tokio::spawn(async move {
        while let Some(incoming) = ep.accept().await {
            let s = s.clone();
            tokio::spawn(async move {
                let from = incoming.remote_address();
                match incoming.await {
                    Ok(conn) => {
                        if let Err(e) = rendezvous::handle(s, conn).await {
                            tracing::debug!("client {from}: {e:#}");
                        }
                    }
                    Err(e) => tracing::debug!("handshake from {from} failed: {e}"),
                }
            });
        }
    });

    Ok(Running {
        rdv_addr,
        relay_addr,
        fingerprint,
        shared,
        endpoint,
    })
}
