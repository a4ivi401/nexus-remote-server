//! Blind UDP relay.
//!
//! Allocations are created only by the rendezvous broker (one per brokered
//! connection, keyed by a random 128-bit token), so the relay cannot be used
//! as an open proxy. Each side binds its UDP source address with
//! `RelayBind{token, role}`; afterwards every non-service datagram from one
//! side is forwarded unchanged to the other. Payloads are end-to-end
//! encrypted QUIC — the relay never sees plaintext or keys.

use nexus_proto::identity::SessionToken;
use nexus_proto::mux::{self, MuxPacket, RelayRole};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

/// Unpaired allocations expire after this.
const PAIR_TIMEOUT: Duration = Duration::from_secs(60);
/// Paired allocations expire after this long without traffic.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug)]
struct Alloc {
    viewer: Option<SocketAddr>,
    host: Option<SocketAddr>,
    created: Instant,
    last: Instant,
    bytes: u64,
}

impl Alloc {
    fn paired(&self) -> bool {
        self.viewer.is_some() && self.host.is_some()
    }
}

#[derive(Default)]
struct State {
    allocs: HashMap<SessionToken, Alloc>,
    by_addr: HashMap<SocketAddr, (SessionToken, RelayRole)>,
}

#[derive(Clone)]
pub struct Relay {
    state: Arc<Mutex<State>>,
    max_allocs: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RelayStats {
    pub allocations: usize,
    pub paired: usize,
}

impl Relay {
    pub fn new(max_allocs: usize) -> Self {
        Self {
            state: Arc::default(),
            max_allocs,
        }
    }

    /// Authorize a token (called by the broker). Returns false when full.
    pub fn allow(&self, token: SessionToken) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.allocs.len() >= self.max_allocs {
            return false;
        }
        let now = Instant::now();
        s.allocs.insert(
            token,
            Alloc {
                viewer: None,
                host: None,
                created: now,
                last: now,
                bytes: 0,
            },
        );
        true
    }

    pub fn stats(&self) -> RelayStats {
        let s = self.state.lock().unwrap();
        RelayStats {
            allocations: s.allocs.len(),
            paired: s.allocs.values().filter(|a| a.paired()).count(),
        }
    }

    pub async fn run(self, sock: UdpSocket) {
        let sock = Arc::new(sock);
        {
            let me = self.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    me.expire();
                }
            });
        }
        let mut buf = vec![0u8; 65536];
        loop {
            let (n, from) = match sock.recv_from(&mut buf).await {
                Ok(x) => x,
                Err(e) => {
                    // ICMP port unreachable surfaces as an error on some OSes.
                    tracing::trace!("relay recv: {e}");
                    continue;
                }
            };
            let pkt = &buf[..n];
            if mux::is_mux(pkt) {
                if let Some(MuxPacket::RelayBind { token, role }) = mux::decode(pkt) {
                    let replies = self.bind(token, role, from);
                    for (to, p) in replies {
                        let _ = sock.send_to(&mux::encode(&p), to).await;
                    }
                }
                continue;
            }
            let to = self.forward_target(from, n);
            if let Some(to) = to {
                let _ = sock.send_to(pkt, to).await;
            }
        }
    }

    fn bind(
        &self,
        token: SessionToken,
        role: RelayRole,
        from: SocketAddr,
    ) -> Vec<(SocketAddr, MuxPacket)> {
        let mut s = self.state.lock().unwrap();
        let s = &mut *s;
        let Some(a) = s.allocs.get_mut(&token) else {
            return Vec::new(); // unknown token: stay silent
        };
        let was_paired = a.paired();
        let slot = match role {
            RelayRole::Viewer => &mut a.viewer,
            RelayRole::Host => &mut a.host,
        };
        if let Some(old) = slot.replace(from)
            && old != from
        {
            s.by_addr.remove(&old);
        }
        s.by_addr.insert(from, (token, role));
        a.last = Instant::now();
        let paired = a.paired();
        let mut out = vec![(from, MuxPacket::RelayBound { token, paired })];
        if paired && !was_paired {
            tracing::info!("relay {:?} paired", token);
            let other = match role {
                RelayRole::Viewer => a.host,
                RelayRole::Host => a.viewer,
            };
            if let Some(o) = other {
                out.push((
                    o,
                    MuxPacket::RelayBound {
                        token,
                        paired: true,
                    },
                ));
            }
        }
        out
    }

    fn forward_target(&self, from: SocketAddr, n: usize) -> Option<SocketAddr> {
        let mut s = self.state.lock().unwrap();
        let (token, role) = *s.by_addr.get(&from)?;
        let a = s.allocs.get_mut(&token)?;
        let to = match role {
            RelayRole::Viewer => a.host?,
            RelayRole::Host => a.viewer?,
        };
        a.last = Instant::now();
        a.bytes += n as u64;
        Some(to)
    }

    fn expire(&self) {
        let now = Instant::now();
        let mut s = self.state.lock().unwrap();
        let s = &mut *s;
        let mut dead = Vec::new();
        s.allocs.retain(|t, a| {
            let keep = if a.paired() {
                now - a.last < IDLE_TIMEOUT
            } else {
                now - a.created < PAIR_TIMEOUT
            };
            if !keep {
                tracing::debug!("relay {t:?} expired after {} bytes", a.bytes);
                dead.extend(a.viewer);
                dead.extend(a.host);
            }
            keep
        });
        for d in dead {
            s.by_addr.remove(&d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_and_forward() {
        let r = Relay::new(10);
        let t = SessionToken([1; 16]);
        let v: SocketAddr = "1.1.1.1:1000".parse().unwrap();
        let h: SocketAddr = "2.2.2.2:2000".parse().unwrap();
        // Unknown token is ignored.
        assert!(
            r.bind(SessionToken([9; 16]), RelayRole::Viewer, v)
                .is_empty()
        );
        assert!(r.allow(t));
        assert_eq!(
            r.bind(t, RelayRole::Viewer, v),
            vec![(
                v,
                MuxPacket::RelayBound {
                    token: t,
                    paired: false
                }
            )]
        );
        assert_eq!(r.forward_target(v, 10), None);
        let out = r.bind(t, RelayRole::Host, h);
        assert_eq!(out.len(), 2);
        assert_eq!(r.forward_target(v, 10), Some(h));
        assert_eq!(r.forward_target(h, 10), Some(v));
        assert_eq!(r.forward_target("3.3.3.3:1".parse().unwrap(), 10), None);
        assert_eq!(r.stats().paired, 1);
    }

    #[test]
    fn capacity() {
        let r = Relay::new(1);
        assert!(r.allow(SessionToken([1; 16])));
        assert!(!r.allow(SessionToken([2; 16])));
    }
}
