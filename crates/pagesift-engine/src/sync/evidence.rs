//! 1.5 Loop 连续证据区分（5 分类）、软 404/撤稿检测、内容/结构差异分离与 `originRoot` 镜像追踪。

use std::collections::{BTreeMap, BTreeSet};

use pagesift_api::types::Document;
use pagesift_graph::{ClaimTransitionKind, DocNode, ProvenanceEdge, RedirectKind, SourceLineage};
use pagesift_store::{DataSourceSpec, ResourceRecord, Store};
use serde::{Deserialize, Serialize};

use super::aux_state::SyncAuxState;

// [策略] 软 404 文本非空白字符坍缩阈值，避开正常长文误报
const SOFT_404_MAX_NONWS_CHARS: usize = 400;
// [策略] 撤稿公告正文非空白字符上限（即使略长于 400 字符仍可识别）
const RETRACTION_NOTICE_MAX_NONWS_CHARS: usize = 1200;
// [策略] 既往有提取声明但本次坍缩为空时的正文上限
const CLAIM_COLLAPSE_MAX_NONWS_CHARS: usize = 800;

/// 内容差异与结构差异分离分类，防止纯模板/结构变化虚高内容变更率。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiffNature {
    #[default]
    Unchanged,
    NoiseOnly,
    StructuralOnly,
    ContentSubstantive,
    Mixed,
}

impl DiffNature {
    pub fn is_content_substantive(self) -> bool {
        matches!(self, Self::ContentSubstantive | Self::Mixed)
    }

    pub fn is_structural_only(self) -> bool {
        matches!(self, Self::StructuralOnly)
    }
}

/// 5 路同步观测证据分类：严格区分暂态不可达、真实撤稿、资源消失与反证冲突。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SyncEvidenceClass {
    #[default]
    Unobserved,
    TemporarilyUnreachable {
        cause: String,
    },
    GenuineRetraction {
        reason: String,
    },
    ResourceDisappeared,
    CounterEvidence {
        conflict_count: usize,
        independent_roots: usize,
    },
}

/// 供下游 Context 与 1.7 Resolve 消费的单资源同步影响事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncImpactEvent {
    pub resource_key: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_root: Option<String>,
    #[serde(default)]
    pub mirror_only: bool,
    pub evidence_class: SyncEvidenceClass,
    pub diff_nature: DiffNature,
    pub observed_at_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subject_keys: Vec<String>,
}

/// 单数据源近期同步影响批次快照（供 M1.3C Resolve 消费）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncImpactBatch {
    pub source_id: String,
    pub events: Vec<SyncImpactEvent>,
}

#[derive(Debug, Clone)]
pub(crate) struct EvidenceClassification {
    pub evidence_class: SyncEvidenceClass,
    pub origin_root: Option<String>,
    pub origin_independent: bool,
    pub mirror_only: bool,
    pub soft_retraction_reason: Option<String>,
}

/// 判别内容变动性质：区分不变、纯噪声、纯结构变化、实质内容变化与混合变化。
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_diff_nature(
    prev_doc_id_present: bool,
    unreliable: bool,
    not_modified_304: bool,
    http_ok: bool,
    capture_sufficient: bool,
    sub_blocks: usize,
    noise_blocks: usize,
    moved_blocks: usize,
    non_confirm_transition: bool,
    embedded_flipped: bool,
    sufficient_flipped: bool,
    text_sig_flipped: bool,
) -> DiffNature {
    if unreliable || !http_ok || !capture_sufficient {
        return DiffNature::Unchanged;
    }
    if not_modified_304 {
        return if sub_blocks > 0 {
            DiffNature::ContentSubstantive
        } else {
            DiffNature::Unchanged
        };
    }
    if !prev_doc_id_present || sub_blocks > 0 || non_confirm_transition {
        if noise_blocks > 0 && (sub_blocks > 0 || non_confirm_transition) {
            return DiffNature::Mixed;
        }
        return DiffNature::ContentSubstantive;
    }
    if embedded_flipped
        || sufficient_flipped
        || moved_blocks > 0
        || (noise_blocks > 0 && text_sig_flipped)
    {
        return DiffNature::StructuralOnly;
    }
    if noise_blocks > 0 {
        return DiffNature::NoiseOnly;
    }
    DiffNature::Unchanged
}

fn canonical_path_is_error_page(
    requested_url: &str,
    canonical_url: Option<&str>,
) -> Option<String> {
    let canon = canonical_url?.trim();
    if canon.is_empty() {
        return None;
    }
    let canon_path = pagesift_net::Url::parse(canon)
        .ok()
        .map(|u| u.path().trim_end_matches('/').to_ascii_lowercase())
        .unwrap_or_else(|| canon.trim_end_matches('/').to_ascii_lowercase());
    let req_path = pagesift_net::Url::parse(requested_url)
        .ok()
        .map(|u| u.path().trim_end_matches('/').to_ascii_lowercase())
        .unwrap_or_else(|| requested_url.trim_end_matches('/').to_ascii_lowercase());
    if canon_path == req_path {
        return None;
    }
    if canon_path.ends_with("/404")
        || canon_path.ends_with("/404.html")
        || canon_path.ends_with("/not-found")
        || canon_path.ends_with("/error")
    {
        return Some(format!("soft_404_canonical:{canon_path}"));
    }
    None
}

