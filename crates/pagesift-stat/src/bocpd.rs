//! 有界运行长度窗口的贝叶斯在线变化点检测（BOCPD，Beta–Bernoulli 共轭序列）。
//!
//! R. P. Adams & D. J. C. MacKay, "Bayesian Online Changepoint Detection", arXiv:0710.3742, 2007。
//! 针对二元接地命中率/核验成功率序列，使用常数危险率 `H` 与截断上界 `MAX_RUN = 64` 维护
//! 运行长度后验 `P(r_t | x_{1:t})`；作为 [`crate::change::ChangeDetector`]（Page–Hinkley CUSUM）
//! 在有界二元反馈上的可选对照检测器。

use crate::Delta;
use crate::special::ln_gamma;

// [策略] 截断最大运行长度 64，保证单步更新 O(1) 常数栈开销且覆盖典型在线自适应窗口
const MAX_RUN: usize = 64;
// [策略] 至少积累 8 步稳定观测后才判定新变化点，避免冷启动初期后验未收敛误报
const MIN_MATURE_RUN: usize = 8;
// [推导] 短运行长度（0..=16）累积后验质量衡量最近 16 步内发生体制切换（含伯努利偶发噪声容忍）的后验概率
const SHORT_RUN_HORIZON: usize = 16;
// [策略] 非有限危险率输入回退默认 1/50 = 0.02
const DEFAULT_HAZARD: f64 = 0.02;
// [策略] 危险率钳制范围 [0.001, 0.25]
const MIN_HAZARD: f64 = 0.001;
// [策略] 危险率上界
const MAX_HAZARD: f64 = 0.25;
// [策略] 高斯 NIG 弱先验伪计数，允许新稳态均值快速适应输入量级
const DEFAULT_PRIOR_KAPPA: f64 = 0.01;
// [推导] 构造先验伪计数下界，防止零精度先验退化
const MIN_INIT_KAPPA: f64 = 1e-6;
// [推导] 预测分布精度下界
const MIN_KAPPA: f64 = 1e-12;
// [推导] 预测分布形状参数下界
const MIN_ALPHA: f64 = 1e-6;
// [推导] 预测分布尺度参数下界，避免恒定观测序列下分母为零
const MIN_BETA: f64 = 1e-12;
// [策略] auto_anchor 模式初始尺度相对于首观测幅值的比例（初始标准差约为 |x_0| * 1e-3）
const AUTO_SCALE_REL: f64 = 1e-3;
// [推导] auto_anchor 模式 NIG 尺度参数下界，适配 1e-9 等小尺度流且远高于次正规阈值
const MIN_AUTO_BETA: f64 = 1e-24;
// [推导] ln(1e-9)，对数空间剪除后验概率极低的长尾分支
const PRUNE_LOG_THRESHOLD: f64 = -20.723_265_836_946_41;
// [δ] 报警阈值上界 0.99，避免 δ 极小时阈值不可达
const MAX_SHIFT_THRESHOLD: f64 = 0.99;

/// Beta–Bernoulli 贝叶斯在线变化点检测器。
#[derive(Debug, Clone)]
pub struct BernoulliBocpd {
    hazard: f64,
    prior_alpha: f64,
    prior_beta: f64,
    delta: Delta,
    probs: [f64; MAX_RUN],
    alphas: [f64; MAX_RUN],
    betas: [f64; MAX_RUN],
    active_len: usize,
    steps_since_reset: usize,
}

impl BernoulliBocpd {
    pub fn new(hazard: f64, delta: Delta) -> Self {
        let h = if hazard.is_finite() {
            // [策略] 危险率限制在 [1/1000, 1/4] 之间
            hazard.clamp(0.001, 0.25)
        } else {
            DEFAULT_HAZARD
        };
        let mut probs = [0.0; MAX_RUN];
        probs[0] = 1.0;
        let alphas = [1.0; MAX_RUN];
        let betas = [1.0; MAX_RUN];
        Self {
            hazard: h,
            prior_alpha: 1.0,
            prior_beta: 1.0,
            delta,
            probs,
            alphas,
            betas,
            active_len: 1,
            steps_since_reset: 0,
        }
    }

