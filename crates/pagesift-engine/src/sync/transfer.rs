//! 1.5 Loop 同租户跨主机结构化冷启动迁移、异质性防误迁移守卫与验证窗后连续漂移回退。
//!
//! 使用 `pagesift_stat::shrink::{beta_prior, shrink_normal_prior, shrink_normal_mean, james_stein_means}`
//! 与 `pagesift_stat::change::{ShiryaevRoberts, ChangeDetector}`。

use pagesift_api::types::Document;
use pagesift_plan::experience::experience_transfer::host_and_path_shape;
use pagesift_plan::experience::{
    BetaSnapshot, FamilyExperienceTable, FamilyObservation, FamilyStats,
};
use pagesift_plan::render::family;
use pagesift_stat::Delta;
use pagesift_stat::beta::{BetaCounts, Prior};
use pagesift_stat::change::{ChangeDetector, ShiryaevRoberts};
use pagesift_stat::moments::Moments;
use pagesift_stat::shrink::{
    beta_prior, james_stein_means, shrink_normal_mean, shrink_normal_prior,
};
use pagesift_store::{ResourceRecord, ResourceRole};

use super::aux_state::{
    BurstSample, CrossTransferAux, FamilyAuxState, LocalTransferSample, StructuralSignature,
    SyncAuxState,
};

// [策略] 跨主机冷启动捐赠者最小成熟观测样本数
const MIN_DONOR_OBS: u64 = 4;
// [策略] 跨主机迁移最大先验等效样本权重上限，确保本地观测能迅速覆写
const MAX_TRANSFER_PRIOR_WEIGHT: f64 = 2.5;
// [策略] 捐赠者变化幅度组间异质性方差 tau2 上限（超过则拒止迁移该维度）
const MAX_DONOR_MAG_HETEROGENEITY: f64 = 0.25;
// [策略] 捐赠者 HTTP 充足率组间方差上限（超过则拒止迁移该维度）
const MAX_DONOR_HTTP_VAR: f64 = 0.20;
// [策略] 迁移先验初始本地验证步数
const TRANSFER_VALIDATION_STEPS: u8 = 4;
// [策略] 验证窗后连续残差 Shiryaev-Roberts 检测分辨率
const POST_TRANSFER_SR_RESOLUTION: f64 = 0.20;
// [策略] 验证窗后连续残差 CUSUM 检测分辨率
const POST_TRANSFER_CUSUM_RESOLUTION: f64 = 0.35;
// [策略] 残差检测最小方差下界
const POST_TRANSFER_MIN_VAR: f64 = 1e-4;
// [策略] 对齐 ChangeDetector MIN_CHANGE_SAMPLES=5
const POST_TRANSFER_MIN_SAMPLES: u64 = 5;
// [策略] James-Stein 多组收缩最小有效组数
const MIN_JS_DONOR_COHORT: usize = 4;
// [策略] Markdown 代码块密度判定为文档页的阈值
const DOC_PAGE_CODE_FENCE_MIN: usize = 4;
// [策略] 单捐赠者回退收缩权重上限
const SINGLE_PRIOR_WEIGHT_CAP: f64 = 1.6;
// [策略] 归一化均值钳制下界
const PROB_CLAMP_LOW: f64 = 0.05;
// [策略] 归一化均值钳制上界
const PROB_CLAMP_HIGH: f64 = 0.95;

#[derive(Debug, Clone)]
pub(crate) struct PeerFamilyBundle {
    pub stats: FamilyStats,
    pub aux: Option<FamilyAuxState>,
}

