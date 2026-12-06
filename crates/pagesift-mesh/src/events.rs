//! Checkpointed, idempotent, out-of-order-safe event propagation (`mevt`, `mchk`) and
//! immediate revocation barrier (`mrev`).

use std::collections::BTreeMap;

use pagesift_store::{MeshStore, StoreWriteOp};
use serde::{Deserialize, Serialize};

use crate::MeshError;
use crate::trust::{RevocationList, TenantContext, record_audit, validate_tenant_context};

/// [协议] 乱序窗口上限 64（对齐 u64 seen_bitmap 位宽 64 bits）。
pub const EVENT_WINDOW_SIZE: u64 = 64;

/// [策略] 单租户有界事件日志保留上限 1024 条。
pub const MAX_MESH_EVENTS: usize = 1024;

/// Revocation payload embedded in `MeshEventKind::Revocation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevocationPayload {
    pub subject_id: String,
    pub reason: String,
}

/// Kind of dependency/knowledge delta propagated over the mesh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MeshEventKind {
    UnitChanged {
        unit_id: String,
        revision_id: String,
    },
    ConclusionStale {
        conclusion_id: String,
        reason: String,
    },
    MatchUnlinked {
        match_id: String,
    },
    BundleAvailable {
        bundle_id: String,
    },
    Revocation(RevocationPayload),
}

/// Idempotent, epoch/sequence-stamped mesh event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshEvent {
    pub event_id: String,
    pub origin_node_id: String,
    pub stream_epoch: u64,
    pub seq: u64,
    pub kind: MeshEventKind,
    pub affected_ids: Vec<String>,
    pub rev_epoch: u64,
    pub timestamp_ms: u64,
}

/// Persistent consumer checkpoint per `(tenant, origin_node_id)` (`mchk\x1f{origin_node_id}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventCheckpoint {
    pub origin_node_id: String,
    pub stream_epoch: u64,
    pub contiguous_seq: u64,
    pub seen_bitmap: u64,
    pub rev_epoch: u64,
    pub buffered: BTreeMap<u64, MeshEvent>,
}

impl EventCheckpoint {
    pub fn load(store: &MeshStore<'_>, origin_node_id: &str) -> Result<Self, MeshError> {
        match store.get_raw("mchk", &[origin_node_id])? {
            Some(raw) => serde_json::from_slice(&raw)
                .map_err(|e| MeshError::Codec(format!("decode EventCheckpoint: {e}"))),
            None => Ok(Self {
                origin_node_id: origin_node_id.to_owned(),
                ..Self::default()
            }),
        }
    }

    pub fn save(&self, store: &MeshStore<'_>) -> Result<(), MeshError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| MeshError::Codec(format!("encode EventCheckpoint: {e}")))?;
        store.put_raw("mchk", &[&self.origin_node_id], &bytes)?;
        Ok(())
    }
}

/// Disposition of a single event inside `consume_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventDisposition {
    Applied(u64),
    DuplicateIgnored(u64),
    BufferedOutOfOrder(u64),
    RevocationBarrierTriggered { subject_id: String, rev_epoch: u64 },
}

/// Summary of consuming a batch of events from `origin_node_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventConsumeReport {
    pub origin_node_id: String,
    pub stream_epoch: u64,
    pub contiguous_seq: u64,
    pub applied_events: Vec<MeshEvent>,
    pub dispositions: Vec<EventDisposition>,
    pub revocation_triggered: bool,
}

fn persist_mesh_event(store: &MeshStore<'_>, event: &MeshEvent) -> Result<(), MeshError> {
    let bytes = serde_json::to_vec(event)
        .map_err(|e| MeshError::Codec(format!("encode MeshEvent: {e}")))?;
    let epoch_str = format!("{:020}", event.stream_epoch);
    let seq_str = format!("{:020}", event.seq);
    store.put_raw(
        "mevt",
        &[&event.origin_node_id, &epoch_str, &seq_str],
        &bytes,
    )?;
    let mut existing = store.list_parts("mevt", &[&event.origin_node_id])?;
    if existing.len() > MAX_MESH_EVENTS {
        existing.sort();
        let prune = existing.len() - MAX_MESH_EVENTS;
        let ops: Vec<StoreWriteOp> = existing[..prune]
            .iter()
            .map(|parts| StoreWriteOp::Delete {
                tag: "mevt".to_owned(),
                parts: parts.clone(),
            })
            .collect();
        store.commit_batch(&ops)?;
    }
    Ok(())
}