    /// 输入一次二元观测（`true` = 成功/接地命中，`false` = 失败），返回是否检测到显著体制跳变。
    pub fn push(&mut self, success: bool) -> bool {
        let mut next_probs = [0.0; MAX_RUN];
        let mut next_alphas = [self.prior_alpha; MAX_RUN];
        let mut next_betas = [self.prior_beta; MAX_RUN];

        let mut cp_mass = 0.0;
        let prev_map_run = self.map_run_length();

        let pred_prior = if success {
            self.prior_alpha / (self.prior_alpha + self.prior_beta)
        } else {
            self.prior_beta / (self.prior_alpha + self.prior_beta)
        };

        for r in 0..self.active_len {
            let p_r = self.probs[r];
            // 剪枝非正或次正规（subnormal）极微分支，防止下溢与硬件次正规浮点停顿
            if !(p_r >= f64::MIN_POSITIVE && p_r.is_finite()) {
                continue;
            }
            let a = self.alphas[r].max(f64::MIN_POSITIVE);
            let b = self.betas[r].max(f64::MIN_POSITIVE);
            let denom = a + b;
            if !denom.is_finite() || denom <= 0.0 {
                continue;
            }
            let pred = if success { a / denom } else { b / denom };
            let joint_growth = p_r * pred;

            // Adams & MacKay (2007): changepoint branch evaluates predictive likelihood under fresh prior!
            cp_mass += p_r * pred_prior * self.hazard;
            let next_r = (r + 1).min(MAX_RUN - 1);
            let branch_mass = joint_growth * (1.0 - self.hazard);
            let prev_bucket_mass = next_probs[next_r];
            next_probs[next_r] += branch_mass;
            // 若在截断边界 MAX_RUN - 1 发生合并，保留后验质量占优分支（长稳态运行段）的充分统计量
            if prev_bucket_mass == 0.0 || branch_mass >= prev_bucket_mass {
                next_alphas[next_r] = a + f64::from(u8::from(success));
                next_betas[next_r] = b + f64::from(u8::from(!success));
            }
        }
        next_probs[0] = cp_mass;
        next_alphas[0] = self.prior_alpha + f64::from(u8::from(success));
        next_betas[0] = self.prior_beta + f64::from(u8::from(!success));

        let norm: f64 = next_probs.iter().sum();
        if norm >= f64::MIN_POSITIVE && norm.is_finite() {
            let inv_norm = 1.0 / norm;
            for p in &mut next_probs {
                let scaled = *p * inv_norm;
                *p = if scaled >= f64::MIN_POSITIVE {
                    scaled
                } else {
                    0.0
                };
            }
        } else {
            // 数值下溢恢复：安全重置到初始冷启动先验状态，绝不伪造突变报警
            self.probs = [0.0; MAX_RUN];
            self.probs[0] = 1.0;
            self.alphas = [self.prior_alpha; MAX_RUN];
            self.betas = [self.prior_beta; MAX_RUN];
            self.active_len = 1;
            self.steps_since_reset = 0;
            return false;
        }

        self.probs = next_probs;
        self.alphas = next_alphas;
        self.betas = next_betas;
        self.active_len = (self.active_len + 1).min(MAX_RUN);
        self.steps_since_reset = self.steps_since_reset.saturating_add(1);

        let no_cp_run = self.steps_since_reset.min(MAX_RUN - 1);
        let horizon = SHORT_RUN_HORIZON.min(no_cp_run.saturating_sub(1));
        let recent_shift_mass: f64 = if no_cp_run > 0 {
            self.probs[0..=horizon.min(self.active_len - 1)]
                .iter()
                .sum()
        } else {
            0.0
        };
        // [δ] 当此前存在成熟平稳段（>= MIN_MATURE_RUN）且近期切换后验概率超过 1 - 2δ 时触发重置报警
        let threshold = (1.0 - 2.0 * self.delta.get()).clamp(0.5, 0.99);
        if self.steps_since_reset >= MIN_MATURE_RUN
            && (prev_map_run >= MIN_MATURE_RUN || self.steps_since_reset >= MIN_MATURE_RUN * 2)
            && recent_shift_mass > threshold
        {
            self.reset_to_current(success);
            return true;
        }
        false
    }

    /// 当前最大后验（MAP）运行长度。
    pub fn map_run_length(&self) -> usize {
        let mut best_r = 0;
        // [推导] 概率非负，初始哨兵设为 -1.0 确保第 0 桶恒可成为候选
        let mut best_p = -1.0;
        for r in 0..self.active_len {
            if self.probs[r] > best_p {
                best_p = self.probs[r];
                best_r = r;
            }
        }
        best_r
    }

    fn reset_to_current(&mut self, success: bool) {
        self.probs = [0.0; MAX_RUN];
        self.probs[1] = 1.0;
        self.alphas = [self.prior_alpha; MAX_RUN];
        self.betas = [self.prior_beta; MAX_RUN];
        self.alphas[1] = self.prior_alpha + f64::from(u8::from(success));
        self.betas[1] = self.prior_beta + f64::from(u8::from(!success));
        self.active_len = 2;
        self.steps_since_reset = 1;
    }
}