/// 从 URL 与拓扑角色推断结构签名（不依赖宿主域名，支持跨主机相似模板迁移）。
pub(crate) fn infer_structural_signature_from_url(
    url: &str,
    role: ResourceRole,
) -> StructuralSignature {
    let path_shape = host_and_path_shape(url)
        .map(|(_, s)| s)
        .unwrap_or_else(|| "/".to_string());
    let low = url.to_ascii_lowercase();
    let page_type = if low.contains("/product/")
        || low.contains("/products/")
        || low.contains("/item/")
        || low.contains("/sku/")
    {
        "product"
    } else if low.contains("/forum/")
        || low.contains("/thread/")
        || low.contains("/topic/")
        || low.contains("/discuss/")
    {
        "forum"
    } else if low.contains("/docs/")
        || low.contains("/doc/")
        || low.contains("/guide/")
        || low.contains("/reference/")
        || low.contains("/api/")
    {
        "documentation"
    } else if low.contains("/blog/")
        || low.contains("/news/")
        || low.contains("/article/")
        || low.contains("/post/")
    {
        "article"
    } else if role == ResourceRole::Pagination
        || low.contains("/category/")
        || low.contains("/collections/")
        || low.contains("/listing/")
    {
        "listing"
    } else {
        "general"
    };
    StructuralSignature {
        path_shape,
        page_type: page_type.to_string(),
        dominant_role: role,
        has_embedded_json: false,
    }
}

/// 结合成功抓捕的文档元数据与 Markdown 信号精化结构签名。
pub(crate) fn update_structural_signature_from_doc(
    sig: &mut StructuralSignature,
    doc: &Document,
    role: ResourceRole,
    has_embedded_json: bool,
) {
    sig.dominant_role = role;
    sig.has_embedded_json = sig.has_embedded_json || has_embedded_json;
    if let Some(ps) = doc.metadata.pagesift.as_ref() {
        for ld in &ps.json_ld {
            if let Some(ty) = ld.get("@type").and_then(|v| v.as_str()) {
                let low = ty.to_ascii_lowercase();
                if low.contains("product") {
                    sig.page_type = "product".to_string();
                    return;
                } else if low.contains("discussion") || low.contains("forumposting") {
                    sig.page_type = "forum".to_string();
                    return;
                } else if low.contains("techarticle") || low.contains("apireference") {
                    sig.page_type = "documentation".to_string();
                    return;
                } else if low.contains("article") || low.contains("blogposting") {
                    sig.page_type = "article".to_string();
                    return;
                } else if low.contains("collectionpage") || low.contains("itemlist") {
                    sig.page_type = "listing".to_string();
                    return;
                } else if low.contains("service") {
                    sig.page_type = "service".to_string();
                    return;
                }
            }
        }
    }
    if sig.page_type == "general"
        && let Some(md) = doc.markdown.as_deref()
        && md.matches("```").count() >= DOC_PAGE_CODE_FENCE_MIN
    {
        sig.page_type = "documentation".to_string();
    }
}

fn cap_beta_prior(p: Prior, max_weight: f64) -> BetaSnapshot {
    let total = (p.alpha + p.beta).max(2.0);
    let mean = (p.alpha / total).clamp(PROB_CLAMP_LOW, PROB_CLAMP_HIGH);
    let eff = (total - 2.0).clamp(0.5, max_weight);
    BetaSnapshot {
        success: mean * eff,
        failure: (1.0 - mean) * eff,
    }
}

fn shrink_rate_guarded(donors: &[BetaSnapshot], max_var: f64) -> Option<BetaSnapshot> {
    if donors.is_empty() {
        return None;
    }
    if donors.len() >= 2 {
        let k = donors.len() as f64;
        let means: Vec<f64> = donors.iter().map(|d| d.mean()).collect();
        let mu = means.iter().sum::<f64>() / k;
        let var = means.iter().map(|m| (m - mu).powi(2)).sum::<f64>() / (k - 1.0);
        if var > max_var {
            return None;
        }
        let counts: Vec<BetaCounts> = donors.iter().copied().map(BetaCounts::from).collect();
        if let Some(p) = beta_prior(&counts) {
            return Some(cap_beta_prior(p, MAX_TRANSFER_PRIOR_WEIGHT));
        }
    }
    let d = donors[0];
    let p = Prior {
        alpha: d.success + 1.0,
        beta: d.failure + 1.0,
    };
    Some(cap_beta_prior(p, SINGLE_PRIOR_WEIGHT_CAP))
}

