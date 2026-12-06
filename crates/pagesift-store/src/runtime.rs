//! Persistent `2.0 Runtime` (`w*`) tenant-scoped view over `ns::RESOLVE = 15`.

use crate::ns15;
pub use crate::ns15::{CasOutcome, StoreWriteOp};
use crate::{Result, Store};

const RUNTIME_PREFIX: char = 'w';

/// Tenant-scoped persistent handle for 2.0 Runtime (`w*` tags in `ns = 15`).
pub struct RuntimeStore<'a> {
    pub(crate) store: &'a Store,
    pub(crate) tenant: Option<&'a str>,
}

impl<'a> RuntimeStore<'a> {
    pub(crate) fn new(store: &'a Store, tenant: Option<&'a str>) -> Self {
        Self { store, tenant }
    }

    pub fn tenant(&self) -> Option<&str> {
        ns15::normalize_tenant(self.tenant)
    }

    pub fn get_raw(&self, tag: &str, parts: &[&str]) -> Result<Option<Vec<u8>>> {
        ns15::get_raw(self.store, self.tenant, RUNTIME_PREFIX, tag, parts)
    }

    pub fn put_raw(&self, tag: &str, parts: &[&str], payload: &[u8]) -> Result<()> {
        ns15::put_raw(self.store, self.tenant, RUNTIME_PREFIX, tag, parts, payload)
    }

    pub fn delete_key(&self, tag: &str, parts: &[&str]) -> Result<bool> {
        ns15::delete_key(self.store, self.tenant, RUNTIME_PREFIX, tag, parts)
    }

    pub fn list_parts(&self, tag: &str, prefix_parts: &[&str]) -> Result<Vec<Vec<String>>> {
        ns15::list_parts(self.store, self.tenant, RUNTIME_PREFIX, tag, prefix_parts)
    }

    pub fn contains_key(&self, tag: &str, parts: &[&str]) -> Result<bool> {
        ns15::contains_key(self.store, self.tenant, RUNTIME_PREFIX, tag, parts)
    }

