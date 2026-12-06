//! 均值变化检测：双侧 CUSUM（Page–Hinkley 形式）。
//!
//! E. S. Page, "Continuous Inspection Schemes", Biometrika 41, 1954；
//! D. V. Hinkley, Biometrika 58(3), 1971。正态均值从 `μ₀` 移到 `μ₀ ± μ_Δ` 时，
//! 单步对数似然比是 `(μ_Δ/σ²)(x − μ₀ ∓ μ_Δ/2)`；把累计和超过 `ln(1/δ)` 作为报警
//! （Wald SPRT 的门槛，Ann. Math. Statist. 16, 1945），换算到观测尺度就是
//! `h = (σ²/μ_Δ)·ln(1/δ)`。Lorden（Ann. Math. Statist. 42, 1971）证明此门槛下
//! 平均误报间隔不少于 `1/δ`，即每个观测的误报率不超过 `δ`。
//!
//! 与原文的差别：`μ₀`、`σ²` 用当前平稳段的样本估计（[`Moments`]），不是已知值。

use crate::moments::Moments;
use crate::{Delta, Stat};

// [策略] 至少积累 5 个样本（自由度 >= 4）再启动变化点检测，避免小样本方差塌缩误报
const MIN_CHANGE_SAMPLES: u64 = 5;
// [策略] Student-t 预测方差膨胀因子 (n+1)/(n-2) 要求 n >= 3
const MIN_T_INFLATION_SAMPLES: u64 = 3;
// [推导] Shiryaev-Roberts 对数似然比方差分母下界守卫
const MIN_SR_VAR: f64 = 1e-12;
// [推导] 单步对数似然比截断上界，防止单次极端离群点导致 Inf - Inf = NaN
const MAX_LOG_LLR: f64 = 500.0;

/// 变化方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shift {
    Up,
    Down,
}

/// 检测到变化时交出旧段，调用方把它降为新段的先验。
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub shift: Shift,
    pub old: Moments,
}

#[derive(Debug, Clone)]
pub struct ChangeDetector {
    /// 决策需要分辨的均值差 `μ_Δ`（观测单位）。
    resolution: f64,
    delta: Delta,
    segment: Moments,
    up: f64,
    down: f64,
}

impl ChangeDetector {
    pub fn new(resolution: f64, delta: Delta) -> Self {
        assert!(resolution > 0.0, "change resolution must be positive");
        Self {
            resolution,
            delta,
            segment: Moments::default(),
            up: 0.0,
            down: 0.0,
        }
    }

    /// 当前平稳段的累计统计。
    pub fn segment(&self) -> &Moments {
        &self.segment
    }

    fn effective_variance(&self) -> f64 {
        let n = self.segment.count();
        if n < MIN_T_INFLATION_SAMPLES {
            return f64::NAN;
        }
        let var = self.segment.variance();
        let nf = n as f64;
        var * (nf + 1.0) / (nf - 2.0)
    }

    /// 报警门槛 `h = (σ²_eff/μ_Δ)·ln(1/δ)`。
    pub fn threshold(&self) -> f64 {
        self.effective_variance() / self.resolution * (1.0 / self.delta.get()).ln()
    }

    /// 加一个观测；检测到变化时返回旧段并从这个观测开始新段。
    pub fn push(&mut self, x: f64) -> Option<Change> {
        if !x.is_finite() {
            return None;
        }
        let n = self.segment.count();
        let var = self.effective_variance();
        if n >= MIN_CHANGE_SAMPLES && var.is_finite() && var >= 0.0 {
            let mu = self.segment.mean();
            let k = 0.5 * self.resolution;
            self.up = (self.up + x - mu - k).max(0.0);
            self.down = (self.down - (x - mu) - k).max(0.0);
            let h = self.threshold();
            let shift = if self.up > h {
                Some(Shift::Up)
            } else if self.down > h {
                Some(Shift::Down)
            } else {
                None
            };
            if let Some(shift) = shift {
                let old = std::mem::take(&mut self.segment);
                self.up = 0.0;
                self.down = 0.0;
                self.segment.push(x);
                return Some(Change { shift, old });
            }
        }
        self.segment.push(x);
        None
    }

    /// 合并另一个检测器的当前段（例如别的工人上的同一指标）。累计量不可合并，清零重新累计。
    pub fn absorb(&mut self, other: &Self) {
        self.segment.merge(&other.segment);
        self.up = 0.0;
        self.down = 0.0;
    }
}

#[inline]
fn log_one_plus_exp(u: f64) -> f64 {
    if u == f64::NEG_INFINITY {
        0.0
    } else if u == f64::INFINITY {
        f64::INFINITY
    } else {
        u.max(0.0) + (-u.abs()).exp().ln_1p()
    }
}