fn donor_matches_target(
    target_sig: &StructuralSignature,
    target_tenant: Option<&str>,
    allow_browser: bool,
    donor: &PeerFamilyBundle,
) -> bool {
    if donor.stats.total_observations < MIN_DONOR_OBS
        || donor.stats.transfer.rejected
        || donor.stats.transfer.tenant_id.as_deref() != target_tenant
    {
        return false;
    }
    if donor.aux.as_ref().is_some_and(|a| {
        a.transfer_guard
            .as_ref()
            .is_some_and(|g| g.post_transfer_drifted)
    }) {
        return false;
    }
    let donor_sig = donor
        .aux
        .as_ref()
        .and_then(|a| a.structural_sig.as_ref())
        .cloned()
        .unwrap_or_else(|| {
            infer_structural_signature_from_url(&donor.stats.family, target_sig.dominant_role)
        });
    if !allow_browser && donor.stats.http_sufficient.trials() < 2.0 {
        return false;
    }
    let shape_match = target_sig.path_shape != "/" && donor_sig.path_shape == target_sig.path_shape;
    let semantic_match = target_sig.page_type != "general"
        && donor_sig.page_type == target_sig.page_type
        && donor_sig.dominant_role == target_sig.dominant_role;
    shape_match || semantic_match
}

