//! 通用可扩展性定律（USL）的在线拟合：由（在途数，吞吐）观测估计参数和峰值并发。

use crate::regress::RegressionSums;
use crate::special::t_quantile;
use crate::{DecodeError, Delta, Reader, Stat, Writer};

// [推导] 线性化 N/X = a + bN + cN² 的三个系数
const USL_DIMS: usize = 3;
// [策略] 指数遗忘因子下界 0.90，防止窗口过短丧失回归自由度
const MIN_FORGETTING: f64 = 0.90;
// [推导] 分母与中心偏移下界守卫
const USL_EPS: f64 = 1e-12;

/// 通用可扩展性定律（N. J. Gunther, Guerrilla Capacity Planning, Springer 2007, 第 4 章）：
/// `X(N) = λN / (1 + σ(N−1) + κN(N−1))`。
///
/// 线性化 `N/X = a + bN + cN²`，`a = (1−σ)/λ`、`b = (σ−κ)/λ`、`c = κ/λ`，
/// 于是 `λ = 1/(a+b+c)`、`σ = 1 − aλ`、`κ = cλ`，峰值在 `N* = √((1−σ)/κ) = √(a/c)`。
#[derive(Debug, Clone, PartialEq)]
pub struct Usl {
    sums: RegressionSums,
    center: f64,
    forgetting: f64,
    n_eff: f64,
}

impl Default for Usl {
    fn default() -> Self {
        Self {
            sums: RegressionSums::default(),
            center: 0.0,
            forgetting: 1.0,
            n_eff: 0.0,
        }
    }
}

/// USL 的参数估计。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UslFit {
    pub lambda: f64,
    pub sigma: f64,
    pub kappa: f64,
    /// 峰值并发 `N*`；`κ ≤ 0`（数据里还看不到回落）时为无穷大。
    pub peak: f64,
    /// `N*` 的单侧 `1−δ` 置信下界（delta 方法）。
    pub peak_lower: f64,
}

fn shift_matrix(delta: f64) -> [[f64; USL_DIMS]; USL_DIMS] {
    [
        [1.0, 0.0, 0.0],
        [-delta, 1.0, 0.0],
        [delta * delta, -2.0 * delta, 1.0],
    ]
}

impl Usl {
    pub fn with_forgetting(forgetting: f64) -> Self {
        let f = if forgetting.is_finite() {
            forgetting.clamp(MIN_FORGETTING, 1.0)
        } else {
            1.0
        };
        Self {
            sums: RegressionSums::new(USL_DIMS),
            center: 0.0,
            forgetting: f,
            n_eff: 0.0,
        }
    }

    pub fn effective_points(&self) -> f64 {
        self.n_eff
    }

    pub fn reset(&mut self) {
        self.sums = RegressionSums::new(USL_DIMS);
        self.center = 0.0;
        self.n_eff = 0.0;
    }

    /// 记录一个工作点：在途数 `n`、吞吐 `x`。
    pub fn push(&mut self, n: f64, x: f64) {
        if self.sums.dims() == 0 {
            self.sums = RegressionSums::new(USL_DIMS);
        }
        if !(n.is_finite() && x.is_finite() && n > 0.0 && x > 0.0) {
            return;
        }
        if self.n_eff == 0.0 {
            self.center = n;
        } else if (n - self.center).abs() > self.center.max(1.0) {
            let delta = n - self.center;
            self.sums.transform_3x3(&shift_matrix(delta));
            self.center = n;
        }
        if self.forgetting < 1.0 {
            self.sums.decay(self.forgetting);
            self.n_eff = self.n_eff * self.forgetting + 1.0;
        } else {
            self.n_eff += 1.0;
        }
        let u = n - self.center;
        self.sums.push(&[1.0, u, u * u], n / x);
    }

