//! 1.5 Loop 受控关联触发索引与补充复核调度（严格限定于已登记清单与同源知识图谱，绝不越界探测）。

use std::collections::{BTreeMap, BTreeSet};

use pagesift_api::types::Document;
use pagesift_graph::{CitationEdge, SourceLineage};
use pagesift_plan::experience::experience_transfer::host_and_path_shape;
use pagesift_plan::render::family;
use pagesift_store::{
    DataSourceSpec, GraphStore, ResourceLifecycleState, ResourceRecord, SyncTickStats,
};

use super::aux_state::SyncAuxState;
use super::evidence::SyncEvidenceClass;

// [策略] 单次补充关联触发全局最大扇出数量上限，避免连带风暴耗尽 Tick 预算
const MAX_SUPPLEMENTAL_FANOUT: usize = 16;
// [策略] 同族/同骨架兄弟资源触发上限
const MAX_FAMILY_SIBLINGS: usize = 8;
// [策略] 触发同族/同骨架兄弟资源的最小内容变化幅度阈值
const SIBLING_TRIGGER_MIN_MAG: f64 = 0.25;
// [策略] 实体匹配下拉间隔分母（剩余等待时间的 1/6）
const ENTITY_PULL_DIVISOR: u64 = 6;
// [策略] 事件匹配下拉间隔分母（剩余等待时间的 1/5）
const EVENT_PULL_DIVISOR: u64 = 5;
// [策略] 镜像/反向引文匹配下拉间隔分母（剩余等待时间的 1/4）
const MIRROR_PULL_DIVISOR: u64 = 4;
// [策略] 同族兄弟匹配下拉间隔分母（剩余等待时间的 1/3）
const SIBLING_PULL_DIVISOR: u64 = 3;
// [策略] 初始化关联索引时最多读取的声明条数上界
const INITIAL_CLAIM_SEED_LIMIT: usize = 2048;
// [协议] ISO-8601 日期前缀长度 YYYY-MM-DD
const ISO_DATE_PREFIX_LEN: usize = 10;

#[derive(Debug, Default)]
pub(crate) struct RelatedResourceIndex {
    by_family: BTreeMap<String, BTreeSet<String>>,
    by_shape: BTreeMap<String, BTreeSet<String>>,
    by_subject: BTreeMap<String, BTreeSet<String>>,
    by_event: BTreeMap<String, BTreeSet<String>>,
    by_origin_root: BTreeMap<String, BTreeSet<String>>,
    reverse_citations: BTreeMap<String, BTreeSet<String>>,
    lineage_map: BTreeMap<String, SourceLineage>,
}

impl RelatedResourceIndex {
    pub(crate) fn build(
        inventory: &BTreeMap<String, ResourceRecord>,
        aux: &SyncAuxState,
        graph_store: &GraphStore<'_>,
    ) -> Self {
        let mut idx = Self::default();
        for (rk, rec) in inventory {
            let fam = family(&rec.url);
            idx.by_family.entry(fam).or_default().insert(rk.clone());
            if let Some((_, shape)) = host_and_path_shape(&rec.url)
                && shape != "/"
            {
                idx.by_shape.entry(shape).or_default().insert(rk.clone());
            }
            if let Some(res_aux) = aux.resources.get(rk) {
                for sk in &res_aux.subject_keys {
                    idx.by_subject
                        .entry(sk.clone())
                        .or_default()
                        .insert(rk.clone());
                }
                for ek in &res_aux.event_keys {
                    idx.by_event
                        .entry(ek.clone())
                        .or_default()
                        .insert(rk.clone());
                }
                if let Some(ref root) = res_aux.origin_root {
                    idx.by_origin_root
                        .entry(root.clone())
                        .or_default()
                        .insert(rk.clone());
                }
            }
        }

        if let Ok((lineage_map, citations)) = graph_store.load_lineage_and_citations(None) {
            for (rk, lin) in &lineage_map {
                if inventory.contains_key(rk) {
                    idx.by_origin_root
                        .entry(lin.origin_root_key.clone())
                        .or_default()
                        .insert(rk.clone());
                }
            }
            for edge in citations {
                if inventory.contains_key(&edge.from_resource_key)
                    && inventory.contains_key(&edge.to_resource_key)
                    && edge.from_resource_key != edge.to_resource_key
                {
                    idx.reverse_citations
                        .entry(edge.to_resource_key)
                        .or_default()
                        .insert(edge.from_resource_key);
                }
            }
            idx.lineage_map = lineage_map;
        }

        if let Ok((claims, _, _)) =
            graph_store.list_claims_bounded(None, None, INITIAL_CLAIM_SEED_LIMIT, 0)
        {
            for lc in claims {
                let rk = &lc.claim.resource_key;
                if inventory.contains_key(rk) && lc.status.is_active_or_unverified() {
                    idx.by_subject
                        .entry(lc.claim.subject_key.clone())
                        .or_default()
                        .insert(rk.clone());
                    if let Some(ev) = extract_event_key_from_claim(
                        &lc.claim.normalized_field,
                        &lc.claim.raw_value,
                    ) {
                        idx.by_event.entry(ev).or_default().insert(rk.clone());
                    }
                }
            }
        }

        idx
    }