/// 为当前源的冷启动族执行跨主机结构化先验迁移（含租户隔离与异质性守卫）。
pub(crate) fn seed_cross_host_structural_families(
    inventory: &std::collections::BTreeMap<String, ResourceRecord>,
    experience: &FamilyExperienceTable,
    aux_state: &mut SyncAuxState,
    peer_bundles: &[PeerFamilyBundle],
    tenant_id: Option<&str>,
    allow_browser: bool,
) -> Vec<String> {
    let mut seeded_families = Vec::new();
    let mut all_donors: Vec<PeerFamilyBundle> = peer_bundles.to_vec();
    for st in experience.list_families() {
        let aux = aux_state.families.get(&st.family).cloned();
        all_donors.push(PeerFamilyBundle { stats: st, aux });
    }

    let mut seen_fam = std::collections::BTreeSet::new();
    for rec in inventory.values() {
        let fam_name = family(&rec.url);
        if !seen_fam.insert(fam_name.clone()) {
            continue;
        }
        let fam_aux = aux_state.families.entry(fam_name.clone()).or_default();
        let sig = fam_aux
            .structural_sig
            .get_or_insert_with(|| infer_structural_signature_from_url(&rec.url, rec.role))
            .clone();

        if experience.get_family(&fam_name).is_some() {
            continue;
        }

        let matched: Vec<&PeerFamilyBundle> = all_donors
            .iter()
            .filter(|d| {
                d.stats.family != fam_name
                    && donor_matches_target(&sig, tenant_id, allow_browser, d)
            })
            .collect();
        if matched.len() < 2 {
            continue;
        }

        let http_donors: Vec<BetaSnapshot> = matched
            .iter()
            .filter(|d| d.stats.http_sufficient.trials() >= 2.0)
            .map(|d| d.stats.http_sufficient)
            .collect();
        let bg_donors: Vec<BetaSnapshot> = matched
            .iter()
            .filter(|d| d.stats.browser_gain.trials() >= 2.0)
            .map(|d| d.stats.browser_gain)
            .collect();
        let ej_donors: Vec<BetaSnapshot> = matched
            .iter()
            .filter(|d| d.stats.embedded_json.trials() >= 2.0)
            .map(|d| d.stats.embedded_json)
            .collect();
        let br_donors: Vec<BetaSnapshot> = matched
            .iter()
            .filter(|d| d.stats.barrier_rate.trials() >= 2.0)
            .map(|d| d.stats.barrier_rate)
            .collect();

        let http_seed = shrink_rate_guarded(&http_donors, MAX_DONOR_HTTP_VAR);
        let bg_seed = shrink_rate_guarded(&bg_donors, MAX_DONOR_HTTP_VAR);
        let ej_seed = shrink_rate_guarded(&ej_donors, MAX_DONOR_HTTP_VAR);
        let br_seed = shrink_rate_guarded(&br_donors, MAX_DONOR_HTTP_VAR);

        if http_seed.is_none() && bg_seed.is_none() && ej_seed.is_none() {
            continue;
        }

        let lat_moments: Vec<Moments> = matched
            .iter()
            .filter_map(|d| d.aux.as_ref().map(|a| a.latency_moments.to_moments()))
            .filter(|m| m.count() >= 2)
            .collect();
        let mag_moments: Vec<Moments> = matched
            .iter()
            .filter_map(|d| d.aux.as_ref().map(|a| a.change_mag_moments.to_moments()))
            .filter(|m| m.count() >= 2)
            .collect();

        let (seeded_lat_mean, seeded_lat_tau2) =
            if let Some((grand_lat, tau2_lat)) = shrink_normal_prior(&lat_moments) {
                let target_lat = if lat_moments.len() >= MIN_JS_DONOR_COHORT {
                    let shrunk = james_stein_means(&lat_moments);
                    shrunk.iter().sum::<f64>() / shrunk.len().max(1) as f64
                } else {
                    shrink_normal_mean(grand_lat, tau2_lat, &lat_moments[0])
                };
                (Some(target_lat), Some(tau2_lat))
            } else {
                (None, None)
            };

        let (seeded_mag_mean, seeded_mag_tau2) =
            if let Some((grand_mag, tau2_mag)) = shrink_normal_prior(&mag_moments) {
                if tau2_mag > MAX_DONOR_MAG_HETEROGENEITY {
                    (None, Some(tau2_mag))
                } else {
                    let target_mag = if mag_moments.len() >= MIN_JS_DONOR_COHORT {
                        let shrunk = james_stein_means(&mag_moments);
                        shrunk.iter().sum::<f64>() / shrunk.len().max(1) as f64
                    } else {
                        shrink_normal_mean(grand_mag, tau2_mag, &mag_moments[0])
                    };
                    (Some(target_mag), Some(tau2_mag))
                }
            } else {
                (None, None)
            };

        let mut fs = FamilyStats::new(&fam_name);
        if let Some(h) = http_seed {
            fs.transfer.seeded_http_mean = Some(h.mean());
            fs.http_sufficient = h;
        }
        if let Some(b) = bg_seed {
            fs.transfer.seeded_browser_mean = Some(b.mean());
            fs.browser_gain = b;
        }
        if let Some(e) = ej_seed {
            fs.transfer.seeded_ej_mean = Some(e.mean());
            fs.embedded_json = e;
        }
        if let Some(br) = br_seed {
            fs.transfer.seeded_barrier_mean = Some(br.mean());
            fs.barrier_rate = br;
        }
        let desc = format!(
            "cross_host_struct:{}:{}:n={}",
            sig.page_type,
            sig.path_shape,
            matched.len()
        );
        fs.transfer.tenant_id = tenant_id.map(str::to_string);
        fs.transfer.validation_remaining = TRANSFER_VALIDATION_STEPS;
        fs.transfer.donor_description = Some(desc.clone());

        let snap = serde_json::json!({
            "families": [fs],
            "urlRules": []
        });
        if let Ok(bytes) = serde_json::to_vec(&snap)
            && experience.decode_merge_json(&bytes)
        {
            fam_aux.transfer_guard = Some(CrossTransferAux {
                donor_description: desc,
                tenant_id: tenant_id.map(str::to_string),
                seeded_http_mean: http_seed.map(|h| h.mean()),
                seeded_lat_mean,
                seeded_lat_tau2,
                seeded_mag_mean,
                seeded_mag_tau2,
                post_transfer_samples: Vec::new(),
                post_transfer_drifted: false,
                transfer_invalidated_at_ms: None,
                local_samples: Vec::new(),
            });
            seeded_families.push(fam_name);
        }
    }
    seeded_families
}

fn check_residual_drift(residuals: &[f64]) -> bool {
    if residuals.len() < POST_TRANSFER_MIN_SAMPLES as usize {
        return false;
    }
    let mut sr = ShiryaevRoberts::new(POST_TRANSFER_SR_RESOLUTION, Delta::DEFAULT);
    let mut cusum = ChangeDetector::new(POST_TRANSFER_CUSUM_RESOLUTION, Delta::DEFAULT);
    let last_idx = residuals.len() - 1;
    for (i, &r) in residuals.iter().enumerate() {
        let sr_hit = sr
            .push_with_floor(r, POST_TRANSFER_MIN_SAMPLES, POST_TRANSFER_MIN_VAR)
            .is_some();
        let cusum_hit = cusum.push(r).is_some();
        if i == last_idx && (sr_hit || cusum_hit) {
            return true;
        }
    }
    false
}

