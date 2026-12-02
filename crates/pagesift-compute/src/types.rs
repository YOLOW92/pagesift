//! Core data types, dimensional unit algebra, evidence-grounded series points,
//! precision contracts, and lineage descriptors for 1.9 Compute.

use std::collections::BTreeMap;
use std::fmt;

use pagesift_graph::MoneyPeriod;
use pagesift_graph::norm::canonical_currency_code;
use pagesift_graph::resolve::{EpistemicKind, EvidenceRef};
use pagesift_stat::Delta;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// [策略] 默认数值绝对容差（双精度 IEEE-754 下兼顾稳定收敛与增量重算校验）
pub const DEFAULT_ABS_TOL: f64 = 1e-9;
// [策略] 默认数值相对容差（十亿分之一量级）
pub const DEFAULT_REL_TOL: f64 = 1e-9;
// [协议] 公历/财年一年 12 个月，用于 Fiscal { start_month } 合法性校验
pub const MONTHS_PER_YEAR: u8 = 12;
// [协议] 百分比单位换算因子 100（1.0 == 100%）
pub const PERCENT_SCALE: f64 = 100.0;
// [策略] 标准数值比较零阈值（避免 IEEE-754 极小浮点残差误判为非零）
pub const NUMERIC_ZERO_EPS: f64 = 1e-12;
// [策略] 短标识符截断字节数 12（输出 24 个 hex 字符，对齐 pagesift-graph::hash::short_id）
const SHORT_ID_HEX_BYTES: usize = 12;

