//! 层级收缩：全局 → 站点 → 路径族，以及只在显著时更新的稳定性规则。
//!
//! 经验贝叶斯（H. Robbins, 1956；B. Efron, C. Morris, JASA 70(350), 1975）：把各组的比例看成来自
//! 共同的 `Beta(μm, (1−μ)m)`，用矩估计求先验：组间方差 `V` 减去平均抽样方差得 `τ²`，
//! 再由 Beta 分布的方差 `μ(1−μ)/(m+1) = τ²` 得 `m = μ(1−μ)/τ² − 1`。

use crate::Delta;
use crate::beta::{BetaCounts, Prior};
use crate::moments::Moments;

// [推导] 向估计总均值收缩的 James-Stein 正部自由度因子 k - 3，至少需要 4 组
const MIN_JS_GROUPS: usize = 4;
// [推导] 向估计总均值收缩消耗 3 个自由度（Efron & Morris 1973）
const JS_DF_OFFSET: usize = 3;
// [推导] 组内抽样方差下界守卫，防止混合零方差组导致精度权重除零
const MIN_SAMPLING_VAR: f64 = 1e-18;
// [推导] James-Stein 标准化离差下界守卫
const MIN_JS_DISPERSION: f64 = 1e-18;

/// 由下层各组的计数估计上层先验。
///
/// - 先验均值 `μ` 取各组比例的**不加权**平均，单个组（站点）对它的影响是 `1/组数`，
///   一个站点刷大量样本也不能把全局拉过去（防投毒）。
/// - `τ² ≤ 0`（组间差异没有超出抽样噪声）时完全合并：强度取全部观测数之和，
///   先验不会比实际看到的数据更强。
/// - 少于两组、或没有任何观测时返回 `None`，调用方退回再上一层或无信息先验。
pub fn beta_prior(groups: &[BetaCounts]) -> Option<Prior> {
    let rates: Vec<(f64, f64)> = groups
        .iter()
        .filter(|g| g.trials() > 0.0)
        .map(|g| (g.rate(), g.trials()))
        .collect();
    if rates.len() < 2 {
        return None;
    }
    let k = rates.len() as f64;
    let mu = rates.iter().map(|(p, _)| p).sum::<f64>() / k;
    let total: f64 = rates.iter().map(|(_, n)| n).sum();
    if mu <= 0.0 || mu >= 1.0 {
        // 所有组都是 0 或都是 1：方差为 0，按完全合并处理
        return Some(Prior::from_mean(
            mu.clamp(f64::EPSILON, 1.0 - f64::EPSILON),
            total,
        ));
    }
    let between = rates.iter().map(|(p, _)| (p - mu).powi(2)).sum::<f64>() / (k - 1.0);
    let sampling = rates.iter().map(|(_, n)| mu * (1.0 - mu) / n).sum::<f64>() / k;
    let tau2 = between - sampling;
    let strength = if tau2 > 0.0 {
        (mu * (1.0 - mu) / tau2 - 1.0).clamp(0.0, total)
    } else {
        total
    };
    // 强度为 0 时先验退化，给它最小的有效形状：与无信息先验同强度
    Some(Prior::from_mean(
        mu,
        strength.max(Prior::UNIFORM.alpha + Prior::UNIFORM.beta),
    ))
}

/// 只在显著时更新：新估计与当前值之差超过 `z(1−δ)·SE` 才算变化。
pub fn significant(current: f64, estimate: f64, std_err: f64, delta: Delta) -> bool {
    (estimate - current).abs() > delta.z() * std_err
}

/// 精度加权步长（R. E. Kalman, J. Basic Engineering 82, 1960）：当前值方差 `p`、新观测方差 `r`，
/// 增益 `K = P/(P+R)`，更新 `x ← x + K(z − x)`、`P ← (1−K)P`。返回 `(x, P)`。
pub fn kalman_step(x: f64, p: f64, z: f64, r: f64) -> (f64, f64) {
    let k = p / (p + r);
    (x + k * (z - x), (1.0 - k) * p)
}