/// 在验证窗之后继续监测本地观测与迁移先验的残差流，若发生漂移则标记失效并返回 `true` 以便重建干净本地经验表。
pub(crate) fn observe_post_transfer_drift(
    fam_aux: &mut FamilyAuxState,
    sample: BurstSample,
    local_sample: LocalTransferSample,
    is_304: bool,
    obs_time_ms: u64,
) -> bool {
    let Some(ref mut guard) = fam_aux.transfer_guard else {
        return false;
    };
    guard.push_local_sample(local_sample);
    if guard.post_transfer_drifted {
        return false;
    }
    guard.post_transfer_samples.push(sample);

    let mut drifted = false;
    if let Some(seeded_http) = guard.seeded_http_mean {
        let http_res: Vec<f64> = guard
            .local_samples
            .iter()
            .filter_map(|s| {
                s.http_sufficient
                    .map(|ok| f64::from(u8::from(ok)) - seeded_http)
            })
            .collect();
        if check_residual_drift(&http_res) {
            drifted = true;
        }
    }
    if !drifted
        && !is_304
        && let Some(seeded_lat) = guard.seeded_lat_mean
    {
        let lat_res: Vec<f64> = guard
            .post_transfer_samples
            .iter()
            .map(|s| s.log_lat_ms - seeded_lat)
            .collect();
        if check_residual_drift(&lat_res) {
            drifted = true;
        }
    }
    if !drifted && let Some(seeded_mag) = guard.seeded_mag_mean {
        let mag_res: Vec<f64> = guard
            .post_transfer_samples
            .iter()
            .map(|s| s.mag - seeded_mag)
            .collect();
        if check_residual_drift(&mag_res) {
            drifted = true;
        }
    }

    if drifted {
        guard.post_transfer_drifted = true;
        guard.transfer_invalidated_at_ms = Some(obs_time_ms);
    }
    drifted
}

/// 用纯粹本地观测重建指定飘移族的 `FamilyStats`，彻底清除外源先验残余并保留其他族与 URL 规则。
pub(crate) fn rebuild_experience_purging_drifted_family(
    experience: &FamilyExperienceTable,
    drifted_family: &str,
    guard: &CrossTransferAux,
) -> FamilyExperienceTable {
    let mut clean_fs = FamilyStats::new(drifted_family);
    clean_fs.transfer.tenant_id = guard.tenant_id.clone();
    clean_fs.transfer.rejected = true;
    clean_fs.transfer.donor_description = Some(guard.donor_description.clone());
    for s in &guard.local_samples {
        clean_fs.observe(&FamilyObservation {
            observed_at_ms: s.observed_at_ms,
            http_sufficient: s.http_sufficient,
            browser_gain: s.browser_gain,
            conditional_hit: None,
            embedded_json_observed: s.embedded_json,
            substantive_change: s.dt_secs.map(|dt| (dt, s.substantive_changed)),
            yielded_claims_or_links: None,
            encountered_barrier: s.barrier,
            cost_ms: s.cost_ms,
            unreliable_observation: false,
            used_browser: s.used_browser,
            is_304: s.is_304,
            http_cost_ms: s.http_cost_ms,
            browser_cost_ms: s.browser_cost_ms,
            browser_failed: s.browser_failed,
            last_modified_at_ms: None,
            resource_detected_period_secs: None,
        });
    }

    let mut families: Vec<FamilyStats> = experience
        .list_families()
        .into_iter()
        .filter(|f| f.family != drifted_family)
        .collect();
    families.push(clean_fs);
    let url_rules = experience.list_url_rules(None);

    let rebuilt = FamilyExperienceTable::new();
    let snap = serde_json::json!({
        "families": families,
        "urlRules": url_rules
    });
    if let Ok(bytes) = serde_json::to_vec(&snap) {
        let _ = rebuilt.decode_merge_json(&bytes);
    }
    rebuilt
}