    pub(crate) fn lineage_map(&self) -> &BTreeMap<String, SourceLineage> {
        &self.lineage_map
    }

    /// 每次成功抓取后增量更新关联索引（仅限清单内资源，同时返回提取出的主体/事件键以便持久化到 `SyncAuxState`）。
    pub(crate) fn update_from_document(
        &mut self,
        rec_key: &str,
        url: &str,
        doc: &Document,
        origin_root: Option<&str>,
    ) -> (Vec<String>, Vec<String>) {
        let fam = family(url);
        self.by_family
            .entry(fam)
            .or_default()
            .insert(rec_key.to_string());
        if let Some((_, shape)) = host_and_path_shape(url)
            && shape != "/"
        {
            self.by_shape
                .entry(shape)
                .or_default()
                .insert(rec_key.to_string());
        }
        if let Some(root) = origin_root {
            self.by_origin_root
                .entry(root.to_string())
                .or_default()
                .insert(rec_key.to_string());
        }

        let mut subjects = BTreeSet::new();
        let mut events = BTreeSet::new();

        if let Some(slice) = doc.graph.as_ref() {
            if !slice.subject_key.key.is_empty() {
                subjects.insert(slice.subject_key.key.clone());
            }
            for c in &slice.claims {
                if !c.subject_key.is_empty() {
                    subjects.insert(c.subject_key.clone());
                }
                if let Some(ev) = extract_event_key_from_claim(&c.normalized_field, &c.raw_value) {
                    events.insert(ev);
                }
            }
            for edge in &slice.citations {
                self.record_citation(edge);
            }
        }

        if let Some(ref pub_time) = doc.metadata.published_time {
            let trimmed = pub_time.trim();
            if !trimmed.is_empty() {
                let date_prefix: String = trimmed.chars().take(ISO_DATE_PREFIX_LEN).collect();
                events.insert(format!("pub:{date_prefix}"));
            }
        }
        if let Some(ps) = doc.metadata.pagesift.as_ref() {
            for ld in &ps.json_ld {
                if let Some(ty) = ld.get("@type").and_then(|v| v.as_str()) {
                    let ty_low = ty.to_ascii_lowercase();
                    if (ty_low.contains("event")
                        || ty_low.contains("newsarticle")
                        || ty_low.contains("incident"))
                        && let Some(name) = ld
                            .get("name")
                            .or_else(|| ld.get("headline"))
                            .and_then(|v| v.as_str())
                    {
                        let norm = name.trim().to_ascii_lowercase();
                        if !norm.is_empty() {
                            events.insert(format!("ld:{norm}"));
                        }
                    }
                }
            }
        }

        for s in &subjects {
            self.by_subject
                .entry(s.clone())
                .or_default()
                .insert(rec_key.to_string());
        }
        for e in &events {
            self.by_event
                .entry(e.clone())
                .or_default()
                .insert(rec_key.to_string());
        }

        (subjects.into_iter().collect(), events.into_iter().collect())
    }

    fn record_citation(&mut self, edge: &CitationEdge) {
        if edge.from_resource_key != edge.to_resource_key {
            self.reverse_citations
                .entry(edge.to_resource_key.clone())
                .or_default()
                .insert(edge.from_resource_key.clone());
        }
    }
}

