//! Persistent `1.9 Compute` (`k*`) tenant-scoped view over `ns::RESOLVE = 15`.

use crate::ns15;
pub use crate::ns15::StoreWriteOp;
use crate::{Result, Store};

const COMPUTE_PREFIX: char = 'k';

/// Tenant-scoped persistent handle for 1.9 Compute (`k*` tags in `ns = 15`).
pub struct ComputeStore<'a> {
    pub(crate) store: &'a Store,
    pub(crate) tenant: Option<&'a str>,
}

impl<'a> ComputeStore<'a> {
    pub(crate) fn new(store: &'a Store, tenant: Option<&'a str>) -> Self {
        Self { store, tenant }
    }

    pub fn tenant(&self) -> Option<&str> {
        ns15::normalize_tenant(self.tenant)
    }

    pub fn get_raw(&self, tag: &str, parts: &[&str]) -> Result<Option<Vec<u8>>> {
        ns15::get_raw(self.store, self.tenant, COMPUTE_PREFIX, tag, parts)
    }

    pub fn put_raw(&self, tag: &str, parts: &[&str], payload: &[u8]) -> Result<()> {
        ns15::put_raw(self.store, self.tenant, COMPUTE_PREFIX, tag, parts, payload)
    }

    pub fn delete_key(&self, tag: &str, parts: &[&str]) -> Result<bool> {
        ns15::delete_key(self.store, self.tenant, COMPUTE_PREFIX, tag, parts)
    }

    pub fn list_parts(&self, tag: &str, prefix_parts: &[&str]) -> Result<Vec<Vec<String>>> {
        ns15::list_parts(self.store, self.tenant, COMPUTE_PREFIX, tag, prefix_parts)
    }

    pub fn contains_key(&self, tag: &str, parts: &[&str]) -> Result<bool> {
        ns15::contains_key(self.store, self.tenant, COMPUTE_PREFIX, tag, parts)
    }

    pub fn commit_batch(&self, ops: &[StoreWriteOp]) -> Result<()> {
        ns15::commit_batch(self.store, self.tenant, COMPUTE_PREFIX, ops)
    }

    pub fn append_bounded_event(
        &self,
        tag: &str,
        seq: u64,
        payload: &[u8],
        max_keep: usize,
    ) -> Result<()> {
        ns15::append_bounded_event(
            self.store,
            self.tenant,
            COMPUTE_PREFIX,
            tag,
            seq,
            payload,
            max_keep,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Store};

    #[test]
    fn compute_prefix_isolation_batch_events_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Config::new(dir.path())).unwrap();
        let comp = store.compute_for(Some("acct:compute-beta"));
        assert_eq!(comp.tenant(), Some("acct:compute-beta"));

        for bad in ["rcon", "mnode", "wtsk"] {
            assert!(comp.put_raw(bad, &["c1"], b"x").is_err());
            assert!(comp.get_raw(bad, &["c1"]).is_err());
            assert!(comp.delete_key(bad, &["c1"]).is_err());
            assert!(comp.list_parts(bad, &[]).is_err());
            assert!(comp.contains_key(bad, &["c1"]).is_err());
        }

        // Write + batch + delete
        comp.put_raw("kcalc", &["c1"], b"result-1").unwrap();
        comp.commit_batch(&[
            StoreWriteOp::Put {
                tag: "krec".into(),
                parts: vec!["margin".into(), "0001".into()],
                payload: b"v1".to_vec(),
            },
            StoreWriteOp::Put {
                tag: "krec".into(),
                parts: vec!["margin".into(), "0002".into()],
                payload: b"v2".to_vec(),
            },
            StoreWriteOp::Put {
                tag: "kscn".into(),
                parts: vec!["whatif_1".into()],
                payload: b"scenario-1".to_vec(),
            },
        ])
        .unwrap();

        assert_eq!(
            comp.list_parts("krec", &["margin"]).unwrap(),
            vec![
                vec!["margin".to_string(), "0001".to_string()],
                vec!["margin".to_string(), "0002".to_string()],
            ]
        );
        assert!(comp.delete_key("kscn", &["whatif_1"]).unwrap());
        assert!(!comp.contains_key("kscn", &["whatif_1"]).unwrap());

        for seq in 1..=4u64 {
            comp.append_bounded_event("kevt", seq, format!("k-{seq}").as_bytes(), 2)
                .unwrap();
        }
        assert_eq!(
            comp.list_parts("kevt", &[]).unwrap(),
            vec![vec![format!("{:020}", 3)], vec![format!("{:020}", 4)],]
        );

        let found = store
            .existing_tenants(&["acct:compute-beta".into()])
            .unwrap();
        assert!(found.contains("acct:compute-beta"));

        drop(store);
        let reopened = Store::open(Config::new(dir.path())).unwrap();
        let comp2 = reopened.compute_for(Some("acct:compute-beta"));
        assert_eq!(
            comp2.get_raw("kcalc", &["c1"]).unwrap(),
            Some(b"result-1".to_vec())
        );
        assert_eq!(
            comp2.get_raw("krec", &["margin", "0002"]).unwrap(),
            Some(b"v2".to_vec())
        );
    }
}
