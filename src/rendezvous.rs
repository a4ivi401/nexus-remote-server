//! Rendezvous service (ALPN `nxp-rdv/1`): registration, presence and
//! connection brokering. Never sees session content.

use crate::Shared;
use anyhow::{Result, bail};
use nexus_proto::frame::{MAX_RDV, read_frame, write_frame};
use nexus_proto::identity::{DeviceId, PublicKey, SessionToken};
use nexus_proto::rdv::{ClientMsg, ErrorCode, Rendezvous, ServerMsg};
use quinn::Connection;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const MAX_LOCAL_ADDRS: usize = 8;
const CONNECTS_PER_MINUTE: f64 = 20.0;

pub struct Online {
    pub key: PublicKey,
    pub observed: SocketAddr,
    pub locals: Vec<SocketAddr>,
    pub tx: mpsc::UnboundedSender<ServerMsg>,
    generation: u64,
}

static GENERATION: AtomicU64 = AtomicU64::new(1);

pub async fn handle(shared: Arc<Shared>, conn: Connection) -> Result<()> {
    let key = nexus_proto::tls::peer_key(&conn)?;
    let observed = conn.remote_address();
    let (mut tx, mut rx) =
        tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await??;

    let Some(ClientMsg::Hello {
        proto,
        agent,
        token,
    }) = tokio::time::timeout(
        Duration::from_secs(10),
        read_frame::<ClientMsg, _>(&mut rx, MAX_RDV),
    )
    .await??
    else {
        bail!("expected Hello");
    };
    let refuse = |code, message: &str| ServerMsg::Error {
        code,
        message: message.to_string(),
    };
    if proto != nexus_proto::PROTO_VERSION {
        let m = refuse(
            ErrorCode::ProtocolVersion,
            &format!("server speaks v{}", nexus_proto::PROTO_VERSION),
        );
        write_frame(&mut tx, &m, MAX_RDV).await?;
        let _ = tx.finish();
        bail!("client {agent} speaks v{proto}");
    }
    if !shared.cfg.tokens.is_empty()
        && !token
            .as_ref()
            .is_some_and(|t| shared.cfg.tokens.contains(t))
    {
        write_frame(
            &mut tx,
            &refuse(ErrorCode::Unauthorized, "registration token required"),
            MAX_RDV,
        )
        .await?;
        let _ = tx.finish();
        tokio::time::sleep(Duration::from_millis(200)).await;
        bail!("unauthorized client {}", key.fingerprint());
    }

    let id = shared.registry.id_for(&key.fingerprint())?;
    write_frame(
        &mut tx,
        &ServerMsg::Welcome {
            proto: nexus_proto::PROTO_VERSION,
            device_id: id,
            observed_addr: observed,
            relay_addr: shared.relay_public,
        },
        MAX_RDV,
    )
    .await?;
    tracing::info!("{id} online from {observed} ({agent})");

    // Outgoing queue: other sessions push IncomingPeer here.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ServerMsg>();
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    shared.online.lock().unwrap().insert(
        id,
        Online {
            key,
            observed,
            locals: Vec::new(),
            tx: out_tx.clone(),
            generation,
        },
    );
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if write_frame(&mut tx, &m, MAX_RDV).await.is_err() {
                break;
            }
        }
    });

    let mut bucket = (CONNECTS_PER_MINUTE, Instant::now());
    let r: Result<()> = async {
        loop {
            let msg = tokio::select! {
                m = read_frame::<ClientMsg, _>(&mut rx, MAX_RDV) => m?,
                e = conn.closed() => bail!("{e}"),
            };
            let Some(msg) = msg else { return Ok(()) };
            match msg {
                ClientMsg::Register {
                    local_addrs,
                    p2p_port: _,
                    caps: _,
                } => {
                    let locals = sanitize_locals(local_addrs);
                    if let Some(o) = shared.online.lock().unwrap().get_mut(&id) {
                        o.locals = locals;
                    }
                    let _ = out_tx.send(ServerMsg::Registered);
                }
                ClientMsg::Connect {
                    target,
                    local_addrs,
                } => {
                    // Token bucket: CONNECTS_PER_MINUTE, refilled continuously.
                    let now = Instant::now();
                    bucket.0 = (bucket.0
                        + (now - bucket.1).as_secs_f64() * CONNECTS_PER_MINUTE / 60.0)
                        .min(CONNECTS_PER_MINUTE);
                    bucket.1 = now;
                    if bucket.0 < 1.0 {
                        let _ = out_tx.send(ServerMsg::ConnectFailed {
                            target,
                            code: ErrorCode::RateLimited,
                        });
                        continue;
                    }
                    bucket.0 -= 1.0;
                    let reply = broker(
                        &shared,
                        id,
                        key,
                        observed,
                        sanitize_locals(local_addrs),
                        target,
                    );
                    let _ = out_tx.send(reply);
                }
                ClientMsg::Presence { ids } => {
                    let online = shared.online.lock().unwrap();
                    let up = ids
                        .into_iter()
                        .take(256)
                        .filter(|i| online.contains_key(i))
                        .collect();
                    let _ = out_tx.send(ServerMsg::Presence { online: up });
                }
                ClientMsg::Ping { seq } => {
                    let _ = out_tx.send(ServerMsg::Pong { seq });
                }
                ClientMsg::Hello { .. } => bail!("duplicate Hello"),
            }
        }
    }
    .await;

    {
        let mut online = shared.online.lock().unwrap();
        if online.get(&id).is_some_and(|o| o.generation == generation) {
            online.remove(&id);
        }
    }
    writer.abort();
    tracing::info!("{id} offline");
    r
}

fn sanitize_locals(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut v: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|a| {
            a.is_ipv4() && !a.ip().is_unspecified() && !a.ip().is_multicast() && a.port() != 0
        })
        .take(MAX_LOCAL_ADDRS)
        .collect();
    v.dedup();
    v
}

fn candidates(observed: SocketAddr, locals: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut v = vec![observed];
    for a in locals {
        if !v.contains(a) {
            v.push(*a);
        }
    }
    v
}

fn broker(
    shared: &Shared,
    me: DeviceId,
    my_key: PublicKey,
    my_observed: SocketAddr,
    my_locals: Vec<SocketAddr>,
    target: DeviceId,
) -> ServerMsg {
    if target == me {
        return ServerMsg::ConnectFailed {
            target,
            code: ErrorCode::BadRequest,
        };
    }
    let online = shared.online.lock().unwrap();
    let Some(host) = online.get(&target) else {
        return ServerMsg::ConnectFailed {
            target,
            code: ErrorCode::Offline,
        };
    };
    let token = SessionToken::random();
    if !shared.relay.allow(token) {
        tracing::warn!("relay full; brokering {me} -> {target} without relay");
    }
    let to_host = ServerMsg::IncomingPeer {
        from: me,
        rendezvous: Rendezvous {
            token,
            peer_key: my_key,
            peer_addrs: candidates(my_observed, &my_locals),
            relay_addr: shared.relay_public,
        },
    };
    if host.tx.send(to_host).is_err() {
        return ServerMsg::ConnectFailed {
            target,
            code: ErrorCode::Offline,
        };
    }
    tracing::info!("brokered {me} -> {target}");
    ServerMsg::PeerInfo {
        target,
        rendezvous: Rendezvous {
            token,
            peer_key: host.key,
            peer_addrs: candidates(host.observed, &host.locals),
            relay_addr: shared.relay_public,
        },
    }
}
