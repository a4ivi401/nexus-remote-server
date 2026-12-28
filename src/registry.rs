//! Persistent mapping of device keys to numeric IDs.
//!
//! An ID is bound to the key forever: the same key always gets the same ID,
//! and an ID is never reassigned to another key.

use anyhow::Result;
use nexus_proto::identity::{DeviceId, Fingerprint};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

pub struct Registry {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    by_fp: HashMap<String, u32>,
    used: std::collections::HashSet<u32>,
}

impl Registry {
    /// `path = None` keeps everything in memory (tests).
    pub fn open(path: Option<PathBuf>) -> Result<Self> {
        let mut inner = Inner::default();
        if let Some(p) = &path
            && p.exists()
        {
            inner.by_fp = serde_json::from_slice(&std::fs::read(p)?)?;
            inner.used = inner.by_fp.values().copied().collect();
        }
        Ok(Self {
            path,
            inner: Mutex::new(inner),
        })
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().by_fp.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn id_for(&self, fp: &Fingerprint) -> Result<DeviceId> {
        let key = fp.to_hex();
        let mut g = self.inner.lock().unwrap();
        if let Some(id) = g.by_fp.get(&key) {
            return Ok(DeviceId(*id));
        }
        let id = loop {
            use rand::RngExt;
            let c = rand::rng().random_range(DeviceId::MIN..=DeviceId::MAX);
            if !g.used.contains(&c) {
                break c;
            }
        };
        g.by_fp.insert(key, id);
        g.used.insert(id);
        if let Some(p) = &self.path {
            let tmp = p.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec(&g.by_fp)?)?;
            std::fs::rename(tmp, p)?;
        }
        Ok(DeviceId(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_proto::identity::PublicKey;

    #[test]
    fn stable_ids_persist() {
        let dir = std::env::temp_dir().join(format!("nexus-reg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("devices.json");
        let a = PublicKey([1; 32]).fingerprint();
        let b = PublicKey([2; 32]).fingerprint();
        let r = Registry::open(Some(path.clone())).unwrap();
        let ia = r.id_for(&a).unwrap();
        let ib = r.id_for(&b).unwrap();
        assert_ne!(ia, ib);
        assert!(ia.is_valid());
        assert_eq!(r.id_for(&a).unwrap(), ia);
        let r2 = Registry::open(Some(path)).unwrap();
        assert_eq!(r2.id_for(&a).unwrap(), ia);
        assert_eq!(r2.len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