    pub fn commit_batch(&self, ops: &[StoreWriteOp]) -> Result<()> {
        ns15::commit_batch(self.store, self.tenant, RUNTIME_PREFIX, ops)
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
            RUNTIME_PREFIX,
            tag,
            seq,
            payload,
            max_keep,
        )
    }

    pub fn cas_put_with_generation(
        &self,
        gen_tag: &str,
        gen_parts: &[&str],
        expected_instance: Option<&str>,
        expected_gen: u64,
        new_instance: &str,
        extra_ops: &[StoreWriteOp],
    ) -> Result<CasOutcome> {
        ns15::cas_put_with_generation(
            self.store,
            self.tenant,
            RUNTIME_PREFIX,
            gen_tag,
            gen_parts,
            expected_instance,
            expected_gen,
            new_instance,
            extra_ops,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ns15::{MAX_PAYLOAD_BYTES, decode_zstd_payload, encode_zstd_payload};
    use crate::{Config, Store};

    #[test]
    fn runtime_prefix_isolation_cas_aba_fence_zstd_gc_immunity_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::new(dir.path());
        cfg.max_bytes = Some(1024);
        cfg.background = false;
        let store = Store::open(cfg).unwrap();
        let rt = store.runtime_for(Some("acct:rt-gamma"));
        assert_eq!(rt.tenant(), Some("acct:rt-gamma"));

        for bad in ["rcon", "mnode", "kcalc"] {
            assert!(rt.put_raw(bad, &["t1"], b"x").is_err());
            assert!(rt.get_raw(bad, &["t1"]).is_err());
            assert!(rt.delete_key(bad, &["t1"]).is_err());
            assert!(rt.list_parts(bad, &[]).is_err());
            assert!(rt.contains_key(bad, &["t1"]).is_err());
        }

        // Ident validation rejects delimiter/control/oversize
        assert!(rt.put_raw("wtsk", &["bad|part"], b"x").is_err());
        assert!(rt.put_raw("wtsk", &["bad\x1fpart"], b"x").is_err());
        assert!(rt.put_raw("wtsk", &[""], b"x").is_err());
        assert!(rt.put_raw("wtsk", &[&"a".repeat(257)], b"x").is_err());

        // Zstd roundtrip
        let raw = b"{\"taskId\":\"t1\",\"state\":\"Waiting\"}".repeat(32);
        let compressed = encode_zstd_payload(&raw).unwrap();
        assert_eq!(decode_zstd_payload(&compressed).unwrap(), raw);
        assert!(encode_zstd_payload(&vec![0u8; MAX_PAYLOAD_BYTES + 1]).is_err());

        // Absent key fails when expected_gen != 0
        assert_eq!(
            rt.cas_put_with_generation("wgen", &["t1"], Some("i1"), 1, "i1", &[])
                .unwrap(),
            CasOutcome::Stale {
                current_instance: None,
                current_generation: None,
            }
        );

        // Initial claim succeeds with gen=1
        assert_eq!(
            rt.cas_put_with_generation(
                "wgen",
                &["t1"],
                None,
                0,
                "inst-1",
                &[StoreWriteOp::Put {
                    tag: "wtsk".into(),
                    parts: vec!["t1".into()],
                    payload: compressed.clone(),
                }],
            )
            .unwrap(),
            CasOutcome::Committed { new_generation: 1 }
        );

        // Same instance renewal succeeds with gen=2
        assert_eq!(
            rt.cas_put_with_generation(
                "wgen",
                &["t1"],
                Some("inst-1"),
                1,
                "inst-1",
                &[StoreWriteOp::Put {
                    tag: "wliv".into(),
                    parts: vec!["t1".into()],
                    payload: b"step-2".to_vec(),
                }],
            )
            .unwrap(),
            CasOutcome::Committed { new_generation: 2 }
        );

        // Takeover by inst-2 succeeds with gen=3
        assert_eq!(
            rt.cas_put_with_generation("wgen", &["t1"], Some("inst-1"), 2, "inst-2", &[])
                .unwrap(),
            CasOutcome::Committed { new_generation: 3 }
        );

        // Old inst-1 attempt with stale gen or ABA instance fails
        assert_eq!(
            rt.cas_put_with_generation("wgen", &["t1"], Some("inst-1"), 2, "inst-1", &[])
                .unwrap(),
            CasOutcome::Stale {
                current_instance: Some("inst-2".into()),
                current_generation: Some(3),
            }
        );
        assert_eq!(
            rt.cas_put_with_generation("wgen", &["t1"], Some("inst-1"), 3, "inst-1", &[])
                .unwrap(),
            CasOutcome::Stale {
                current_instance: Some("inst-2".into()),
                current_generation: Some(3),
            }
        );

        // Write failure atomicity: extra_ops must not commit if fail_writes is on
        store.fail_writes(true);
        assert!(
            rt.cas_put_with_generation(
                "wgen",
                &["t1"],
                Some("inst-2"),
                3,
                "inst-2",
                &[StoreWriteOp::Put {
                    tag: "wliv".into(),
                    parts: vec!["t1".into()],
                    payload: b"step-should-fail".to_vec(),
                }],
            )
            .is_err()
        );
        store.fail_writes(false);
        assert_eq!(
            rt.get_raw("wliv", &["t1"]).unwrap(),
            Some(b"step-2".to_vec())
        );

        // GC immunity + tenant detection + reopen persistence
        store.gc().unwrap();
        let found = store.existing_tenants(&["acct:rt-gamma".into()]).unwrap();
        assert!(found.contains("acct:rt-gamma"));

        drop(store);
        let mut reopen_cfg = Config::new(dir.path());
        reopen_cfg.background = false;
        let reopened = Store::open(reopen_cfg).unwrap();
        let rt2 = reopened.runtime_for(Some("acct:rt-gamma"));
        let stored_blob = rt2.get_raw("wtsk", &["t1"]).unwrap().unwrap();
        assert_eq!(decode_zstd_payload(&stored_blob).unwrap(), raw);
        assert_eq!(
            rt2.cas_put_with_generation("wgen", &["t1"], Some("inst-2"), 3, "inst-2", &[])
                .unwrap(),
            CasOutcome::Committed { new_generation: 4 }
        );
    }
}