/// Deterministic short content-addressed identifier based on SHA-256.
pub(crate) fn short_id(prefix: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    for part in parts {
        hasher.update([0x1f]); // [协议] ASCII Unit Separator 0x1F 防止段拼接歧义
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(prefix.len() + 1 + SHORT_ID_HEX_BYTES * 2);
    hex.push_str(prefix);
    hex.push('_');
    for b in &digest[..SHORT_ID_HEX_BYTES] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Physical and analytical dimensional exponent vector `[length, mass, time, currency, bytes, count]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitDim {
    pub length: i8,
    pub mass: i8,
    pub time: i8,
    pub currency: i8,
    pub bytes: i8,
    pub count: i8,
}

impl UnitDim {
    pub const DIMENSIONLESS: Self = Self {
        length: 0,
        mass: 0,
        time: 0,
        currency: 0,
        bytes: 0,
        count: 0,
    };
    pub const LENGTH: Self = Self {
        length: 1,
        ..Self::DIMENSIONLESS
    };
    pub const MASS: Self = Self {
        mass: 1,
        ..Self::DIMENSIONLESS
    };
    pub const TIME: Self = Self {
        time: 1,
        ..Self::DIMENSIONLESS
    };
    pub const CURRENCY: Self = Self {
        currency: 1,
        ..Self::DIMENSIONLESS
    };
    pub const BYTES: Self = Self {
        bytes: 1,
        ..Self::DIMENSIONLESS
    };
    pub const COUNT: Self = Self {
        count: 1,
        ..Self::DIMENSIONLESS
    };

    pub fn is_dimensionless(&self) -> bool {
        *self == Self::DIMENSIONLESS
    }

    pub fn pow(self, exp: i8) -> Self {
        Self {
            length: self.length.saturating_mul(exp),
            mass: self.mass.saturating_mul(exp),
            time: self.time.saturating_mul(exp),
            currency: self.currency.saturating_mul(exp),
            bytes: self.bytes.saturating_mul(exp),
            count: self.count.saturating_mul(exp),
        }
    }
}

impl std::ops::Mul for UnitDim {
    type Output = Self;
    fn mul(self, rhs: Self) -> Self {
        Self {
            length: self.length.saturating_add(rhs.length),
            mass: self.mass.saturating_add(rhs.mass),
            time: self.time.saturating_add(rhs.time),
            currency: self.currency.saturating_add(rhs.currency),
            bytes: self.bytes.saturating_add(rhs.bytes),
            count: self.count.saturating_add(rhs.count),
        }
    }
}

impl std::ops::Div for UnitDim {
    type Output = Self;
    fn div(self, rhs: Self) -> Self {
        Self {
            length: self.length.saturating_sub(rhs.length),
            mass: self.mass.saturating_sub(rhs.mass),
            time: self.time.saturating_sub(rhs.time),
            currency: self.currency.saturating_sub(rhs.currency),
            bytes: self.bytes.saturating_sub(rhs.bytes),
            count: self.count.saturating_sub(rhs.count),
        }
    }
}

/// Strongly-typed analytical unit supporting algebraic reduction and currency/period checks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ComputeUnit {
    Dimensionless,
    Ratio,
    Percent,
    Money {
        currency: String,
        period: MoneyPeriod,
    },
    Base(UnitDim),
    Compound {
        num: Box<ComputeUnit>,
        den: Box<ComputeUnit>,
    },
    Custom(String),
}

impl ComputeUnit {
    /// Reduce compound units when numerator and denominator cancel cleanly.
    pub fn reduce(self) -> Self {
        match self {
            Self::Money { currency, period } => {
                let canon = canonical_currency_code(&currency)
                    .unwrap_or_else(|| currency.trim().to_ascii_uppercase());
                Self::Money {
                    currency: canon,
                    period,
                }
            }
            Self::Base(d) if d.is_dimensionless() => Self::Dimensionless,
            Self::Compound { num, den } => {
                let n = num.reduce();
                let d = den.reduce();
                if n == d {
                    return Self::Ratio;
                }
                match (&n, &d) {
                    (x, Self::Dimensionless) => x.clone(),
                    (Self::Base(dn), Self::Base(dd)) => {
                        let out = *dn / *dd;
                        if out.is_dimensionless() {
                            Self::Ratio
                        } else {
                            Self::Base(out)
                        }
                    }
                    _ => Self::Compound {
                        num: Box::new(n),
                        den: Box::new(d),
                    },
                }
            }
            other => other,
        }
    }

    /// Multiply two units algebraically.
    pub fn multiply(&self, rhs: &Self) -> Self {
        let l = self.clone().reduce();
        let r = rhs.clone().reduce();
        match (l, r) {
            (Self::Dimensionless | Self::Ratio, x) | (x, Self::Dimensionless | Self::Ratio) => x,
            (Self::Base(a), Self::Base(b)) => Self::Base(a * b).reduce(),
            (Self::Compound { num, den }, other) if *den == other => (*num).reduce(),
            (other, Self::Compound { num, den }) if *den == other => (*num).reduce(),
            (a, b) => Self::Compound {
                num: Box::new(a),
                den: Box::new(Self::Compound {
                    num: Box::new(Self::Dimensionless),
                    den: Box::new(b),
                }),
            },
        }
    }

    /// Divide two units algebraically.
    pub fn divide(&self, rhs: &Self) -> Self {
        let l = self.clone().reduce();
        let r = rhs.clone().reduce();
        if l == r {
            return Self::Ratio;
        }
        match (l, r) {
            (x, Self::Dimensionless | Self::Ratio) => x,
            (Self::Base(a), Self::Base(b)) => Self::Base(a / b).reduce(),
            (a, b) => Self::Compound {
                num: Box::new(a),
                den: Box::new(b),
            }
            .reduce(),
        }
    }

    /// Returns conversion multiplier `(scale_to_target)` if `self` is compatible with `target`
    /// under additive/comparative semantics.
    pub fn additive_scale_to(&self, target: &Self) -> Option<f64> {
        let l = self.clone().reduce();
        let r = target.clone().reduce();
        if l == r {
            return Some(1.0);
        }
        match (&l, &r) {
            (Self::Dimensionless, Self::Ratio) | (Self::Ratio, Self::Dimensionless) => Some(1.0),
            (Self::Percent, Self::Ratio | Self::Dimensionless) => Some(1.0 / PERCENT_SCALE),
            (Self::Ratio | Self::Dimensionless, Self::Percent) => Some(PERCENT_SCALE),
            (
                Self::Money {
                    currency: c1,
                    period: p1,
                },
                Self::Money {
                    currency: c2,
                    period: p2,
                },
            ) => {
                if c1 != c2 || c1 == "UNKNOWN" || c2 == "UNKNOWN" {
                    return None;
                }
                if p1 == p2 { Some(1.0) } else { None }
            }
            _ => None,
        }
    }
}

impl fmt::Display for ComputeUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dimensionless => write!(f, "1"),
            Self::Ratio => write!(f, "ratio"),
            Self::Percent => write!(f, "%"),
            Self::Money { currency, period } => write!(f, "{currency}/{period:?}"),
            Self::Base(d) => write!(
                f,
                "m{}kg{}s{}cur{}B{}cnt{}",
                d.length, d.mass, d.time, d.currency, d.bytes, d.count
            ),
            Self::Compound { num, den } => write!(f, "({num})/({den})"),
            Self::Custom(s) => write!(f, "{s}"),
        }
    }
}

/// Reporting calendar convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CalendarKind {
    Calendar,
    Fiscal { start_month: u8 },
}

impl CalendarKind {
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Calendar => true,
            Self::Fiscal { start_month } => (1..=MONTHS_PER_YEAR).contains(start_month),
        }
    }
}

/// Accounting / measurement flow semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FlowKind {
    PeriodStandalone,
    CumulativeYtd,
    PointInTimeStock,
    Forecast,
}

/// Single evidence-grounded observation in a series or scalar input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesPoint {
    pub timestamp_ms: u64,
    pub period_label: String,
    pub calendar: CalendarKind,
    pub flow: FlowKind,
    /// Explicit optional value; `None` represents missing data (never silently replaced with `0.0`).
    pub value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub std_err: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<(f64, f64)>,
    pub evidence: EvidenceRef,
    pub revision: u64,
    #[serde(default)]
    pub origin_root: String,
}

impl SeriesPoint {
    pub fn effective_origin_root(&self) -> &str {
        if self.origin_root.trim().is_empty() {
            &self.evidence.origin_root
        } else {
            &self.origin_root
        }
    }
}

/// Multi-shape numerical container supported by 1.9 Compute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "shape", content = "value", rename_all = "camelCase")]
pub enum ComputeData {
    Scalar(Box<SeriesPoint>),
    Vector(Vec<f64>),
    TimeSeries(Vec<SeriesPoint>),
    Matrix {
        rows: usize,
        cols: usize,
        data: Vec<f64>,
    },
}

impl ComputeData {
    pub fn len(&self) -> usize {
        match self {
            Self::Scalar(_) => 1,
            Self::Vector(v) => v.len(),
            Self::TimeSeries(ts) => ts.len(),
            Self::Matrix { data, .. } => data.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Numerical tolerance and conclusion-stability contract.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrecisionSpec {
    pub abs_tol: f64,
    pub rel_tol: f64,
    pub allow_approximate: bool,
    pub max_conclusion_flip_risk: f64,
}

impl Default for PrecisionSpec {
    fn default() -> Self {
        Self {
            abs_tol: DEFAULT_ABS_TOL,
            rel_tol: DEFAULT_REL_TOL,
            allow_approximate: false,
            max_conclusion_flip_risk: Delta::DEFAULT.get(),
        }
    }
}

impl PrecisionSpec {
    pub fn tol_for(&self, reference: f64) -> f64 {
        self.abs_tol + self.rel_tol * reference.abs()
    }

    pub fn within_tol(&self, candidate: f64, reference: f64) -> bool {
        (candidate - reference).abs() <= self.tol_for(reference)
    }
}

/// Complete reproducible calculation provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalcLineage {
    pub calc_id: String,
    pub formula_id: String,
    pub method_version: String,
    pub input_versions: Vec<(String, u64)>,
    pub evidence_refs: Vec<EvidenceRef>,
    pub unit: ComputeUnit,
    pub precision: PrecisionSpec,
    pub env_fingerprint: String,
    pub epistemic: EpistemicKind,
}

/// Deterministic analytical operators supported by `Calc`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum CalcOp {
    Add,
    Sub,
    Mul,
    Div,
    GrowthRate,
    Cagr,
    WeightedMean,
    Rank { descending: bool },
    ZScoreNormalize,
    OlsRegression { include_intercept: bool },
    MatMul,
    Dot,
    MovingWindow { window: usize },
}

/// Missing-value policy (silent zero-fill is intentionally forbidden).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MissingPolicy {
    Reject,
    DropMissingPairs,
}

/// Input series wrapper carrying entity, metric, unit, and alignment hints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlignedInputSeries {
    pub series_id: String,
    pub entity_id: String,
    pub metric_key: String,
    pub unit: ComputeUnit,
    pub points: Vec<SeriesPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_missing_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fx_rates: BTreeMap<(String, String), f64>,
    #[serde(default)]
    pub allow_ytd_differencing: bool,
    #[serde(default)]
    pub allow_forecast: bool,
}

/// Request payload for `ComputeEngine::eval_calc`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalcRequest {
    pub calc_id: String,
    pub formula_id: String,
    pub op: CalcOp,
    pub inputs: Vec<AlignedInputSeries>,
    #[serde(default)]
    pub weights: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix_lhs: Option<ComputeData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix_rhs: Option<ComputeData>,
    pub precision: PrecisionSpec,
    pub missing_policy: MissingPolicy,
    #[serde(default)]
    pub correlation: f64,
    #[serde(default)]
    pub skip_align_check: bool,
}

/// Persisted calculation artifact (`kclc` / `krev`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalcArtifact {
    pub calc_id: String,
    pub version: u64,
    pub values: Vec<f64>,
    pub std_errs: Vec<Option<f64>>,
    pub intervals: Vec<Option<(f64, f64)>>,
    pub labels: Vec<String>,
    pub output_shape: ComputeData,
    pub lineage: CalcLineage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_decision_margin: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regression_s2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regression_dof: Option<f64>,
}

/// Current deterministic execution environment fingerprint.
pub fn env_fingerprint() -> String {
    format!(
        "rust-{}-{}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS,
        if cfg!(target_endian = "little") {
            "le"
        } else {
            "be"
        }
    )
}