/// 单步对数空间 Shiryaev–Roberts 更新：`ln R_t = ln(1 + R_{t-1}) + ln Λ_t`。
///
/// 触发报警（`ln R_t > ln(1/δ)`）时重置为 `-∞` 并返回 `(NEG_INFINITY, true)`。
pub fn sr_step(log_r: f64, log_llr: f64, delta: Delta) -> (f64, bool) {
    if !log_llr.is_finite() {
        return (log_r, false);
    }
    let next = log_one_plus_exp(log_r) + log_llr.clamp(-MAX_LOG_LLR, MAX_LOG_LLR);
    let threshold = (1.0 / delta.get()).ln();
    if next > threshold {
        (f64::NEG_INFINITY, true)
    } else {
        (next, false)
    }
}

/// 对数空间 Shiryaev–Roberts 变化点检测器（Pollak 1985 极小极大最优）。
#[derive(Debug, Clone)]
pub struct ShiryaevRoberts {
    resolution: f64,
    delta: Delta,
    segment: Moments,
    log_r_up: f64,
    log_r_down: f64,
}

impl ShiryaevRoberts {
    pub fn new(resolution: f64, delta: Delta) -> Self {
        assert!(
            resolution.is_finite() && resolution > 0.0,
            "change resolution must be positive"
        );
        Self {
            resolution,
            delta,
            segment: Moments::default(),
            log_r_up: f64::NEG_INFINITY,
            log_r_down: f64::NEG_INFINITY,
        }
    }

    pub fn segment(&self) -> &Moments {
        &self.segment
    }

    pub fn log_statistic(&self) -> f64 {
        self.log_r_up.max(self.log_r_down)
    }

    pub fn statistic(&self) -> f64 {
        let l = self.log_statistic();
        if l == f64::NEG_INFINITY { 0.0 } else { l.exp() }
    }

    pub fn threshold_log(&self) -> f64 {
        (1.0 / self.delta.get()).ln()
    }

    pub fn push(&mut self, x: f64) -> Option<Change> {
        self.push_with_floor(x, MIN_CHANGE_SAMPLES, MIN_SR_VAR)
    }

    pub fn push_with_floor(&mut self, x: f64, min_samples: u64, min_var: f64) -> Option<Change> {
        if !x.is_finite() {
            return None;
        }
        let n = self.segment.count();
        if n >= min_samples.max(MIN_T_INFLATION_SAMPLES) {
            let nf = n as f64;
            let raw_var = self.segment.variance();
            let mu = self.segment.mean();
            if raw_var.is_finite() && mu.is_finite() {
                let floor = if min_var.is_finite() && min_var > 0.0 {
                    min_var
                } else {
                    MIN_SR_VAR
                };
                let eff_var = (raw_var * (nf + 1.0) / (nf - 2.0)).max(floor);
                let scale = self.resolution / eff_var;
                let diff = x - mu;
                let llr_up = scale * (diff - 0.5 * self.resolution);
                let llr_down = scale * (-diff - 0.5 * self.resolution);
                if let Some(change) = self.push_llr(llr_up, llr_down) {
                    self.segment.push(x);
                    return Some(change);
                }
            }
        }
        self.segment.push(x);
        None
    }

    pub fn push_llr(&mut self, log_llr_up: f64, log_llr_down: f64) -> Option<Change> {
        let (next_up, hit_up) = sr_step(self.log_r_up, log_llr_up, self.delta);
        let (next_down, hit_down) = sr_step(self.log_r_down, log_llr_down, self.delta);
        let shift = if hit_up && hit_down {
            if log_llr_up >= log_llr_down {
                Some(Shift::Up)
            } else {
                Some(Shift::Down)
            }
        } else if hit_up {
            Some(Shift::Up)
        } else if hit_down {
            Some(Shift::Down)
        } else {
            None
        };
        if let Some(shift) = shift {
            let old = std::mem::take(&mut self.segment);
            self.log_r_up = f64::NEG_INFINITY;
            self.log_r_down = f64::NEG_INFINITY;
            return Some(Change { shift, old });
        }
        self.log_r_up = next_up;
        self.log_r_down = next_down;
        None
    }

    pub fn absorb(&mut self, other: &Self) {
        self.segment.merge(&other.segment);
        self.log_r_up = f64::NEG_INFINITY;
        self.log_r_down = f64::NEG_INFINITY;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;

    #[test]
    fn false_alarm_rate_is_below_delta_and_steps_are_found() {
        let delta = Delta::DEFAULT;
        let mut rng = Rng::seed(21);
        let mut det = ChangeDetector::new(1.0, delta);
        let n = 200_000;
        let alarms = (0..n)
            .filter(|_| det.push(10.0 + rng.normal()).is_some())
            .count();
        assert!((alarms as f64) / (n as f64) < delta.get(), "{alarms}");

        // 阶跃 +1σ：报警方向正确，延迟在几十个观测以内
        let mut det = ChangeDetector::new(1.0, delta);
        (0..2000).for_each(|_| {
            det.push(rng.normal());
        });
        let mut found = None;
        for i in 0..200 {
            if let Some(c) = det.push(1.0 + rng.normal()) {
                found = Some((i, c.shift));
                break;
            }
        }
        let (lag, shift) = found.expect("step not detected");
        assert_eq!(shift, Shift::Up);
        assert!(lag < 60, "{lag}");
    }
}
