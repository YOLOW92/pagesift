//! 1.5 Loop 连续变点检测、突发体制切换与旧体制先验失效引擎。
//!
//! 联合使用 `pagesift_stat::bocpd::{GaussianBocpd, BernoulliBocpd}` 与
//! `pagesift_stat::change::{ShiryaevRoberts, ChangeDetector, Shift}`，在无状态跨 Tick
//! 边界通过 `SyncAuxState` 滑窗样本无损水合，实现：
//! - 变化幅度 / 对数速率 / 伯努利突发切换检测；
//! - 突变触发时主动使旧周期规律与陈旧静默曝光失效；
//! - 突发退潮（向下切换或连续静止）检测与恢复；
//! - 延迟分布跳变检测以刷新成本估计。

use pagesift_stat::Delta;
use pagesift_stat::bocpd::{BernoulliBocpd, GaussianBocpd};
use pagesift_stat::change::{ChangeDetector, Shift, ShiryaevRoberts};
use pagesift_stat::poisson::ChangeRate;
use pagesift_store::ResourceRecord;

use super::aux_state::{BurstSample, FamilyAuxState, ResourceAuxState};
use super::evidence::DiffNature;

// [策略] BOCPD 危险率 0.02（约 50 次观测预期 1 次体制切换，对应 Adams & MacKay 典型设定）
const BURST_BOCPD_HAZARD: f64 = 0.02;
// [策略] 连续变化幅度 Shiryaev-Roberts 分辨率 0.15（[0,1] 归一化块/声明变动量级）
const MAG_SR_RESOLUTION: f64 = 0.15;
// [策略] 对数变更速率 Shiryaev-Roberts 分辨率 0.75（约 exp(0.75)≈2.1x 速率跃迁）
const RATE_SR_RESOLUTION: f64 = 0.75;
// [策略] 对数延迟 CUSUM 分辨率 0.45（约 1.57x 延迟跃迁）
const LAT_CUSUM_RESOLUTION: f64 = 0.45;
// [策略] 突发退出所需的最少连续不变观测次数（配合向下变点防止单次偶发未变误退）
const BURST_EXIT_UNCHANGED_MIN: u32 = 6;
// [策略] 体制切换后在滑窗内保留的尾部锚点样本数
const POST_SHIFT_RETAIN_TAIL: usize = 2;
// [策略] 非突发长尾旧静默曝光衰减因子（切换后保留 10% 并按最小周期封顶）
const STALE_EXPOSURE_DECAY: f64 = 0.10;
// [策略] 旧体制失效时保留的最大历史曝光倍数（相对 min_secs）
const STALE_EXPOSURE_MIN_MULT: f64 = 4.0;
// [策略] 突发进入时保留的最大先验变更计数上限
const STALE_CHANGE_COUNT_CAP: u32 = 2;
// [策略] 变点前静默加速权重常数 0.25，避免 ln(0)
const QUIET_LOG_RATE_FLOOR_NUM: f64 = 0.25;
// [策略] Shiryaev-Roberts 小方差防塌缩下界
const SR_MIN_VAR: f64 = 1e-4;
// [策略] 对齐 ChangeDetector MIN_CHANGE_SAMPLES=5，避免小样本方差塌缩误报
const SR_MIN_SAMPLES: u64 = 5;
// [策略] 突发触发后立即判定高灵敏度的最低块变化幅度
const IMMEDIATE_SURPRISE_MAG: f64 = 0.25;
// [策略] 长静默期后首次实质变更判定突发的最小不变连击数
const SURPRISE_MIN_UNCHANGED_STREAK: u32 = 4;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BurstObservationOutcome {
    pub regime_shifted_up: bool,
    pub regime_shifted_down: bool,
    pub latency_shifted: bool,
    pub sample: BurstSample,
}