/// List persisted events for `origin_node_id` in `(stream_epoch, seq)` order.
pub fn list_events_for_origin(
    store: &MeshStore<'_>,
    origin_node_id: &str,
) -> Result<Vec<MeshEvent>, MeshError> {
    let mut parts_list = store.list_parts("mevt", &[origin_node_id])?;
    parts_list.sort();
    let mut out = Vec::with_capacity(parts_list.len());
    for parts in parts_list {
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        if let Some(raw) = store.get_raw("mevt", &refs)? {
            let ev: MeshEvent = serde_json::from_slice(&raw)
                .map_err(|e| MeshError::Codec(format!("decode MeshEvent: {e}")))?;
            out.push(ev);
        }
    }
    Ok(out)
}

/// Publish an event locally (`mevt`) after checking `mrev` revocation barrier.
pub fn publish_local_event(
    store: &MeshStore<'_>,
    event: MeshEvent,
    auth: &TenantContext,
) -> Result<u64, MeshError> {
    validate_tenant_context(auth)?;
    if event.origin_node_id.trim().is_empty() {
        return Err(MeshError::InvalidInput(
            "event.origin_node_id must be non-empty".into(),
        ));
    }
    let mut revocations = RevocationList::load(store)?;
    if let MeshEventKind::Revocation(ref rev) = event.kind {
        let new_epoch = revocations.revoke(&rev.subject_id, &rev.reason, event.timestamp_ms);
        revocations.save(store)?;
        persist_mesh_event(store, &event)?;
        record_audit(
            store,
            auth,
            "publish_revocation",
            true,
            &format!(
                "subject={} rev_epoch={} (local barrier active; uncontrollable external copies noted)",
                rev.subject_id, new_epoch
            ),
            event.timestamp_ms,
        )?;
        return Ok(new_epoch);
    }

    revocations.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id, &event.origin_node_id])?;
    persist_mesh_event(store, &event)?;
    Ok(event.seq)
}

