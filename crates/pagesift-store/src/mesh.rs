//! Persistent `1.8 Mesh` (`m*`) tenant-scoped view over `ns::RESOLVE = 15`.

use crate::ns15;
pub use crate::ns15::{CasOutcome, StoreWriteOp};
use crate::{Result, Store};

const MESH_PREFIX: char = 'm';

/// Tenant-scoped persistent handle for 1.8 Mesh (`m*` tags in `ns = 15`).
pub struct MeshStore<'a> {
    pub(crate) store: &'a Store,
    pub(crate) tenant: Option<&'a str>,
}

impl<'a> MeshStore<'a> {
    pub(crate) fn new(store: &'a Store, tenant: Option<&'a str>) -> Self {
        Self { store, tenant }
    }

    pub fn tenant(&self) -> Option<&str> {
        ns15::normalize_tenant(self.tenant)
    }

    pub fn get_raw(&self, tag: &str, parts: &[&str]) -> Result<Option<Vec<u8>>> {
        ns15::get_raw(self.store, self.tenant, MESH_PREFIX, tag, parts)
    }

    pub fn put_raw(&self, tag: &str, parts: &[&str], payload: &[u8]) -> Result<()> {
        ns15::put_raw(self.store, self.tenant, MESH_PREFIX, tag, parts, payload)
    }

    pub fn delete_key(&self, tag: &str, parts: &[&str]) -> Result<bool> {
        ns15::delete_key(self.store, self.tenant, MESH_PREFIX, tag, parts)
    }

    pub fn list_parts(&self, tag: &str, prefix_parts: &[&str]) -> Result<Vec<Vec<String>>> {
        ns15::list_parts(self.store, self.tenant, MESH_PREFIX, tag, prefix_parts)
    }

    pub fn contains_key(&self, tag: &str, parts: &[&str]) -> Result<bool> {
        ns15::contains_key(self.store, self.tenant, MESH_PREFIX, tag, parts)
    }

    pub fn commit_batch(&self, ops: &[StoreWriteOp]) -> Result<()> {
        ns15::commit_batch(self.store, self.tenant, MESH_PREFIX, ops)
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
            MESH_PREFIX,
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
            MESH_PREFIX,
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
    use crate::{Config, Store};

    #[test]
    fn mesh_prefix_isolation_tenant_detection_batch_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Config::new(dir.path())).unwrap();
        let mesh = store.mesh_for(Some("acct:mesh-alpha"));
        assert_eq!(mesh.tenant(), Some("acct:mesh-alpha"));
        assert_eq!(store.mesh().tenant(), None);
        assert_eq!(store.mesh_for(Some("")).tenant(), None);

        // Reject non-'m' tags
        for bad in ["rcon", "kcalc", "wtsk", ""] {
            assert!(mesh.put_raw(bad, &["a"], b"x").is_err());
            assert!(mesh.get_raw(bad, &["a"]).is_err());
            assert!(mesh.delete_key(bad, &["a"]).is_err());
            assert!(mesh.list_parts(bad, &[]).is_err());
            assert!(mesh.contains_key(bad, &["a"]).is_err());
        }

        // Atomic batch commit + rollback on validation/write failure
        mesh.commit_batch(&[
            StoreWriteOp::Put {
                tag: "mnode".into(),
                parts: vec!["n1".into()],
                payload: b"node-1".to_vec(),
            },
            StoreWriteOp::Put {
                tag: "mnode".into(),
                parts: vec!["n10".into()],
                payload: b"node-10".to_vec(),
            },
            StoreWriteOp::Put {
                tag: "mnode2".into(),
                parts: vec!["n2".into()],
                payload: b"other-tag".to_vec(),
            },
        ])
        .unwrap();

        assert!(
            mesh.commit_batch(&[
                StoreWriteOp::Put {
                    tag: "mnode".into(),
                    parts: vec!["n_rollback".into()],
                    payload: b"should-not-exist".to_vec(),
                },
                StoreWriteOp::Put {
                    tag: "rcon".into(),
                    parts: vec!["bad".into()],
                    payload: b"bad".to_vec(),
                },
            ])
            .is_err()
        );
        assert!(!mesh.contains_key("mnode", &["n_rollback"]).unwrap());

        // Exact prefix boundary in list_parts
        assert_eq!(
            mesh.list_parts("mnode", &[]).unwrap(),
            vec![vec!["n1".to_string()], vec!["n10".to_string()]]
        );
        assert_eq!(
            mesh.list_parts("mnode", &["n1"]).unwrap(),
            vec![vec!["n1".to_string()]]
        );

        // Bounded event ring pruning
        for seq in 1..=5u64 {
            mesh.append_bounded_event("mevt", seq, format!("ev-{seq}").as_bytes(), 3)
                .unwrap();
        }
        let evs = mesh.list_parts("mevt", &[]).unwrap();
        assert_eq!(
            evs,
            vec![
                vec![format!("{:020}", 3)],
                vec![format!("{:020}", 4)],
                vec![format!("{:020}", 5)],
            ]
        );

        // CAS generation fence
        let c1 = mesh
            .cas_put_with_generation(
                "mchk",
                &["peer1"],
                None,
                0,
                "inst-a",
                &[StoreWriteOp::Put {
                    tag: "mmem".into(),
                    parts: vec!["k1".into()],
                    payload: b"v1".to_vec(),
                }],
            )
            .unwrap();
        assert_eq!(c1, CasOutcome::Committed { new_generation: 1 });

        let stale = mesh
            .cas_put_with_generation("mchk", &["peer1"], Some("inst-b"), 1, "inst-b", &[])
            .unwrap();
        assert_eq!(
            stale,
            CasOutcome::Stale {
                current_instance: Some("inst-a".into()),
                current_generation: Some(1),
            }
        );

        // existing_tenants detects tenant
        let found = store
            .existing_tenants(&["acct:mesh-alpha".into(), "acct:other".into()])
            .unwrap();
        assert!(found.contains("acct:mesh-alpha"));
        assert!(!found.contains("acct:other"));

        // Reopen persistence check
        drop(store);
        let reopened = Store::open(Config::new(dir.path())).unwrap();
        let mesh2 = reopened.mesh_for(Some("acct:mesh-alpha"));
        assert_eq!(
            mesh2.get_raw("mnode", &["n1"]).unwrap(),
            Some(b"node-1".to_vec())
        );
        assert_eq!(
            mesh2.get_raw("mmem", &["k1"]).unwrap(),
            Some(b"v1".to_vec())
        );
        assert_eq!(reopened.mesh().get_raw("mnode", &["n1"]).unwrap(), None);
    }
}