#[inline]
fn log_add_exp(a: f64, b: f64) -> f64 {
    if a == f64::NEG_INFINITY {
        return b;
    }
    if b == f64::NEG_INFINITY {
        return a;
    }
    let m = a.max(b);
    m + (-(a - b).abs()).exp().ln_1p()
}

#[inline]
fn auto_prior_beta(x: f64) -> f64 {
    let s = x.abs() * AUTO_SCALE_REL;
    (s * s).clamp(MIN_AUTO_BETA, 1.0)
}

#[inline]
fn student_t_log_pdf(x: f64, mu: f64, kappa: f64, alpha: f64, beta: f64) -> f64 {
    let k = kappa.max(MIN_KAPPA);
    let a = alpha.max(MIN_ALPHA);
    let b = beta.max(MIN_AUTO_BETA);
    let scale_sq = b * (k + 1.0) / k;
    let diff = x - mu;
    let quad = (diff * diff) / (2.0 * scale_sq);
    ln_gamma(a + 0.5)
        - ln_gamma(a)
        - 0.5 * (std::f64::consts::TAU * scale_sq).ln()
        - (a + 0.5) * quad.ln_1p()
}

#[inline]
fn nig_update(mu: f64, kappa: f64, alpha: f64, beta: f64, x: f64) -> (f64, f64, f64, f64) {
    let k_next = kappa + 1.0;
    let diff = x - mu;
    let mu_next = mu + diff / k_next;
    let alpha_next = alpha + 0.5;
    let beta_next = (beta + 0.5 * kappa * diff * diff / k_next).max(MIN_AUTO_BETA);
    (mu_next, k_next, alpha_next, beta_next)
}

/// 连续实值流的正态-逆伽马（NIG）共轭贝叶斯在线变化点检测器（对数空间，Student-t 预测分布）。
#[derive(Debug, Clone)]
pub struct GaussianBocpd {
    hazard: f64,
    delta: Delta,
    prior_mu: f64,
    prior_kappa: f64,
    prior_alpha: f64,
    prior_beta: f64,
    auto_anchor: bool,
    anchored: bool,
    warmup_mean: f64,
    warmup_m2: f64,
    log_probs: [f64; MAX_RUN],
    mus: [f64; MAX_RUN],
    kappas: [f64; MAX_RUN],
    alphas: [f64; MAX_RUN],
    betas: [f64; MAX_RUN],
    active_len: usize,
    steps_since_reset: usize,
}

impl GaussianBocpd {
    pub fn new(hazard: f64, delta: Delta) -> Self {
        let mut s = Self::with_prior(hazard, delta, 0.0, DEFAULT_PRIOR_KAPPA, 1.0, 1.0);
        s.auto_anchor = true;
        s.anchored = false;
        s
    }

    pub fn with_prior(
        hazard: f64,
        delta: Delta,
        mu0: f64,
        kappa0: f64,
        alpha0: f64,
        beta0: f64,
    ) -> Self {
        let h = if hazard.is_finite() {
            hazard.clamp(MIN_HAZARD, MAX_HAZARD)
        } else {
            DEFAULT_HAZARD
        };
        let prior_mu = if mu0.is_finite() { mu0 } else { 0.0 };
        let prior_kappa = if kappa0.is_finite() {
            kappa0.max(MIN_INIT_KAPPA)
        } else {
            DEFAULT_PRIOR_KAPPA
        };
        let prior_alpha = if alpha0.is_finite() {
            alpha0.max(0.5)
        } else {
            1.0
        };
        let prior_beta = if beta0.is_finite() {
            beta0.max(MIN_BETA)
        } else {
            1.0
        };
        let mut log_probs = [f64::NEG_INFINITY; MAX_RUN];
        log_probs[0] = 0.0;
        Self {
            hazard: h,
            delta,
            prior_mu,
            prior_kappa,
            prior_alpha,
            prior_beta,
            auto_anchor: false,
            anchored: true,
            warmup_mean: 0.0,
            warmup_m2: 0.0,
            log_probs,
            mus: [prior_mu; MAX_RUN],
            kappas: [prior_kappa; MAX_RUN],
            alphas: [prior_alpha; MAX_RUN],
            betas: [prior_beta; MAX_RUN],
            active_len: 1,
            steps_since_reset: 0,
        }
    }