/// 检测 HTTP 200 软 404 或明确撤稿公告（需结构坍缩佐证，防止误伤正常正文）。
pub(crate) fn detect_soft_retraction(
    requested_url: &str,
    doc: &Document,
    is_barrier: bool,
    unreliable: bool,
    not_modified_304: bool,
    prev_claim_count: usize,
) -> Option<String> {
    if is_barrier || unreliable || not_modified_304 || doc.metadata.status_code >= 400 {
        // [协议] HTTP 4xx/5xx 非 2xx 成功状态码
        return None;
    }
    let claim_count = doc.graph.as_ref().map_or(0, |g| g.claims.len());
    if let Some(reason) =
        canonical_path_is_error_page(requested_url, doc.metadata.canonical_url.as_deref())
        && claim_count == 0
    {
        return Some(reason);
    }
    let md = doc.markdown.as_deref().unwrap_or_default();
    let md_nonws_chars = md.chars().filter(|c| !c.is_whitespace()).count();
    let title_low = doc
        .metadata
        .title
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let md_low = md.to_ascii_lowercase();

    let strong_retraction_markers = [
        "article has been retracted",
        "retraction notice",
        "this article has been withdrawn",
        "this page has been removed",
        "content has been removed",
    ];
    for marker in strong_retraction_markers {
        if (title_low.contains(marker) || md_low.contains(marker))
            && claim_count == 0
            && (md_nonws_chars < RETRACTION_NOTICE_MAX_NONWS_CHARS || prev_claim_count > 0)
        {
            return Some(format!("retraction_marker:{marker}"));
        }
    }

    let soft_404_markers = [
        "404 not found",
        "page not found",
        "no longer available",
        "page removed",
    ];
    for marker in soft_404_markers {
        if (title_low.contains(marker) || md_low.contains(marker))
            && claim_count == 0
            && (md_nonws_chars < SOFT_404_MAX_NONWS_CHARS
                || (prev_claim_count > 0 && md_nonws_chars < CLAIM_COLLAPSE_MAX_NONWS_CHARS))
        {
            return Some(format!("soft_404:{marker}"));
        }
    }
    None
}