/// 从实质变化块比例、声明变更比例与差异性质构造归一化连续变更幅度 `mag ∈ [0, 1]`。
pub(crate) fn compute_change_magnitude(
    diff_nature: DiffNature,
    sub_blocks: usize,
    total_blocks: usize,
    transition_count: usize,
    prev_claims: usize,
) -> f64 {
    if !diff_nature.is_content_substantive() {
        return 0.0;
    }
    let block_ratio = (sub_blocks as f64 / total_blocks.max(1) as f64).clamp(0.0, 1.0);
    let claim_ratio = if transition_count > 0 {
        (transition_count as f64 / prev_claims.max(1) as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    block_ratio.max(claim_ratio).clamp(0.0, 1.0)
}

fn sample_log_rate(dt_secs: f64, changed: bool, quiet_streak: u32) -> f64 {
    let dt = dt_secs.max(1.0);
    if changed {
        (1.0 / dt).ln()
    } else {
        let stretch = (quiet_streak.max(1) as f64) * dt;
        (QUIET_LOG_RATE_FLOOR_NUM / stretch.max(1.0)).ln()
    }
}

struct HydratedDetectors {
    mag_bocpd: GaussianBocpd,
    lat_bocpd: GaussianBocpd,
    bern_bocpd: BernoulliBocpd,
    mag_sr: ShiryaevRoberts,
    rate_sr: ShiryaevRoberts,
    lat_cusum: ChangeDetector,
}

impl HydratedDetectors {
    fn from_history(history: &[BurstSample]) -> Self {
        let mut det = Self {
            mag_bocpd: GaussianBocpd::new(BURST_BOCPD_HAZARD, Delta::DEFAULT),
            lat_bocpd: GaussianBocpd::new(BURST_BOCPD_HAZARD, Delta::DEFAULT),
            bern_bocpd: BernoulliBocpd::new(BURST_BOCPD_HAZARD, Delta::DEFAULT),
            mag_sr: ShiryaevRoberts::new(MAG_SR_RESOLUTION, Delta::DEFAULT),
            rate_sr: ShiryaevRoberts::new(RATE_SR_RESOLUTION, Delta::DEFAULT),
            lat_cusum: ChangeDetector::new(LAT_CUSUM_RESOLUTION, Delta::DEFAULT),
        };
        let mut quiet = 0u32;
        for s in history {
            if s.changed {
                quiet = 0;
            } else {
                quiet = quiet.saturating_add(1);
            }
            let lr = sample_log_rate(s.dt_secs, s.changed, quiet);
            let _ = det.mag_bocpd.push(s.mag);
            let _ = det.lat_bocpd.push(s.log_lat_ms);
            let _ = det.bern_bocpd.push(s.changed);
            let _ = det
                .mag_sr
                .push_with_floor(s.mag, SR_MIN_SAMPLES, SR_MIN_VAR);
            let _ = det.rate_sr.push_with_floor(lr, SR_MIN_SAMPLES, SR_MIN_VAR);
            let _ = det.lat_cusum.push(s.log_lat_ms);
        }
        det
    }
}

/// 基于后置体制滑窗样本计算瞬时经验变化率拟合（用于突发期间替代陈旧全周期估计）。
pub(crate) fn post_shift_next_check_secs(samples: &[BurstSample], delta: f64) -> Option<f64> {
    if samples.len() < 2 {
        return None;
    }
    let mut exposure = 0.0_f64;
    let mut changed_intervals = Vec::new();
    let mut since_last = 0.0_f64;
    for s in samples {
        let dt = s.dt_secs.max(1.0);
        exposure += dt;
        since_last += dt;
        if s.changed {
            changed_intervals.push(since_last);
            since_last = 0.0;
        }
    }
    if exposure <= 0.0 {
        return None;
    }
    let k = changed_intervals.len() as f64;
    let cr = ChangeRate {
        shape: 1.0 + k,
        exposure: exposure.max(1.0),
        changed: changed_intervals,
    };
    Some(cr.next_check(delta))
}

/// 使单资源陈旧周期规律与长静默曝光失效，防止旧体制阻滞突发检测。
pub(crate) fn invalidate_stale_resource_regime(rec: &mut ResourceRecord, min_secs: f64) {
    rec.learn.intervals_secs.clear();
    rec.learn.probe_misses = 0;
    rec.learn.early_changes = 0;
    rec.learn.exposure_secs =
        (rec.learn.exposure_secs * STALE_EXPOSURE_DECAY).min(min_secs * STALE_EXPOSURE_MIN_MULT);
    rec.learn.change_count = rec.learn.change_count.min(STALE_CHANGE_COUNT_CAP);
}

/// 对单次权威观测执行双层（资源级 + 族级）变点与突发检测，并按需使旧体制失效。
#[allow(clippy::too_many_arguments)]
pub(crate) fn observe_burst_and_regime(
    fam_aux: &mut FamilyAuxState,
    res_aux: &mut ResourceAuxState,
    rec_mut: Option<&mut ResourceRecord>,
    min_secs: f64,
    obs_time_ms: u64,
    dt_secs: f64,
    diff_nature: DiffNature,
    sub_blocks: usize,
    total_blocks: usize,
    transition_count: usize,
    prev_claims: usize,
    step_cost_ms: f64,
    is_304: bool,
) -> BurstObservationOutcome {
    let changed = diff_nature.is_content_substantive();
    let mag = compute_change_magnitude(
        diff_nature,
        sub_blocks,
        total_blocks,
        transition_count,
        prev_claims,
    );
    let log_lat_ms = step_cost_ms.max(1.0).ln();
    let sample = BurstSample {
        dt_secs: dt_secs.max(1.0),
        mag,
        log_lat_ms,
        changed,
        observed_at_ms: obs_time_ms,
    };

    if !is_304 {
        fam_aux.latency_moments.push(log_lat_ms);
    }
    fam_aux.change_mag_moments.push(mag);

    let prev_fam_unchanged = fam_aux.unchanged_streak;
    let prev_res_unchanged = res_aux.unchanged_streak;
    if changed {
        fam_aux.unchanged_streak = 0;
        res_aux.unchanged_streak = 0;
    } else {
        fam_aux.unchanged_streak = fam_aux.unchanged_streak.saturating_add(1);
        res_aux.unchanged_streak = res_aux.unchanged_streak.saturating_add(1);
    }

    let mut fam_det = HydratedDetectors::from_history(&fam_aux.post_shift_samples);
    let mut res_det = HydratedDetectors::from_history(&res_aux.post_shift_samples);

    let fam_lr = sample_log_rate(sample.dt_secs, changed, fam_aux.unchanged_streak);
    let res_lr = sample_log_rate(sample.dt_secs, changed, res_aux.unchanged_streak);

    let fam_mag_cp = fam_det.mag_bocpd.push(mag) && mag > fam_det.mag_bocpd.current_mean();
    let fam_bern_cp = fam_det.bern_bocpd.push(changed);
    let fam_mag_sr = fam_det
        .mag_sr
        .push_with_floor(mag, SR_MIN_SAMPLES, SR_MIN_VAR);
    let fam_rate_sr = fam_det
        .rate_sr
        .push_with_floor(fam_lr, SR_MIN_SAMPLES, SR_MIN_VAR);

    let res_mag_cp = res_det.mag_bocpd.push(mag) && mag > res_det.mag_bocpd.current_mean();
    let res_bern_cp = res_det.bern_bocpd.push(changed);
    let res_mag_sr = res_det
        .mag_sr
        .push_with_floor(mag, SR_MIN_SAMPLES, SR_MIN_VAR);
    let res_rate_sr = res_det
        .rate_sr
        .push_with_floor(res_lr, SR_MIN_SAMPLES, SR_MIN_VAR);

    let lat_bocpd_hit = !is_304 && fam_det.lat_bocpd.push(log_lat_ms);
    let lat_cusum_hit = !is_304 && fam_det.lat_cusum.push(log_lat_ms).is_some();
    let latency_shifted = lat_bocpd_hit || lat_cusum_hit;
    if latency_shifted {
        fam_aux.latency_shifted_at_ms = Some(obs_time_ms);
        fam_aux.post_shift_latency_ms = Some(step_cost_ms.max(1.0));
    }

    let fam_up = changed
        && (fam_mag_cp
            || matches!(fam_mag_sr, Some(ref c) if c.shift == Shift::Up)
            || matches!(fam_rate_sr, Some(ref c) if c.shift == Shift::Up)
            || (fam_bern_cp && prev_fam_unchanged >= SURPRISE_MIN_UNCHANGED_STREAK)
            || (prev_fam_unchanged >= SURPRISE_MIN_UNCHANGED_STREAK
                && mag >= IMMEDIATE_SURPRISE_MAG));

    let res_up = changed
        && (res_mag_cp
            || matches!(res_mag_sr, Some(ref c) if c.shift == Shift::Up)
            || matches!(res_rate_sr, Some(ref c) if c.shift == Shift::Up)
            || (res_bern_cp && prev_res_unchanged >= SURPRISE_MIN_UNCHANGED_STREAK)
            || (prev_res_unchanged >= SURPRISE_MIN_UNCHANGED_STREAK
                && mag >= IMMEDIATE_SURPRISE_MAG));

    let fam_down = fam_aux.burst_active
        && !changed
        && (matches!(fam_mag_sr, Some(c) if c.shift == Shift::Down)
            || matches!(fam_rate_sr, Some(c) if c.shift == Shift::Down)
            || (fam_aux.unchanged_streak >= BURST_EXIT_UNCHANGED_MIN
                && (fam_bern_cp || fam_det.mag_bocpd.current_mean() < mag + 0.05))); // [策略] 退出突发均值接近 0

    let res_down = res_aux.burst_active
        && !changed
        && (matches!(res_mag_sr, Some(c) if c.shift == Shift::Down)
            || matches!(res_rate_sr, Some(c) if c.shift == Shift::Down)
            || (res_aux.unchanged_streak >= BURST_EXIT_UNCHANGED_MIN
                && (res_bern_cp || res_det.mag_bocpd.current_mean() < mag + 0.05))); // [策略] 单资源退出突发均值接近 0

    fam_aux.push_sample(sample);
    res_aux.push_sample(sample);

    let mut regime_shifted_up = false;
    let mut regime_shifted_down = false;

    if fam_up {
        fam_aux.regime_epoch = fam_aux.regime_epoch.saturating_add(1);
        fam_aux.burst_active = true;
        fam_aux.burst_started_at_ms.get_or_insert(obs_time_ms);
        fam_aux.last_shift_at_ms = Some(obs_time_ms);
        fam_aux.retain_tail(POST_SHIFT_RETAIN_TAIL);
        regime_shifted_up = true;
    } else if fam_down {
        fam_aux.regime_epoch = fam_aux.regime_epoch.saturating_add(1);
        fam_aux.burst_active = false;
        fam_aux.burst_started_at_ms = None;
        fam_aux.last_shift_at_ms = Some(obs_time_ms);
        fam_aux.retain_tail(POST_SHIFT_RETAIN_TAIL);
        regime_shifted_down = true;
    }

    if res_up {
        res_aux.regime_epoch = res_aux.regime_epoch.saturating_add(1);
        res_aux.burst_active = true;
        res_aux.burst_started_at_ms.get_or_insert(obs_time_ms);
        res_aux.last_shift_at_ms = Some(obs_time_ms);
        res_aux.retain_tail(POST_SHIFT_RETAIN_TAIL);
        regime_shifted_up = true;
    } else if res_down {
        res_aux.regime_epoch = res_aux.regime_epoch.saturating_add(1);
        res_aux.burst_active = false;
        res_aux.burst_started_at_ms = None;
        res_aux.last_shift_at_ms = Some(obs_time_ms);
        res_aux.retain_tail(POST_SHIFT_RETAIN_TAIL);
        regime_shifted_down = true;
    }

    if let Some(rec) = rec_mut {
        if res_up || fam_up {
            invalidate_stale_resource_regime(rec, min_secs);
        } else if res_down || fam_down {
            rec.learn.intervals_secs.clear();
        }
    }

    BurstObservationOutcome {
        regime_shifted_up,
        regime_shifted_down,
        latency_shifted,
        sample,
    }
}
