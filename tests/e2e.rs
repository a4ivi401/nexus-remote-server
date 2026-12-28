//! End-to-end: real server + two real clients (test-pattern capture,
//! recording injector) connecting by device ID.

use nexus_capture::{Capturer, TestPattern};
use nexus_codec::EncoderSettings;
use nexus_core::config::BookEntry;
use nexus_core::host::{HostEvent, HostHandle, HostPolicy, TrustedDevice, start_host};
use nexus_core::identity::Identity;
use nexus_core::media::MediaFactory;
use nexus_core::node::Node;
use nexus_core::rendezvous::{RdvClient, RdvConfig, RdvStatus};
use nexus_core::viewer::{
    ConnectError, ConnectParams, PathKind, Route, ViewerCmd, ViewerSession, connect,
};
use nexus_core::wakeup;
use nexus_input::{Injector, Rect};
use nexus_proto::identity::{DeviceId, Fingerprint};
use nexus_proto::p2p::{Input, Permissions};
use nexus_proto::rdv::Caps;
use nexus_server::{Config, Running};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Log = Arc<Mutex<Vec<Input>>>;

struct Recorder(Log);
impl Injector for Recorder {
    fn apply(&mut self, ev: &Input, _: Rect) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(ev.clone());
        Ok(())
    }
}

async fn server(tokens: &[&str]) -> Running {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,quinn=warn")
        .with_test_writer()
        .try_init();
    nexus_server::start(Config {
        rdv_bind: "127.0.0.1:0".parse().unwrap(),
        relay_bind: "127.0.0.1:0".parse().unwrap(),
        tokens: tokens.iter().map(|s| s.to_string()).collect(),
        ..Config::default()
    })
    .await
    .unwrap()
}

fn rdv_cfg(srv: &Running, fp: Option<Fingerprint>, token: Option<&str>) -> RdvConfig {
    RdvConfig {
        server: srv.rdv_addr.to_string(),
        server_fp: fp,
        token: token.map(String::from),
        caps: Caps {
            host: true,
            wol_relay: false,
        },
    }
}

fn node() -> Arc<Node> {
    Arc::new(Node::bind(Arc::new(Identity::generate().unwrap()), 0).unwrap())
}

struct Host {
    node: Arc<Node>,
    handle: HostHandle,
    _rdv: RdvClient,
    id: DeviceId,
    log: Log,
}

async fn host(srv: &Running) -> Host {
    let log: Log = Arc::default();
    let node = node();
    let l = log.clone();
    let media = MediaFactory {
        displays: Arc::new(|| Ok(vec![TestPattern::display()])),
        capturer: Arc::new(|_| Ok(Box::new(TestPattern::new(320, 240, 30)) as Box<dyn Capturer>)),
        injector: Arc::new(move || Ok(Box::new(Recorder(l.clone())) as Box<dyn Injector>)),
        clipboard: nexus_core::clipboard::MemoryClipboard::default().factory(),
        encoder: EncoderSettings {
            max_width: 1920,
            max_height: 1200,
            fps: 30,
            bitrate_kbps: 1000,
        },
    };
    let policy = HostPolicy {
        name: "e2e-host".into(),
        require_consent: true,
        auto_permissions: Permissions::default(),
        audit: None,
    };
    let (handle, mut ev) = start_host(node.clone(), policy, media, true);
    tokio::spawn(async move {
        while let Some(e) = ev.recv().await {
            if let HostEvent::Consent(r) = e {
                r.allow(Permissions::FULL);
            }
        }
    });
    let rdv = RdvClient::start(node.clone(), rdv_cfg(srv, Some(srv.fingerprint), None));
    let id = rdv
        .online(Duration::from_secs(5))
        .await
        .expect("host registers");
    Host {
        node,
        handle,
        _rdv: rdv,
        id,
        log,
    }
}

async fn viewer(srv: &Running) -> (Arc<Node>, RdvClient) {
    let node = node();
    let rdv = RdvClient::start(node.clone(), rdv_cfg(srv, Some(srv.fingerprint), None));
    rdv.online(Duration::from_secs(5))
        .await
        .expect("viewer registers");
    (node, rdv)
}