pub(crate) fn resolve_origin_for_observation(
    rec_key: &str,
    doc: &Document,
    lineage_map: &BTreeMap<String, SourceLineage>,
) -> (Option<String>, bool) {
    if let Some(lin) = lineage_map.get(rec_key) {
        return (Some(lin.origin_root_key.clone()), lin.independent);
    }
    if let Some(dup_url) = doc
        .metadata
        .pagesift
        .as_ref()
        .and_then(|p| p.duplicate_of.as_deref())
    {
        let root_key = DocNode::derive_resource_key(None, dup_url);
        if root_key != rec_key {
            return (Some(root_key), false);
        }
    }
    if let Some(slice) = doc.graph.as_ref() {
        for edge in &slice.provenance {
            match edge {
                ProvenanceEdge::CanonicalizesTo {
                    canonical_url,
                    cross_host: false,
                    ..
                } => {
                    let root_key = DocNode::derive_resource_key(None, canonical_url);
                    if root_key != rec_key {
                        return (Some(root_key), false);
                    }
                }
                ProvenanceEdge::Redirect {
                    to_url,
                    redirect_kind: RedirectKind::HttpPermanent,
                    ..
                } => {
                    let root_key = DocNode::derive_resource_key(None, to_url);
                    if root_key != rec_key {
                        return (Some(root_key), false);
                    }
                }
                _ => {}
            }
        }
    }
    (Some(rec_key.to_string()), true)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_observation(
    spec: &DataSourceSpec,
    prev_rec: &ResourceRecord,
    doc: &Document,
    unreliable: bool,
    is_barrier: bool,
    not_modified_304: bool,
    capture_sufficient: bool,
    lineage_map: &BTreeMap<String, SourceLineage>,
) -> EvidenceClassification {
    let rec_key = prev_rec.resource_key.as_str();
    let status_code = doc.metadata.status_code;
    let (origin_root, origin_independent) =
        resolve_origin_for_observation(rec_key, doc, lineage_map);

    if unreliable {
        return EvidenceClassification {
            evidence_class: SyncEvidenceClass::TemporarilyUnreachable {
                cause: "unreliable_capture".to_string(),
            },
            origin_root,
            origin_independent,
            mirror_only: !origin_independent,
            soft_retraction_reason: None,
        };
    }

    if status_code == 410 {
        // [协议] HTTP 410 Gone 永久撤稿状态码
        return EvidenceClassification {
            evidence_class: SyncEvidenceClass::GenuineRetraction {
                reason: "http_410_gone".to_string(),
            },
            origin_root,
            origin_independent,
            mirror_only: false,
            soft_retraction_reason: Some("http_410_gone".to_string()),
        };
    }

    if let Some(reason) = detect_soft_retraction(
        &prev_rec.url,
        doc,
        is_barrier,
        unreliable,
        not_modified_304,
        prev_rec.claim_count,
    ) {
        return EvidenceClassification {
            evidence_class: SyncEvidenceClass::GenuineRetraction {
                reason: reason.clone(),
            },
            origin_root,
            origin_independent,
            mirror_only: false,
            soft_retraction_reason: Some(reason),
        };
    }

    if status_code == 404 {
        // [协议] HTTP 404 Not Found 状态码
        let next_404s = prev_rec.consecutive_404s.saturating_add(1);
        let threshold = spec.freshness.confirm_gone_after_404s.max(1);
        if next_404s >= threshold {
            return EvidenceClassification {
                evidence_class: SyncEvidenceClass::ResourceDisappeared,
                origin_root,
                origin_independent,
                mirror_only: !origin_independent,
                soft_retraction_reason: None,
            };
        }
        return EvidenceClassification {
            evidence_class: SyncEvidenceClass::TemporarilyUnreachable {
                cause: "suspected_gone_404".to_string(),
            },
            origin_root,
            origin_independent,
            mirror_only: !origin_independent,
            soft_retraction_reason: None,
        };
    }

    if is_barrier || status_code >= 400 || !capture_sufficient {
        // [协议] HTTP 4xx/5xx 故障状态码
        let cause = if is_barrier {
            "access_barrier"
        } else if status_code >= 500 {
            // [协议] HTTP 5xx 服务端暂态错误
            "http_5xx"
        } else if !capture_sufficient {
            "capture_insufficient"
        } else {
            "http_4xx"
        };
        return EvidenceClassification {
            evidence_class: SyncEvidenceClass::TemporarilyUnreachable {
                cause: cause.to_string(),
            },
            origin_root,
            origin_independent,
            mirror_only: !origin_independent,
            soft_retraction_reason: None,
        };
    }

    if let Some(slice) = doc.graph.as_ref() {
        let has_counter_transition = slice.claim_transitions.iter().any(|t| {
            matches!(
                t.kind,
                ClaimTransitionKind::Updated | ClaimTransitionKind::Withdrawn
            )
        });
        let conflict_count = slice.conflicts.len();
        let mut distinct_roots: BTreeSet<String> = BTreeSet::new();
        let mut max_variant_roots = 0usize;
        for c in &slice.conflicts {
            let mut var_roots = 0usize;
            for v in &c.variants {
                var_roots = var_roots.saturating_add(v.independent_source_count.max(1));
                for src in &v.sources {
                    let root = lineage_map
                        .get(src)
                        .map(|l| l.origin_root_key.clone())
                        .unwrap_or_else(|| src.clone());
                    distinct_roots.insert(root);
                }
            }
            max_variant_roots = max_variant_roots.max(var_roots);
        }
        let independent_roots = distinct_roots.len().max(max_variant_roots);
        if conflict_count > 0 && independent_roots >= 2 {
            return EvidenceClassification {
                evidence_class: SyncEvidenceClass::CounterEvidence {
                    conflict_count,
                    independent_roots,
                },
                origin_root,
                origin_independent,
                mirror_only: false,
                soft_retraction_reason: None,
            };
        }
        if has_counter_transition && conflict_count > 0 {
            return EvidenceClassification {
                evidence_class: SyncEvidenceClass::CounterEvidence {
                    conflict_count,
                    independent_roots: independent_roots.max(1),
                },
                origin_root,
                origin_independent,
                mirror_only: false,
                soft_retraction_reason: None,
            };
        }
    }

    EvidenceClassification {
        evidence_class: SyncEvidenceClass::Unobserved,
        origin_root,
        origin_independent,
        mirror_only: false,
        soft_retraction_reason: None,
    }
}

/// 读取最近同步周期记录的细粒度影响事件批次（供 M1.3C 1.7 Resolve 使用）。
#[allow(dead_code)]
pub(crate) fn load_recent_sync_impacts(
    store: &Store,
    tenant: Option<&str>,
    source_id: &str,
) -> Vec<SyncImpactEvent> {
    let Ok(Some(bytes)) = store.sync_for(tenant).get_experience_bytes(source_id) else {
        return Vec::new();
    };
    SyncAuxState::decode_from_exp_bytes(&bytes).recent_impacts
}