    pub fn reset(&mut self) {
        self.log_probs = [f64::NEG_INFINITY; MAX_RUN];
        self.log_probs[0] = 0.0;
        if self.auto_anchor {
            self.anchored = false;
            self.prior_mu = 0.0;
            self.prior_beta = 1.0;
            self.warmup_mean = 0.0;
            self.warmup_m2 = 0.0;
        }
        self.mus = [self.prior_mu; MAX_RUN];
        self.kappas = [self.prior_kappa; MAX_RUN];
        self.alphas = [self.prior_alpha; MAX_RUN];
        self.betas = [self.prior_beta; MAX_RUN];
        self.active_len = 1;
        self.steps_since_reset = 0;
    }

    pub fn push(&mut self, x: f64) -> bool {
        if !x.is_finite() {
            return false;
        }
        if self.auto_anchor {
            if !self.anchored {
                let beta0 = auto_prior_beta(x);
                self.prior_mu = x;
                self.prior_beta = beta0;
                self.warmup_mean = x;
                self.warmup_m2 = 0.0;
                self.mus[0] = x;
                self.betas[0] = beta0;
                self.anchored = true;
            } else if self.steps_since_reset > 0 && self.steps_since_reset < MIN_MATURE_RUN {
                // [推导] 冷启动预热窗内用 Welford 样本方差适配观测噪声尺度，避免小先验 β 导致高方差平稳流误报
                let count = (self.steps_since_reset + 1) as f64;
                let delta = x - self.warmup_mean;
                self.warmup_mean += delta / count;
                self.warmup_m2 += delta * (x - self.warmup_mean);
                let s2 = self.warmup_m2 / self.steps_since_reset as f64;
                if s2.is_finite() && s2 > self.prior_beta {
                    self.prior_beta = s2;
                    for b in &mut self.betas[..self.active_len] {
                        if *b < s2 {
                            *b = s2;
                        }
                    }
                }
            }
        }

        let prev_map_run = self.map_run_length();
        let log_h = self.hazard.ln();
        let log_1mh = (1.0 - self.hazard).ln();
        let log_pred_prior = student_t_log_pdf(
            x,
            self.prior_mu,
            self.prior_kappa,
            self.prior_alpha,
            self.prior_beta,
        );

        let mut next_log_probs = [f64::NEG_INFINITY; MAX_RUN];
        let mut next_mus = [self.prior_mu; MAX_RUN];
        let mut next_kappas = [self.prior_kappa; MAX_RUN];
        let mut next_alphas = [self.prior_alpha; MAX_RUN];
        let mut next_betas = [self.prior_beta; MAX_RUN];
        let mut cp_log_mass = f64::NEG_INFINITY;

        for r in 0..self.active_len {
            let lp_r = self.log_probs[r];
            if !lp_r.is_finite() {
                continue;
            }
            let log_pred = student_t_log_pdf(
                x,
                self.mus[r],
                self.kappas[r],
                self.alphas[r],
                self.betas[r],
            );
            if !log_pred.is_finite() {
                continue;
            }
            cp_log_mass = log_add_exp(cp_log_mass, lp_r + log_pred_prior + log_h);

            let lp_growth = lp_r + log_pred + log_1mh;
            let next_r = (r + 1).min(MAX_RUN - 1);
            let prev_bucket = next_log_probs[next_r];
            next_log_probs[next_r] = log_add_exp(prev_bucket, lp_growth);
            if !prev_bucket.is_finite() || lp_growth >= prev_bucket {
                let (m, k, a, b) = nig_update(
                    self.mus[r],
                    self.kappas[r],
                    self.alphas[r],
                    self.betas[r],
                    x,
                );
                next_mus[next_r] = m;
                next_kappas[next_r] = k;
                next_alphas[next_r] = a;
                next_betas[next_r] = b;
            }
        }

        next_log_probs[0] = cp_log_mass;
        let (m0, k0, a0, b0) = nig_update(
            self.prior_mu,
            self.prior_kappa,
            self.prior_alpha,
            self.prior_beta,
            x,
        );
        next_mus[0] = m0;
        next_kappas[0] = k0;
        next_alphas[0] = a0;
        next_betas[0] = b0;

        let new_active = (self.active_len + 1).min(MAX_RUN);
        let mut max_lp = f64::NEG_INFINITY;
        let mut best_r = 0;
        for (r, &lp) in next_log_probs.iter().enumerate().take(new_active) {
            if lp > max_lp {
                max_lp = lp;
                best_r = r;
            }
        }
        if !max_lp.is_finite() {
            self.reset();
            return false;
        }

        let mut sum_exp = 0.0;
        for &lp in next_log_probs.iter().take(new_active) {
            if lp.is_finite() {
                sum_exp += (lp - max_lp).exp();
            }
        }
        let log_z = max_lp + sum_exp.ln();
        if !log_z.is_finite() {
            self.reset();
            return false;
        }

        for (r, lp) in next_log_probs.iter_mut().enumerate().take(new_active) {
            if lp.is_finite() {
                *lp -= log_z;
                if *lp < PRUNE_LOG_THRESHOLD && r != best_r {
                    *lp = f64::NEG_INFINITY;
                }
            }
        }

        self.log_probs = next_log_probs;
        self.mus = next_mus;
        self.kappas = next_kappas;
        self.alphas = next_alphas;
        self.betas = next_betas;
        self.active_len = new_active;
        self.steps_since_reset = self.steps_since_reset.saturating_add(1);

        let no_cp_run = self.steps_since_reset.min(MAX_RUN - 1);
        let horizon = SHORT_RUN_HORIZON.min(no_cp_run.saturating_sub(MIN_MATURE_RUN));
        let recent_shift_mass: f64 = if no_cp_run > 0 {
            self.log_probs[0..=horizon.min(self.active_len - 1)]
                .iter()
                .filter(|lp| lp.is_finite())
                .map(|lp| lp.exp())
                .sum()
        } else {
            0.0
        };

        let threshold = (1.0 - 2.0 * self.delta.get()).clamp(0.5, MAX_SHIFT_THRESHOLD);
        if self.steps_since_reset >= MIN_MATURE_RUN
            && (prev_map_run >= MIN_MATURE_RUN || self.steps_since_reset >= MIN_MATURE_RUN * 2)
            && recent_shift_mass > threshold
        {
            self.reset_to_current(x);
            return true;
        }
        false
    }