/// Consume an incoming event batch from `from_node` with idempotent out-of-order windowing
/// and immediate revocation barrier enforcement.
pub fn consume_event_batch(
    store: &MeshStore<'_>,
    from_node: &str,
    batch: Vec<MeshEvent>,
    auth: &TenantContext,
    now_ms: u64,
) -> Result<EventConsumeReport, MeshError> {
    validate_tenant_context(auth)?;
    if from_node.trim().is_empty() {
        return Err(MeshError::InvalidInput(
            "from_node must be non-empty".into(),
        ));
    }
    let mut revocations = RevocationList::load(store)?;
    revocations.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id, from_node])?;

    let mut ckpt = EventCheckpoint::load(store, from_node)?;
    let mut applied_events = Vec::new();
    let mut dispositions = Vec::new();
    let mut revocation_triggered = false;

    for ev in batch {
        if ev.origin_node_id.trim().is_empty() {
            return Err(MeshError::InvalidInput(
                "event.origin_node_id must be non-empty".into(),
            ));
        }
        if let Some(rev_epoch) = revocations.revoked_epoch(&ev.origin_node_id) {
            ckpt.rev_epoch = ckpt.rev_epoch.max(rev_epoch);
            ckpt.save(store)?;
            dispositions.push(EventDisposition::RevocationBarrierTriggered {
                subject_id: ev.origin_node_id.clone(),
                rev_epoch,
            });
            revocation_triggered = true;
            record_audit(
                store,
                auth,
                "revocation_barrier",
                true,
                &format!(
                    "blocked event from revoked origin={} rev_epoch={rev_epoch}; halted remaining batch",
                    ev.origin_node_id
                ),
                now_ms,
            )?;
            break;
        }
        if let MeshEventKind::Revocation(ref rev) = ev.kind {
            // Immediate revocation barrier precedes any remaining queued events.
            let rev_epoch = revocations.revoke(&rev.subject_id, &rev.reason, ev.timestamp_ms);
            revocations.save(store)?;
            ckpt.rev_epoch = ckpt.rev_epoch.max(rev_epoch);
            ckpt.save(store)?;
            dispositions.push(EventDisposition::RevocationBarrierTriggered {
                subject_id: rev.subject_id.clone(),
                rev_epoch,
            });
            revocation_triggered = true;
            record_audit(
                store,
                auth,
                "revocation_barrier",
                true,
                &format!(
                    "revoked subject={} rev_epoch={rev_epoch}; halted remaining batch",
                    rev.subject_id
                ),
                now_ms,
            )?;
            break;
        }

        if ev.stream_epoch < ckpt.stream_epoch || ev.seq == 0 {
            dispositions.push(EventDisposition::DuplicateIgnored(ev.seq));
            continue;
        }
        if ev.stream_epoch > ckpt.stream_epoch {
            ckpt.stream_epoch = ev.stream_epoch;
            ckpt.contiguous_seq = 0;
            ckpt.seen_bitmap = 0;
            ckpt.buffered.clear();
        }

        if ev.seq <= ckpt.contiguous_seq {
            dispositions.push(EventDisposition::DuplicateIgnored(ev.seq));
            continue;
        }

        let offset = ev.seq - ckpt.contiguous_seq;
        if offset > EVENT_WINDOW_SIZE {
            ckpt.save(store)?;
            return Err(MeshError::SequenceGap {
                node_id: from_node.to_owned(),
                expected: ckpt.contiguous_seq + 1,
                actual: ev.seq,
            });
        }

        let bit = 1u64 << (offset - 1);
        if (ckpt.seen_bitmap & bit) != 0 {
            dispositions.push(EventDisposition::DuplicateIgnored(ev.seq));
            continue;
        }

        ckpt.seen_bitmap |= bit;
        ckpt.buffered.insert(ev.seq, ev);

        let mut drained_any = false;
        let mut halted_on_drain = false;
        while (ckpt.seen_bitmap & 1) != 0 {
            let next_seq = ckpt.contiguous_seq + 1;
            if let Some(ready) = ckpt.buffered.remove(&next_seq) {
                if let Some(rev_epoch) = revocations.revoked_epoch(&ready.origin_node_id) {
                    ckpt.rev_epoch = ckpt.rev_epoch.max(rev_epoch);
                    dispositions.push(EventDisposition::RevocationBarrierTriggered {
                        subject_id: ready.origin_node_id.clone(),
                        rev_epoch,
                    });
                    revocation_triggered = true;
                    record_audit(
                        store,
                        auth,
                        "revocation_barrier",
                        true,
                        &format!(
                            "blocked buffered event from revoked origin={} rev_epoch={rev_epoch}; halted remaining batch",
                            ready.origin_node_id
                        ),
                        now_ms,
                    )?;
                    halted_on_drain = true;
                    break;
                }
                persist_mesh_event(store, &ready)?;
                applied_events.push(ready);
                dispositions.push(EventDisposition::Applied(next_seq));
                drained_any = true;
            }
            ckpt.contiguous_seq = next_seq;
            ckpt.seen_bitmap >>= 1;
        }
        if halted_on_drain {
            break;
        }
        if !drained_any {
            dispositions.push(EventDisposition::BufferedOutOfOrder(
                ckpt.buffered
                    .keys()
                    .copied()
                    .max()
                    .unwrap_or(ckpt.contiguous_seq),
            ));
        }
    }

    ckpt.save(store)?;
    Ok(EventConsumeReport {
        origin_node_id: from_node.to_owned(),
        stream_epoch: ckpt.stream_epoch,
        contiguous_seq: ckpt.contiguous_seq,
        applied_events,
        dispositions,
        revocation_triggered,
    })
}