async fn dial(
    vnode: &Arc<Node>,
    rdv: &RdvClient,
    h: &Host,
    force_relay: bool,
    pinned: Option<Fingerprint>,
) -> Result<ViewerSession, ConnectError> {
    let p = ConnectParams {
        route: Route::Server {
            rdv: rdv.clone(),
            target: h.id,
            force_relay,
        },
        expected: pinned,
        code: h.handle.code().to_string(),
        my_name: "e2e-viewer".into(),
    };
    connect(vnode, p, Arc::new(|| {})).await
}

async fn assert_streams(s: &ViewerSession, h: &Host) {
    for _ in 0..100 {
        if s.frame.lock().unwrap().generation >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        s.frame.lock().unwrap().generation >= 5,
        "video did not flow"
    );
    s.send(ViewerCmd::Input(Input::Key {
        usage: 0x04,
        down: true,
    }));
    for _ in 0..50 {
        if !h.log.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        h.log.lock().unwrap().first(),
        Some(&Input::Key {
            usage: 0x04,
            down: true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_by_id_direct() {
    let srv = server(&[]).await;
    let h = host(&srv).await;
    let (v, rdv) = viewer(&srv).await;
    let s = dial(&v, &rdv, &h, false, None).await.expect("connect");
    assert_eq!(s.path, PathKind::Direct);
    assert_eq!(s.host_key, h.node.identity.public());
    assert_streams(&s, &h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_by_id_relayed() {
    let srv = server(&[]).await;
    let h = host(&srv).await;
    let (v, rdv) = viewer(&srv).await;
    let s = dial(&v, &rdv, &h, true, None).await.expect("connect");
    assert_eq!(s.path, PathKind::Relay);
    assert_eq!(s.remote_addr.port(), srv.relay_addr.port());
    assert_eq!(srv.shared.relay.stats().paired, 1);
    assert_streams(&s, &h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_target() {
    let srv = server(&[]).await;
    let (v, rdv) = viewer(&srv).await;
    let p = ConnectParams {
        route: Route::Server {
            rdv: rdv.clone(),
            target: DeviceId(123_456_789),
            force_relay: false,
        },
        expected: None,
        code: "ABCD1234".into(),
        my_name: "v".into(),
    };
    let r = connect(&v, p, Arc::new(|| {})).await;
    assert!(
        matches!(&r, Err(ConnectError::Server(m)) if m.contains("offline")),
        "{:?}",
        r.err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pinned_key_change_is_refused() {
    let srv = server(&[]).await;
    let h = host(&srv).await;
    let (v, rdv) = viewer(&srv).await;
    let other = Identity::generate().unwrap().fingerprint();
    let r = dial(&v, &rdv, &h, false, Some(other)).await;
    assert!(matches!(r, Err(ConnectError::KeyChanged)), "{:?}", r.err());
    // Correct pin works.
    dial(&v, &rdv, &h, false, Some(h.node.identity.fingerprint()))
        .await
        .expect("pinned connect");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_code_via_server() {
    let srv = server(&[]).await;
    let h = host(&srv).await;
    let (v, rdv) = viewer(&srv).await;
    let p = ConnectParams {
        route: Route::Server {
            rdv: rdv.clone(),
            target: h.id,
            force_relay: true,
        },
        expected: None,
        code: "ZZZZ0000".into(),
        my_name: "v".into(),
    };
    let r = connect(&v, p, Arc::new(|| {})).await;
    assert!(matches!(r, Err(ConnectError::AuthFailed)), "{:?}", r.err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_mode_requires_token() {
    let srv = server(&["s3cret"]).await;
    let n = node();
    let bad = RdvClient::start(n.clone(), rdv_cfg(&srv, Some(srv.fingerprint), None));
    assert!(bad.online(Duration::from_secs(2)).await.is_err());
    assert!(
        matches!(bad.status(), RdvStatus::Error(m) if m.contains("Unauthorized")),
        "{:?}",
        bad.status()
    );
    bad.shutdown();
    let good = RdvClient::start(node(), rdv_cfg(&srv, Some(srv.fingerprint), Some("s3cret")));
    good.online(Duration::from_secs(5))
        .await
        .expect("token accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_pin_mismatch() {
    let srv = server(&[]).await;
    let wrong = Identity::generate().unwrap().fingerprint();
    let c = RdvClient::start(node(), rdv_cfg(&srv, Some(wrong), None));
    assert!(c.online(Duration::from_secs(2)).await.is_err());
    // Trust-on-first-use learns the real key.
    let c = RdvClient::start(node(), rdv_cfg(&srv, None, None));
    c.online(Duration::from_secs(5)).await.unwrap();
    assert!(
        matches!(c.status(), RdvStatus::Online { server_fp, .. } if server_fp == srv.fingerprint)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stable_device_ids() {
    let srv = server(&[]).await;
    let id = Arc::new(Identity::generate().unwrap());
    let n1 = Arc::new(Node::bind(id.clone(), 0).unwrap());
    let a = RdvClient::start(n1, rdv_cfg(&srv, Some(srv.fingerprint), None))
        .online(Duration::from_secs(5))
        .await
        .unwrap();
    let n2 = Arc::new(Node::bind(id, 0).unwrap());
    let b = RdvClient::start(n2, rdv_cfg(&srv, Some(srv.fingerprint), None))
        .online(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(a, b);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wake_by_id_through_a_lan_host() {
    let srv = server(&[]).await;
    // A computer in the target's LAN, reachable only through the server.
    let relay = host(&srv).await;
    let sent: Arc<Mutex<Vec<nexus_proto::wol::MacAddr>>> = Arc::default();
    let s2 = sent.clone();
    relay.handle.set_wake_sender(Arc::new(move |mac, _| {
        s2.lock().unwrap().push(mac);
        Ok(1)
    }));
    let (v, rdv) = viewer(&srv).await;
    relay.handle.set_trusted(vec![TrustedDevice {
        fingerprint: v.identity.fingerprint().to_hex(),
        name: "me".into(),
        added: 0,
        ask_consent: false,
        require_password: false,
        permissions: Permissions {
            view: false,
            control: false,
            clipboard: false,
            files: false,
            wake: true,
        },
    }]);

    let entry = |name: &str, id: u32, fp: Fingerprint, macs: Vec<String>| BookEntry {
        name: name.into(),
        addr: None,
        fingerprint: fp.to_hex(),
        device_id: Some(id),
        macs,
        wake_via: None,
    };
    let relay_entry = entry(
        "lan-pc",
        relay.id.0,
        relay.node.identity.fingerprint(),
        vec![],
    );
    let target = entry(
        "sleeping-nas",
        111_111_111,
        Identity::generate().unwrap().fingerprint(),
        vec!["02:aa:bb:cc:dd:ee".into()],
    );

    let report = wakeup::wake(&v, Some(&rdv), &target, Some(&relay_entry), "me")
        .await
        .unwrap();
    assert!(matches!(report.remote, Some(Ok(()))), "{:?}", report.remote);
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert_eq!(sent.lock().unwrap()[0].to_string(), "02:AA:BB:CC:DD:EE");

    // No MAC known: refuse with a clear error instead of doing nothing.
    let no_mac = entry(
        "x",
        222_222_222,
        Identity::generate().unwrap().fingerprint(),
        vec![],
    );
    assert!(
        wakeup::wake(&v, Some(&rdv), &no_mac, None, "me")
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn presence_tracks_who_is_online() {
    let srv = server(&[]).await;
    let h = host(&srv).await;
    let (_v, rdv) = viewer(&srv).await;
    let ghost = DeviceId(123_456_789);
    let up = rdv.presence(vec![h.id, ghost]).await.unwrap();
    assert_eq!(up, vec![h.id]);

    // The sleeping machine "wakes up": shows as online.
    let target = BookEntry {
        name: "t".into(),
        addr: None,
        fingerprint: h.node.identity.fingerprint().to_hex(),
        device_id: Some(h.id.0),
        macs: vec![],
        wake_via: None,
    };
    assert!(wakeup::wait_online(Some(&rdv), None, &target, Duration::from_secs(5)).await);
    let absent = BookEntry {
        device_id: Some(ghost.0),
        ..target
    };
    assert!(!wakeup::wait_online(Some(&rdv), None, &absent, Duration::from_millis(500)).await);
}

/// The same checks users run with `nexus selftest`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selftest_passes() {
    let srv = server(&["s3cret"]).await;
    let mut names = Vec::new();
    let ok = nexus_core::selftest::run(rdv_cfg(&srv, None, Some("s3cret")), None, |c| {
        assert!(c.result.is_ok(), "{}: {:?}", c.name, c.result);
        names.push(c.name);
    })
    .await;
    assert!(ok);
    assert_eq!(names.len(), 7, "{names:?}");
}