/// DerSimonian–Laird 随机效应经验贝叶斯先验估计（DerSimonian & Laird 1986）。
///
/// 返回 `Some((grand_mean, tau2))`，其中 `tau2 >= 0.0` 为组间异质性方差；
/// 有效组（`count() >= 2` 且均值方差有限）不足 2 组时返回 `None`。
pub fn shrink_normal_prior(groups: &[Moments]) -> Option<(f64, f64)> {
    let mut valid = Vec::with_capacity(groups.len());
    for g in groups {
        let n = g.count();
        let mean = g.mean();
        let var = g.variance();
        if n >= 2 && mean.is_finite() && var.is_finite() && var >= 0.0 {
            valid.push((mean, var / n as f64));
        }
    }
    if valid.len() < 2 {
        return None;
    }
    let k = valid.len() as f64;
    if valid.iter().all(|&(_, v)| v == 0.0) {
        let mu = valid.iter().map(|&(y, _)| y).sum::<f64>() / k;
        let tau2 = valid.iter().map(|&(y, _)| (y - mu) * (y - mu)).sum::<f64>() / (k - 1.0);
        return (mu.is_finite() && tau2.is_finite()).then_some((mu, tau2));
    }

    let mut weights = Vec::with_capacity(valid.len());
    let mut idx_max = 0;
    let mut w_max = -1.0_f64;
    for (idx, &(_, v_raw)) in valid.iter().enumerate() {
        let w = 1.0 / v_raw.max(MIN_SAMPLING_VAR);
        if w > w_max {
            w_max = w;
            idx_max = idx;
        }
        weights.push(w);
    }
    let y_anchor = valid[idx_max].0;
    let mut rem_w = 0.0;
    let mut rem_wy_diff = 0.0;
    for (idx, (&(y, _), &w)) in valid.iter().zip(&weights).enumerate() {
        if idx != idx_max {
            rem_w += w;
            rem_wy_diff += w * (y - y_anchor);
        }
    }
    let sum_w = w_max + rem_w;
    if !(sum_w > 0.0 && sum_w.is_finite()) {
        return None;
    }
    let mu_fe_offset = rem_wy_diff / sum_w;
    let mut q = 0.0;
    let mut rem_cross = 0.0;
    for (idx, (&(y, _), &w)) in valid.iter().zip(&weights).enumerate() {
        let d = if idx == idx_max {
            -mu_fe_offset
        } else {
            rem_cross += w * (rem_w - w).max(0.0);
            (y - y_anchor) - mu_fe_offset
        };
        q += w * d * d;
    }
    // [推导] 恒等式 C = (Σ w_i - Σ w_i^2 / Σ w_i) = (2·w_max·rem_w + Σ_{i≠max} w_i(rem_w - w_i)) / Σ w_i，
    // 剥离最大权重项并以最大权重组均值为锚点，避免混合零方差组（w_max = 1e18）下 f64 尾数相消导致 C 或 μ_FE 失真
    let c = (2.0 * w_max * rem_w + rem_cross) / sum_w;
    let tau2 = if c > 0.0 && c.is_finite() {
        ((q - (k - 1.0)) / c).max(0.0)
    } else {
        0.0
    };

    let mut re_weights = Vec::with_capacity(valid.len());
    let mut idx_max_re = 0;
    let mut w_max_re = -1.0_f64;
    for (idx, &(_, v_raw)) in valid.iter().enumerate() {
        let w = 1.0 / (v_raw + tau2).max(MIN_SAMPLING_VAR);
        if w > w_max_re {
            w_max_re = w;
            idx_max_re = idx;
        }
        re_weights.push(w);
    }
    let y_anchor_re = valid[idx_max_re].0;
    let mut rem_w_re = 0.0;
    let mut rem_wy_diff_re = 0.0;
    for (idx, (&(y, _), &w)) in valid.iter().zip(&re_weights).enumerate() {
        if idx != idx_max_re {
            rem_w_re += w;
            rem_wy_diff_re += w * (y - y_anchor_re);
        }
    }
    let sum_w_re = w_max_re + rem_w_re;
    let mu_dl = y_anchor_re + rem_wy_diff_re / sum_w_re;
    (mu_dl.is_finite() && tau2.is_finite()).then_some((mu_dl, tau2))
}

/// 用 DerSimonian–Laird 估计出的先验 `(prior_mean, tau2)` 收缩单个正态组均值。
pub fn shrink_normal_mean(prior_mean: f64, tau2: f64, group: &Moments) -> f64 {
    let fallback = if prior_mean.is_finite() {
        prior_mean
    } else {
        0.0
    };
    if group.count() == 0 || !group.mean().is_finite() {
        return fallback;
    }
    let var = group.variance();
    if group.count() < 2 || !var.is_finite() || var < 0.0 {
        return group.mean();
    }
    let v = var / group.count() as f64;
    let t2 = if tau2.is_finite() && tau2 > 0.0 {
        tau2
    } else {
        0.0
    };
    let denom = v + t2;
    if denom <= 0.0 {
        return group.mean();
    }
    let w = t2 / denom;
    fallback + w * (group.mean() - fallback)
}