fn extract_event_key_from_claim(
    normalized_field: &str,
    raw_value: &serde_json::Value,
) -> Option<String> {
    let f = normalized_field.trim().to_ascii_lowercase();
    let is_event_field = matches!(
        f.as_str(),
        "event"
            | "incident"
            | "release"
            | "status"
            | "published_at"
            | "release_version"
            | "version"
    );
    if !is_event_field {
        return None;
    }
    let val_str = match raw_value {
        serde_json::Value::String(s) => s.trim().to_ascii_lowercase(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => return None,
    };
    if val_str.is_empty() {
        return None;
    }
    Some(format!("{f}:{val_str}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TriggerTier {
    EntitySubject = 0,
    EventAnchor = 1,
    MirrorOrCitation = 2,
    FamilySibling = 3, // [策略] 第四优先级同族兄弟触发层级
}

/// 当源文档发生实质变化、撤稿、反证冲突或镜像异常时，受控拉近关联资源的下次检查时间。
#[allow(clippy::too_many_arguments)]
pub(crate) fn trigger_related_supplemental_checks(
    index: &RelatedResourceIndex,
    spec: &DataSourceSpec,
    source_key: &str,
    source_url: &str,
    subject_keys: &[String],
    event_keys: &[String],
    origin_root: Option<&str>,
    origin_independent: bool,
    evidence_class: &SyncEvidenceClass,
    substantive_changed: bool,
    change_mag: f64,
    burst_active: bool,
    obs_time_ms: u64,
    inventory: &mut BTreeMap<String, ResourceRecord>,
    stats: &mut SyncTickStats,
) {
    let severe_evidence = matches!(
        evidence_class,
        SyncEvidenceClass::GenuineRetraction { .. }
            | SyncEvidenceClass::CounterEvidence { .. }
            | SyncEvidenceClass::ResourceDisappeared
    );
    let mirror_outage = !origin_independent
        && matches!(
            evidence_class,
            SyncEvidenceClass::TemporarilyUnreachable { .. }
                | SyncEvidenceClass::ResourceDisappeared
        );
    let has_transitions = matches!(evidence_class, SyncEvidenceClass::CounterEvidence { .. });
    if !substantive_changed && !has_transitions && !severe_evidence && !mirror_outage {
        return;
    }

    // tier -> resource_key
    let mut queued: BTreeMap<String, TriggerTier> = BTreeMap::new();
    let mut record_cand = |rk: &str, tier: TriggerTier| {
        if rk == source_key {
            return;
        }
        queued
            .entry(rk.to_string())
            .and_modify(|existing| {
                if tier < *existing {
                    *existing = tier;
                }
            })
            .or_insert(tier);
    };

    if mirror_outage {
        if let Some(root) = origin_root {
            record_cand(root, TriggerTier::MirrorOrCitation);
        }
    } else {
        for sk in subject_keys {
            if let Some(set) = index.by_subject.get(sk) {
                for rk in set {
                    record_cand(rk, TriggerTier::EntitySubject);
                }
            }
        }
        for ek in event_keys {
            if let Some(set) = index.by_event.get(ek) {
                for rk in set {
                    record_cand(rk, TriggerTier::EventAnchor);
                }
            }
        }
        if let Some(root) = origin_root
            && let Some(set) = index.by_origin_root.get(root)
        {
            for rk in set {
                record_cand(rk, TriggerTier::MirrorOrCitation);
            }
        }
        if let Some(rev) = index.reverse_citations.get(source_key) {
            for rk in rev {
                record_cand(rk, TriggerTier::MirrorOrCitation);
            }
        }
        if (substantive_changed && change_mag >= SIBLING_TRIGGER_MIN_MAG) || burst_active {
            let fam = family(source_url);
            let mut sibling_count = 0usize;
            if let Some(set) = index.by_family.get(&fam) {
                for rk in set {
                    if rk != source_key && sibling_count < MAX_FAMILY_SIBLINGS {
                        record_cand(rk, TriggerTier::FamilySibling);
                        sibling_count += 1;
                    }
                }
            }
            if sibling_count < MAX_FAMILY_SIBLINGS
                && let Some((_, shape)) = host_and_path_shape(source_url)
                && shape != "/"
                && let Some(set) = index.by_shape.get(&shape)
            {
                for rk in set {
                    if rk != source_key && sibling_count < MAX_FAMILY_SIBLINGS {
                        record_cand(rk, TriggerTier::FamilySibling);
                        sibling_count += 1;
                    }
                }
            }
        }
    }

    if queued.is_empty() {
        return;
    }

    // 确定性优先级排序：(tier, -importance_weight, resource_key)
    let mut ranked: Vec<(TriggerTier, f64, String)> = queued
        .into_iter()
        .filter_map(|(rk, tier)| {
            let rec = inventory.get(&rk)?;
            if matches!(
                rec.state,
                ResourceLifecycleState::ConfirmedGone | ResourceLifecycleState::Migrated
            ) {
                return None;
            }
            Some((tier, rec.importance_weight, rk))
        })
        .collect();
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let min_interval_ms = spec.freshness.min_interval_secs.saturating_mul(1000);
    let urgent = matches!(
        evidence_class,
        SyncEvidenceClass::GenuineRetraction { .. } | SyncEvidenceClass::CounterEvidence { .. }
    );

    for (tier, _, rk) in ranked.into_iter().take(MAX_SUPPLEMENTAL_FANOUT) {
        let Some(rec) = inventory.get_mut(&rk) else {
            continue;
        };
        let remaining = rec.next_due_at_ms.saturating_sub(obs_time_ms);
        let delay_ms = if urgent && tier <= TriggerTier::MirrorOrCitation {
            min_interval_ms
        } else {
            let div = match tier {
                TriggerTier::EntitySubject => ENTITY_PULL_DIVISOR,
                TriggerTier::EventAnchor => EVENT_PULL_DIVISOR,
                TriggerTier::MirrorOrCitation => MIRROR_PULL_DIVISOR,
                TriggerTier::FamilySibling => SIBLING_PULL_DIVISOR,
            };
            min_interval_ms.max(remaining / div)
        };
        let pulled = obs_time_ms.saturating_add(delay_ms);
        if pulled < rec.next_due_at_ms {
            rec.next_due_at_ms = pulled;
            stats.co_changed_triggered = stats.co_changed_triggered.saturating_add(1);
        }
    }
}