    pub fn map_run_length(&self) -> usize {
        let mut best_r = 0;
        let mut best_lp = f64::NEG_INFINITY;
        for r in 0..self.active_len {
            if self.log_probs[r] > best_lp {
                best_lp = self.log_probs[r];
                best_r = r;
            }
        }
        best_r
    }

    pub fn current_mean(&self) -> f64 {
        self.mus[self.map_run_length()]
    }

    pub fn current_variance(&self) -> f64 {
        let r = self.map_run_length();
        let a = self.alphas[r];
        let b = self.betas[r];
        let k = self.kappas[r].max(MIN_KAPPA);
        if a > 1.0 {
            b * (k + 1.0) / ((a - 1.0) * k)
        } else {
            b * (k + 1.0) / (a.max(MIN_ALPHA) * k)
        }
    }

    fn reset_to_current(&mut self, x: f64) {
        if self.auto_anchor {
            self.prior_mu = x;
            self.prior_beta = auto_prior_beta(x);
            self.warmup_mean = x;
            self.warmup_m2 = 0.0;
        }
        self.log_probs = [f64::NEG_INFINITY; MAX_RUN];
        self.log_probs[1] = 0.0;
        self.mus = [self.prior_mu; MAX_RUN];
        self.kappas = [self.prior_kappa; MAX_RUN];
        self.alphas = [self.prior_alpha; MAX_RUN];
        self.betas = [self.prior_beta; MAX_RUN];
        let (m, k, a, b) = nig_update(
            self.prior_mu,
            self.prior_kappa,
            self.prior_alpha,
            self.prior_beta,
            x,
        );
        self.mus[1] = m;
        self.kappas[1] = k;
        self.alphas[1] = a;
        self.betas[1] = b;
        self.active_len = 2;
        self.steps_since_reset = 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_abrupt_regime_drop_without_false_alarm_on_steady_stream() {
        let mut det = BernoulliBocpd::new(0.02, Delta::DEFAULT);
        for _ in 0..30 {
            assert!(!det.push(true));
        }
        assert!(det.map_run_length() >= 20);

        let mut fired = false;
        for _ in 0..8 {
            if det.push(false) {
                fired = true;
                break;
            }
        }
        assert!(fired, "expected BOCPD to detect regime collapse");
    }

    #[test]
    fn guards_nan_hazard_and_long_stream_without_underflow() {
        let mut det = BernoulliBocpd::new(f64::NAN, Delta::DEFAULT);
        for _ in 0..500 {
            assert!(!det.push(true));
        }
        let sum: f64 = det.probs.iter().sum();
        assert!((sum - 1.0).abs() < 1e-9, "posterior sum={sum}");
        assert_eq!(det.map_run_length(), MAX_RUN - 1);
    }
}