    pub fn fit(&self, delta: Delta) -> Option<UslFit> {
        let f = self.sums.fit_with_dof(self.n_eff)?;
        let (ta, tb, tc) = (f.beta[0], f.beta[1], f.beta[2]);
        let c0 = self.center;
        let a = ta - c0 * tb + c0 * c0 * tc;
        let b = tb - 2.0 * c0 * tc;
        let c = tc;
        let denom = a + b + c;
        if !denom.is_finite() || denom <= USL_EPS {
            return None;
        }
        let lambda = 1.0 / denom;
        if !(lambda.is_finite() && lambda > 0.0 && a.is_finite() && a > 0.0) {
            return None;
        }
        let sigma = 1.0 - a * lambda;
        let kappa = c * lambda;
        if c <= 0.0 {
            return Some(UslFit {
                lambda,
                sigma,
                kappa,
                peak: f64::INFINITY,
                peak_lower: f64::INFINITY,
            });
        }
        let peak = (a / c).sqrt();
        // g = √(a/c)：∂g/∂a = 1/(2√(ac))，∂g/∂c = −√a/(2c^{3/2})；Var g = Jᵀ Σ J（只涉及 a、c）
        let t0 = [1.0, -c0, c0 * c0];
        let mut cov00 = 0.0;
        for i in 0..USL_DIMS {
            for j in 0..USL_DIMS {
                cov00 += t0[i] * t0[j] * f.cov(i, j);
            }
        }
        let cov02 = f.cov(0, 2) - c0 * f.cov(1, 2) + c0 * c0 * f.cov(2, 2);
        let cov22 = f.cov(2, 2);
        let ga = 0.5 / (a * c).sqrt();
        let gc = -0.5 * a.sqrt() / c.powf(1.5); // [推导] ∂√(a/c)/∂c
        let var = ga * ga * cov00 + 2.0 * ga * gc * cov02 + gc * gc * cov22;
        if !var.is_finite() {
            return None;
        }
        let t = t_quantile(1.0 - delta.get(), f.dof);
        let peak_lower = (peak - t * var.max(0.0).sqrt()).max(1.0);
        Some(UslFit {
            lambda,
            sigma,
            kappa,
            peak,
            peak_lower,
        })
    }
}

impl Stat for Usl {
    fn merge(&mut self, o: &Self) {
        if o.sums.count() == 0 && o.n_eff == 0.0 {
            return;
        }
        if self.sums.count() == 0 && self.n_eff == 0.0 {
            *self = o.clone();
            return;
        }
        if (self.center - o.center).abs() > USL_EPS {
            let new_center = 0.5 * (self.center + o.center);
            self.sums
                .transform_3x3(&shift_matrix(new_center - self.center));
            self.center = new_center;
            let mut other_sums = o.sums.clone();
            other_sums.transform_3x3(&shift_matrix(new_center - o.center));
            self.sums.merge(&other_sums);
        } else {
            self.sums.merge(&o.sums);
        }
        self.n_eff += o.n_eff;
        self.forgetting = self.forgetting.min(o.forgetting);
    }

    fn encode(&self, w: &mut Writer) {
        self.sums.encode(w);
        w.f64(self.center);
        w.f64(self.forgetting);
        w.f64(self.n_eff);
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let sums = RegressionSums::decode(r)?;
        if sums.dims() != USL_DIMS && !(sums.dims() == 0 && sums.count() == 0) {
            return Err(DecodeError::Invalid("usl dims"));
        }
        if r.is_empty() {
            let n_eff = sums.count() as f64;
            return Ok(Self {
                sums,
                center: 0.0,
                forgetting: 1.0,
                n_eff,
            });
        }
        let center = r.f64()?;
        let forgetting = r.f64()?;
        let n_eff = r.f64()?;
        if !center.is_finite()
            || !forgetting.is_finite()
            || !(MIN_FORGETTING..=1.0).contains(&forgetting)
            || !n_eff.is_finite()
            || n_eff < 0.0
        {
            return Err(DecodeError::Invalid("usl"));
        }
        Ok(Self {
            sums,
            center,
            forgetting,
            n_eff,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;

    /// 合成数据恢复 USL 参数。
    #[test]
    fn usl_recovers_parameters() {
        let (lambda, sigma, kappa) = (100.0, 0.05, 0.001);
        let mut rng = Rng::seed(5);
        let mut usl = Usl::default();
        for n in 1..=80 {
            let n = n as f64;
            let x = lambda * n / (1.0 + sigma * (n - 1.0) + kappa * n * (n - 1.0));
            usl.push(n, x * (1.0 + 0.002 * rng.normal()));
        }
        let f = usl.fit(Delta::DEFAULT).unwrap();
        let exact_peak = ((1.0 - sigma) / kappa).sqrt();
        assert!((f.lambda - lambda).abs() < 1.0, "{f:?}");
        assert!(
            (f.sigma - sigma).abs() < 0.005 && (f.kappa - kappa).abs() < 1e-4,
            "{f:?}"
        );
        assert!(
            (f.peak - exact_peak).abs() < 1.5 && f.peak_lower <= f.peak,
            "{f:?}"
        );
    }
}