/// 不等方差正部 James–Stein 收缩均值估计（Efron & Morris 1973；Baranchik 1970）。
///
/// 返回与 `groups` 等长的收缩后均值向量；有效组不足 4 组或全零抽样方差时保留各组原始均值。
pub fn james_stein_means(groups: &[Moments]) -> Vec<f64> {
    let mut out: Vec<f64> = groups
        .iter()
        .map(|g| {
            if g.count() > 0 && g.mean().is_finite() {
                g.mean()
            } else {
                0.0
            }
        })
        .collect();

    let mut valid = Vec::with_capacity(groups.len());
    for (idx, g) in groups.iter().enumerate() {
        let n = g.count();
        let mean = g.mean();
        let var = g.variance();
        if n >= 2 && mean.is_finite() && var.is_finite() && var >= 0.0 {
            valid.push((idx, mean, var / n as f64));
        }
    }
    if valid.len() < MIN_JS_GROUPS || valid.iter().all(|&(_, _, v)| v == 0.0) {
        return out;
    }

    let mut inv_vars = Vec::with_capacity(valid.len());
    let mut idx_max = 0;
    let mut inv_v_max = -1.0_f64;
    for (pos, &(_, _, v_raw)) in valid.iter().enumerate() {
        let inv_v = 1.0 / v_raw.max(MIN_SAMPLING_VAR);
        if inv_v > inv_v_max {
            inv_v_max = inv_v;
            idx_max = pos;
        }
        inv_vars.push(inv_v);
    }
    let y_anchor = valid[idx_max].1;
    let mut rem_inv_v = 0.0;
    let mut rem_y_diff = 0.0;
    for (pos, (&(_, y, _), &inv_v)) in valid.iter().zip(&inv_vars).enumerate() {
        if pos != idx_max {
            rem_inv_v += inv_v;
            rem_y_diff += inv_v * (y - y_anchor);
        }
    }
    let sum_inv_v = inv_v_max + rem_inv_v;
    if !(sum_inv_v > 0.0 && sum_inv_v.is_finite()) {
        return out;
    }
    let mu_offset = rem_y_diff / sum_inv_v;
    let mu_hat = y_anchor + mu_offset;
    let mut s = 0.0;
    for (pos, (&(_, y, v_raw), _)) in valid.iter().zip(&inv_vars).enumerate() {
        let d = if pos == idx_max {
            -mu_offset
        } else {
            (y - y_anchor) - mu_offset
        };
        s += d * d / v_raw.max(MIN_SAMPLING_VAR);
    }
    if s.is_nan() || !mu_hat.is_finite() {
        return out;
    }
    let df = (valid.len() - JS_DF_OFFSET) as f64;
    let w_js = if s <= MIN_JS_DISPERSION {
        0.0
    } else if s.is_infinite() {
        1.0
    } else {
        (1.0 - df / s).clamp(0.0, 1.0)
    };
    for &(idx, y, _) in &valid {
        out[idx] = mu_hat + w_js * (y - mu_hat);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;

    #[test]
    fn moment_prior_recovers_the_population_and_resists_one_big_group() {
        let (mu, m) = (0.3, 20.0);
        let mut rng = Rng::seed(4);
        let mut groups: Vec<BetaCounts> = (0..400)
            .map(|_| {
                let p = rng.beta(mu * m, (1.0 - mu) * m);
                let mut c = BetaCounts::default();
                (0..200).for_each(|_| c.observe(rng.uniform() < p));
                c
            })
            .collect();
        let prior = beta_prior(&groups).unwrap();
        let est_mu = prior.alpha / (prior.alpha + prior.beta);
        assert!((est_mu - mu).abs() < 0.01, "{prior:?}");
        assert!((prior.alpha + prior.beta - m).abs() < 4.0, "{prior:?}");
        // 一个组刷了一百万次成功，全局均值只移动约 (1 − μ)/组数
        let mut spam = BetaCounts::default();
        spam.observe_weighted(1e6, 0.0);
        groups.push(spam);
        let p2 = beta_prior(&groups).unwrap();
        let moved = p2.alpha / (p2.alpha + p2.beta) - est_mu;
        assert!(moved < 1.0 / 400.0 + 1e-3, "{moved}");
        // 组间无差异：完全合并
        let same: Vec<BetaCounts> = (0..10)
            .map(|_| BetaCounts {
                success: 50.0,
                failure: 50.0,
            })
            .collect();
        assert_eq!(
            beta_prior(&same).unwrap().alpha + beta_prior(&same).unwrap().beta,
            1000.0
        );
        assert!(!significant(1.0, 1.1, 0.1, Delta::DEFAULT));
        assert!(significant(1.0, 1.2, 0.1, Delta::DEFAULT));
        assert_eq!(kalman_step(0.0, 1.0, 2.0, 1.0), (1.0, 0.5));
    }
}
