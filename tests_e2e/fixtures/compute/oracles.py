"""Pure Python 3.14 stdlib mathematical & domain reference oracles for 1.9 Compute (SPEC-R2-09..14)."""

from __future__ import annotations

import math
import statistics
from decimal import Decimal, localcontext
from fractions import Fraction
from typing import Any, Sequence


class NegativeBaseError(ValueError):
    """Raised when percentage growth rate is requested on a negative base period."""


class IncompatibleCurrencyError(ValueError):
    """Raised when summing/comparing currencies without a valid conversion rate."""


class NonFiniteInputError(ValueError):
    """Raised when NaN or Infinity is supplied to a deterministic numeric oracle."""


_UNIT_SCALE: dict[str, Decimal] = {
    "1": Decimal("1"),
    "unit": Decimal("1"),
    "units": Decimal("1"),
    "k": Decimal("1000"),
    "thousand": Decimal("1000"),
    "m": Decimal("1000000"),
    "million": Decimal("1000000"),
    "b": Decimal("1000000000"),
    "billion": Decimal("1000000000"),
    "100m": Decimal("100000000"),
    "yi": Decimal("100000000"),
}


def _to_decimal(val: int | float | str | Decimal) -> Decimal:
    if isinstance(val, Decimal):
        if not val.is_finite():
            raise NonFiniteInputError(f"Non-finite Decimal: {val}")
        return val
    if isinstance(val, bool):
        raise TypeError("Boolean is not a valid numeric value")
    if isinstance(val, int):
        return Decimal(val)
    if isinstance(val, float):
        if math.isnan(val) or math.isinf(val):
            raise NonFiniteInputError(f"Non-finite float: {val}")
        return Decimal(str(val))
    if isinstance(val, str):
        d = Decimal(val.strip())
        if not d.is_finite():
            raise NonFiniteInputError(f"Non-finite string Decimal: {val!r}")
        return d
    raise TypeError(f"Unsupported numeric type: {type(val).__name__}")


def oracle_growth_rate(base: int | float | str | Decimal, curr: int | float | str | Decimal) -> float:
    """Exact Decimal(prec=50) growth rate: (curr - base) / base. Rejects zero and negative bases."""
    with localcontext() as ctx:
        ctx.prec = 50
        b = _to_decimal(base)
        c = _to_decimal(curr)
        if b == 0:
            raise ZeroDivisionError("Zero base period in growth rate")
        if b < 0:
            raise NegativeBaseError(f"Negative base period ({b}) invalid for plain percentage growth rate")
        return float((c - b) / b)


def oracle_cagr(
    v0: int | float | str | Decimal,
    vn: int | float | str | Decimal,
    periods: int,
) -> float:
    """Exact Decimal CAGR: (vn / v0) ** (1 / periods) - 1."""
    if periods <= 0:
        raise ValueError(f"periods must be > 0, got {periods}")
    with localcontext() as ctx:
        ctx.prec = 50
        start = _to_decimal(v0)
        end = _to_decimal(vn)
        if start <= 0 or end < 0:
            raise ValueError(f"Invalid CAGR endpoints: v0={start}, vn={end}")
        ratio = end / start
        exp = Decimal(1) / Decimal(periods)
        return float(ratio**exp - Decimal(1))


def oracle_fx_unit_sum(
    items: Sequence[dict[str, Any]],
    fx_table: dict[str, str | float | Decimal],
    target_ccy: str,
    target_unit: str,
) -> float:
    """Convert each item by unit multiplier and fx_table into (target_ccy, target_unit) and sum via Decimal."""
    tgt_ccy = target_ccy.upper()
    tgt_unit_key = target_unit.lower()
    if tgt_unit_key not in _UNIT_SCALE:
        raise ValueError(f"Unknown target unit: {target_unit!r}")
    tgt_scale = _UNIT_SCALE[tgt_unit_key]

    with localcontext() as ctx:
        ctx.prec = 50
        total = Decimal(0)
        for item in items:
            val = _to_decimal(item["value"])
            unit_key = str(item.get("unit", "unit")).lower()
            if unit_key not in _UNIT_SCALE:
                raise ValueError(f"Unknown item unit: {unit_key!r}")
            ccy = str(item.get("currency", tgt_ccy)).upper()
            base_val = val * _UNIT_SCALE[unit_key]

            if ccy == tgt_ccy:
                rate = Decimal(1)
            else:
                direct_key = f"{ccy}->{tgt_ccy}"
                slash_key = f"{ccy}/{tgt_ccy}"
                inv_key = f"{tgt_ccy}->{ccy}"
                inv_slash = f"{tgt_ccy}/{ccy}"
                per_key = f"{ccy}_PER_{tgt_ccy}"
                tgt_per_src = f"{tgt_ccy}_PER_{ccy}"
                if direct_key in fx_table:
                    rate = _to_decimal(fx_table[direct_key])
                elif slash_key in fx_table:
                    rate = _to_decimal(fx_table[slash_key])
                elif tgt_per_src in fx_table:
                    rate = _to_decimal(fx_table[tgt_per_src])
                elif inv_key in fx_table:
                    inv = _to_decimal(fx_table[inv_key])
                    if inv == 0:
                        raise ZeroDivisionError("Zero FX rate")
                    rate = Decimal(1) / inv
                elif inv_slash in fx_table:
                    inv = _to_decimal(fx_table[inv_slash])
                    if inv == 0:
                        raise ZeroDivisionError("Zero FX rate")
                    rate = Decimal(1) / inv
                elif per_key in fx_table:
                    inv = _to_decimal(fx_table[per_key])
                    if inv == 0:
                        raise ZeroDivisionError("Zero FX rate")
                    rate = Decimal(1) / inv
                else:
                    raise IncompatibleCurrencyError(
                        f"Missing FX conversion rate for {ccy} -> {tgt_ccy}"
                    )
            total += (base_val * rate) / tgt_scale
        return float(total)


def oracle_ytd_to_qtd(ytd_seq: Sequence[int | float | str | Decimal]) -> list[float]:
    """Convert cumulative YTD sequence into discrete per-quarter QTD values via Decimal differences."""
    if not ytd_seq:
        return []
    with localcontext() as ctx:
        ctx.prec = 50
        decs = [_to_decimal(x) for x in ytd_seq]
        out: list[float] = [float(decs[0])]
        for idx in range(1, len(decs)):
            out.append(float(decs[idx] - decs[idx - 1]))
        return out


def oracle_rolling_ts(seq: Sequence[float], window: int) -> dict[str, list[float | None]]:
    """Compute rolling mean, sample stdev (ddof=1), pstdev (ddof=0), and period-over-period growth."""
    if window <= 0:
        raise ValueError(f"window must be > 0, got {window}")
    vals = [float(x) for x in seq]
    for x in vals:
        if math.isnan(x) or math.isinf(x):
            raise NonFiniteInputError(f"Non-finite series element: {x}")
    rolling_mean: list[float | None] = []
    rolling_stdev: list[float | None] = []
    rolling_pstdev: list[float | None] = []
    pct_change: list[float | None] = []
    for i in range(len(vals)):
        if i + 1 < window:
            rolling_mean.append(None)
            rolling_stdev.append(None)
            rolling_pstdev.append(None)
        else:
            win = vals[i + 1 - window : i + 1]
            rolling_mean.append(float(statistics.mean(win)))
            rolling_stdev.append(float(statistics.stdev(win)) if len(win) >= 2 else 0.0)
            rolling_pstdev.append(float(statistics.pstdev(win)))
        if i == 0:
            pct_change.append(None)
        else:
            pct_change.append(oracle_growth_rate(vals[i - 1], vals[i]))
    return {
        "rolling_mean": rolling_mean,
        "rolling_stdev": rolling_stdev,
        "rolling_pstdev": rolling_pstdev,
        "pct_change": pct_change,
    }


def oracle_portfolio(weights: Sequence[float], returns_matrix: Sequence[Sequence[float]]) -> dict[str, Any]:
    """Compute sample mean vector, sample covariance matrix (ddof=1), expected return, and portfolio variance."""
    T = len(returns_matrix)
    K = len(weights)
    if T < 2 or K == 0:
        raise ValueError("Need at least 2 observations and 1 asset")
    w: list[float] = []
    for idx, x in enumerate(weights):
        if isinstance(x, bool):
            raise TypeError(f"Boolean is not a valid portfolio weight at index {idx}")
        fx = float(x)
        if not math.isfinite(fx):
            raise NonFiniteInputError(f"Non-finite portfolio weight at index {idx}: {x}")
        w.append(fx)
    mat: list[list[float]] = []
    for t, row in enumerate(returns_matrix):
        if len(row) != K:
            raise ValueError(f"Row length {len(row)} != weights length {K}")
        f_row: list[float] = []
        for j, v in enumerate(row):
            if isinstance(v, bool):
                raise TypeError(f"Boolean is not a valid return value at [{t}][{j}]")
            fv = float(v)
            if not math.isfinite(fv):
                raise NonFiniteInputError(f"Non-finite return value at [{t}][{j}]: {v}")
            f_row.append(fv)
        mat.append(f_row)
    means = [sum(mat[t][j] for t in range(T)) / T for j in range(K)]
    cov = [
        [
            sum((mat[t][i] - means[i]) * (mat[t][j] - means[j]) for t in range(T))
            / (T - 1)
            for j in range(K)
        ]
        for i in range(K)
    ]
    exp_ret = sum(w[i] * means[i] for i in range(K))
    port_var = sum(w[i] * w[j] * cov[i][j] for i in range(K) for j in range(K))
    if not (math.isfinite(exp_ret) and math.isfinite(port_var)):
        raise NonFiniteInputError("Non-finite portfolio result")
    return {
        "means": means,
        "covariance": cov,
        "expected_return": float(exp_ret),
        "variance": float(port_var),
        "stdev": float(math.sqrt(max(0.0, port_var))),
    }


def oracle_quantiles_iqr(
    samples: Sequence[float],
    qs: Sequence[float] = (0.25, 0.5, 0.75, 0.95),
) -> dict[str, Any]:
    """Type-7 continuous linear interpolation quantiles and IQR."""
    if not samples:
        raise ValueError("Cannot compute quantiles of empty sample set")
    xs = sorted(float(x) for x in samples)
    for x in xs:
        if math.isnan(x) or math.isinf(x):
            raise NonFiniteInputError(f"Non-finite quantile sample: {x}")
    n = len(xs)
    out: dict[str, float] = {}
    for q in qs:
        if not (0.0 <= q <= 1.0):
            raise ValueError(f"Quantile out of [0,1]: {q}")
        h = q * (n - 1)
        lo = math.floor(h)
        hi = math.ceil(h)
        val = xs[lo] + (h - lo) * (xs[hi] - xs[lo])
        key = f"p{int(round(q * 100))}"
        out[key] = float(val)
    p25 = out.get("p25")
    p75 = out.get("p75")
    if p25 is None:
        h25 = 0.25 * (n - 1)
        p25 = xs[math.floor(h25)] + (h25 - math.floor(h25)) * (xs[math.ceil(h25)] - xs[math.floor(h25)])
    if p75 is None:
        h75 = 0.75 * (n - 1)
        p75 = xs[math.floor(h75)] + (h75 - math.floor(h75)) * (xs[math.ceil(h75)] - xs[math.floor(h75)])
    out["iqr"] = float(p75 - p25)
    out["sample_count"] = n
    return out


def oracle_graph_metrics(
    nodes: Sequence[str],
    edges: Sequence[dict[str, Any]],
    node_values: dict[str, float],
) -> dict[str, Any]:
    """Compute weighted in-degree, weighted out-degree, and 2-hop propagation A * (A * v)."""
    idx = {n: i for i, n in enumerate(nodes)}
    n_count = len(nodes)
    adj = [[0.0] * n_count for _ in range(n_count)]
    in_deg = {n: 0.0 for n in nodes}
    out_deg = {n: 0.0 for n in nodes}
    for e in edges:
        src = str(e["from"])
        dst = str(e["to"])
        w = float(e["weight"])
        out_deg[src] += w
        in_deg[dst] += w
        adj[idx[src]][idx[dst]] += w

    v = [float(node_values[n]) for n in nodes]
    hop1 = [sum(adj[i][j] * v[j] for j in range(n_count)) for i in range(n_count)]
    hop2 = [sum(adj[i][j] * hop1[j] for j in range(n_count)) for i in range(n_count)]
    return {
        "in_degree": in_deg,
        "out_degree": out_deg,
        "one_hop": {nodes[i]: hop1[i] for i in range(n_count)},
        "two_hop": {nodes[i]: hop2[i] for i in range(n_count)},
    }


def oracle_50_entity_graph(
    entities: Sequence[dict[str, Any]],
    *,
    ddof: int = 0,
) -> dict[str, Any]:
    """Compute per-entity gross margin, sector mean, global market mean/std, z-scores, and descending rank."""
    if not entities:
        return {
            "margins": {},
            "sector_means": {},
            "market_mean": None,
            "market_std": None,
            "z_scores": {},
            "ranking": [],
        }

    margins: dict[str, float] = {}
    sector_buckets: dict[str, list[float]] = {}
    for ent in entities:
        eid = str(ent["id"])
        rev = float(ent["revenue"])
        cogs = float(ent["cogs"])
        if rev <= 0:
            raise ZeroDivisionError(f"Non-positive revenue for {eid}: {rev}")
        m = (rev - cogs) / rev
        margins[eid] = m
        sector_buckets.setdefault(str(ent["sector"]), []).append(m)

    sector_means = {sec: float(statistics.mean(vals)) for sec, vals in sector_buckets.items()}
    all_vals = list(margins.values())
    market_mean = float(statistics.mean(all_vals))
    if len(all_vals) <= ddof:
        market_std = 0.0
    else:
        market_std = float(statistics.pstdev(all_vals) if ddof == 0 else statistics.stdev(all_vals))

    z_scores = {
        eid: ((m - market_mean) / market_std if market_std > 0 else 0.0)
        for eid, m in margins.items()
    }
    ranking = sorted(margins.keys(), key=lambda eid: (-margins[eid], eid))
    return {
        "margins": margins,
        "sector_means": sector_means,
        "market_mean": market_mean,
        "market_std": market_std,
        "z_scores": z_scores,
        "ranking": ranking,
    }


def oracle_lp_2d_exact(
    c: Sequence[float | int | Fraction],
    constraints: Sequence[tuple[Sequence[float | int | Fraction], str, float | int | Fraction]],
) -> tuple[str, dict[str, Any] | None]:
    """Exact 2D LP solver via Fractions vertex & extreme-ray enumeration.
    Each constraint is ((a1, a2), op, b) where op is '<=' or '>=' or '='.
    Maximizes c[0]*x1 + c[1]*x2. Returns ('Optimal', sol) | ('Infeasible', None) | ('Unbounded', None).
    """
    c1 = Fraction(str(c[0]))
    c2 = Fraction(str(c[1]))
    # Normalize every constraint into a1*x1 + a2*x2 <= b
    halfspaces: list[tuple[Fraction, Fraction, Fraction]] = []
    for (a1_raw, a2_raw), op, b_raw in constraints:
        a1 = Fraction(str(a1_raw))
        a2 = Fraction(str(a2_raw))
        b = Fraction(str(b_raw))
        if op == "<=":
            halfspaces.append((a1, a2, b))
        elif op == ">=":
            halfspaces.append((-a1, -a2, -b))
        elif op == "=":
            halfspaces.append((a1, a2, b))
            halfspaces.append((-a1, -a2, -b))
        else:
            raise ValueError(f"Unsupported LP constraint operator: {op!r}")

    for a1, a2, b in halfspaces:
        if a1 == 0 and a2 == 0 and b < 0:
            return "Infeasible", None

    nonzero_hs = [(a1, a2, b) for a1, a2, b in halfspaces if a1 != 0 or a2 != 0]

    def feasible(x1: Fraction, x2: Fraction) -> bool:
        for a1, a2, b in nonzero_hs:
            if a1 * x1 + a2 * x2 > b:
                return False
        return True

    def is_recession_ray(d1: Fraction, d2: Fraction) -> bool:
        if d1 == 0 and d2 == 0:
            return False
        return all(a1 * d1 + a2 * d2 <= 0 for a1, a2, _ in nonzero_hs)

    vertices: list[tuple[Fraction, Fraction]] = []
    m = len(nonzero_hs)
    for i in range(m):
        a1, a2, b1 = nonzero_hs[i]
        for j in range(i + 1, m):
            c_1, c_2, b2 = nonzero_hs[j]
            det = a1 * c_2 - a2 * c_1
            if det == 0:
                continue
            x1 = (b1 * c_2 - a2 * b2) / det
            x2 = (a1 * b2 - b1 * c_1) / det
            if feasible(x1, x2):
                vertices.append((x1, x2))

    strip_pt: tuple[Fraction, Fraction] | None = None
    if not vertices:
        if not nonzero_hs:
            strip_pt = (Fraction(0), Fraction(0))
        else:
            # Check if all non-zero constraint normals are collinear (parallel strip / halfplane / line)
            u1, u2, _ = nonzero_hs[0]
            all_parallel = all(u1 * a2 - u2 * a1 == 0 for a1, a2, _ in nonzero_hs)
            if not all_parallel:
                return "Infeasible", None
            u_norm_sq = u1 * u1 + u2 * u2
            t_min: Fraction | None = None
            t_max: Fraction | None = None
            for a1, a2, b in nonzero_hs:
                # (a1, a2) = k * (u1, u2)
                k = (a1 / u1) if u1 != 0 else (a2 / u2)
                bound = b / (k * u_norm_sq)
                if k > 0:
                    t_max = bound if t_max is None or bound < t_max else t_max
                else:
                    t_min = bound if t_min is None or bound > t_min else t_min
            if t_min is not None and t_max is not None and t_min > t_max:
                return "Infeasible", None
            # Pick a concrete feasible point for bounded/unbounded check
            if t_min is not None and t_max is not None:
                c_dot_u = c1 * u1 + c2 * u2
                t_opt = t_max if c_dot_u >= 0 else t_min
            elif t_max is not None:
                t_opt = t_max
            elif t_min is not None:
                t_opt = t_min
            else:
                t_opt = Fraction(0)
            strip_pt = (t_opt * u1, t_opt * u2)

    # Check recession cone rays for unbounded objective improvement
    candidate_rays: list[tuple[Fraction, Fraction]] = [(c1, c2)]
    for a1, a2, _ in nonzero_hs:
        candidate_rays.append((-a2, a1))
        candidate_rays.append((a2, -a1))
    for d1, d2 in candidate_rays:
        if c1 * d1 + c2 * d2 > 0 and is_recession_ray(d1, d2):
            return "Unbounded", None

    if vertices:
        best_pt = max(vertices, key=lambda pt: (c1 * pt[0] + c2 * pt[1], pt[0], pt[1]))
    else:
        assert strip_pt is not None
        best_pt = strip_pt

    best_obj = c1 * best_pt[0] + c2 * best_pt[1]
    slacks = []
    for (a1_raw, a2_raw), op, b_raw in constraints:
        a1 = Fraction(str(a1_raw))
        a2 = Fraction(str(a2_raw))
        b = Fraction(str(b_raw))
        lhs = a1 * best_pt[0] + a2 * best_pt[1]
        slack = b - lhs if op == "<=" else (lhs - b if op == ">=" else Fraction(0))
        slacks.append(float(slack))

    return "Optimal", {
        "x1": float(best_pt[0]),
        "x2": float(best_pt[1]),
        "objective": float(best_obj),
        "slacks": slacks,
    }


def oracle_uncertainty_prop(
    op: str,
    x: float,
    sx: float,
    y: float,
    sy: float,
    *,
    mode: str = "quadrature",
) -> dict[str, float]:
    """First-order Gaussian quadrature or worst-case interval error propagation for +, -, *, /, pow."""
    for name, val_chk in (("x", x), ("sx", sx), ("y", y), ("sy", sy)):
        if not math.isfinite(float(val_chk)):
            raise NonFiniteInputError(f"Non-finite uncertainty input {name}={val_chk}")
    op_l = op.lower()
    if sx < 0 or sy < 0:
        raise ValueError("Uncertainties must be non-negative")
    if op_l in ("add", "+"):
        val = x + y
        if mode == "quadrature":
            err = math.hypot(sx, sy)
        elif mode == "interval":
            err = sx + sy
        else:
            raise ValueError(f"Unknown mode: {mode!r}")
    elif op_l in ("sub", "-"):
        val = x - y
        if mode == "quadrature":
            err = math.hypot(sx, sy)
        elif mode == "interval":
            err = sx + sy
        else:
            raise ValueError(f"Unknown mode: {mode!r}")
    elif op_l in ("mul", "*"):
        val = x * y
        if mode == "quadrature":
            rel_x = sx / abs(x) if x != 0 else 0.0
            rel_y = sy / abs(y) if y != 0 else 0.0
            err = abs(val) * math.hypot(rel_x, rel_y) if (x != 0 and y != 0) else math.hypot(abs(y) * sx, abs(x) * sy)
        elif mode == "interval":
            candidates = [(x + dx) * (y + dy) for dx in (-sx, sx) for dy in (-sy, sy)]
            err = max(abs(c - val) for c in candidates)
        else:
            raise ValueError(f"Unknown mode: {mode!r}")
    elif op_l in ("div", "/"):
        if y == 0:
            raise ZeroDivisionError("Division by zero in uncertainty propagation")
        val = x / y
        if mode == "quadrature":
            rel_x = sx / abs(x) if x != 0 else 0.0
            rel_y = sy / abs(y)
            err = abs(val) * math.hypot(rel_x, rel_y) if x != 0 else sx / abs(y)
        elif mode == "interval":
            if y - sy <= 0 <= y + sy:
                raise ZeroDivisionError("Denominator interval straddles zero")
            candidates = [(x + dx) / (y + dy) for dx in (-sx, sx) for dy in (-sy, sy)]
            err = max(abs(c - val) for c in candidates)
        else:
            raise ValueError(f"Unknown mode: {mode!r}")
    elif op_l in ("pow", "**", "^"):
        if x < 0 and not float(y).is_integer():
            raise ValueError(f"Fractional power {y} of negative base {x} is undefined in reals")
        if x == 0 and y < 0:
            raise ZeroDivisionError("Negative power of zero base")
        val = x**y
        if isinstance(val, complex):
            raise ValueError(f"Complex power result for ({x})**({y})")
        if mode == "quadrature":
            if x < 0 and sy != 0:
                raise ValueError("Uncertain exponent on negative base is undefined in reals")
            d_dx = y * (x ** (y - 1)) if y != 0 else 0.0
            d_dy = (val * math.log(x)) if (sy != 0 and x > 0) else 0.0
            err = math.hypot(d_dx * sx, d_dy * sy)
        elif mode == "interval":
            candidates = []
            for dx in (-sx, sx):
                for dy in (-sy, sy):
                    bx, ey = x + dx, y + dy
                    if bx < 0 and not float(ey).is_integer():
                        raise ValueError(f"Fractional power {ey} of negative base {bx} in interval")
                    c_val = bx**ey
                    if isinstance(c_val, complex):
                        raise ValueError(f"Complex power result in interval for ({bx})**({ey})")
                    candidates.append(c_val)
            err = max(abs(c - val) for c in candidates)
        else:
            raise ValueError(f"Unknown mode: {mode!r}")
    else:
        raise ValueError(f"Unsupported operation: {op!r}")

    if not (math.isfinite(val) and math.isfinite(err)):
        raise NonFiniteInputError(f"Non-finite uncertainty propagation output: val={val}, err={err}")
    return {"value": float(val), "uncertainty": float(err), "low": float(val - err), "high": float(val + err)}


def oracle_pebay_merge(shards: Sequence[dict[str, Any]]) -> dict[str, float]:
    """Chan/Pebay parallel sufficient statistics merge from (n, mean, m2)."""
    n_tot = 0
    weighted_sum = 0.0
    for sh in shards:
        nk = int(sh["n"])
        if nk < 0:
            raise ValueError(f"Negative shard count: {nk}")
        n_tot += nk
        weighted_sum += nk * float(sh["mean"])
    if n_tot == 0:
        raise ValueError("All shards empty")
    global_mean = weighted_sum / n_tot
    global_m2 = 0.0
    for sh in shards:
        nk = int(sh["n"])
        mk = float(sh["mean"])
        m2k = float(sh["m2"])
        global_m2 += m2k + nk * ((mk - global_mean) ** 2)
    return {
        "n": float(n_tot),
        "mean": float(global_mean),
        "m2": float(global_m2),
        "pvariance": float(global_m2 / n_tot),
        "variance": float(global_m2 / (n_tot - 1)) if n_tot > 1 else 0.0,
    }


def oracle_ols_diagnostics(
    X: Sequence[Sequence[float]],
    y: Sequence[float],
    *,
    query_x: Sequence[float] | None = None,
    min_samples: int = 5,
    max_extrapolation_ratio: float = 2.0,
) -> dict[str, Any]:
    """Check OLS sample adequacy, scale-invariant collinearity via det(X_norm^T X_norm), and extrapolation."""
    n = len(X)
    if n == 0 or len(y) != n:
        return {"applicable": False, "reason": "empty_or_mismatched", "reasons": ["empty_or_mismatched"]}
    p = len(X[0])
    if p == 0:
        raise ValueError("Feature matrix X must have at least 1 feature column")
    for r_idx, row in enumerate(X):
        if len(row) != p:
            raise ValueError(f"Row {r_idx} has {len(row)} features, expected {p}")
        for c_idx, v in enumerate(row):
            if not math.isfinite(float(v)):
                raise NonFiniteInputError(f"Non-finite X[{r_idx}][{c_idx}]: {v}")
    for r_idx, yv in enumerate(y):
        if not math.isfinite(float(yv)):
            raise NonFiniteInputError(f"Non-finite y[{r_idx}]: {yv}")
    if query_x is not None:
        if len(query_x) != p:
            raise ValueError(f"query_x length {len(query_x)} != feature count {p}")
        for c_idx, qv in enumerate(query_x):
            if not math.isfinite(float(qv)):
                raise NonFiniteInputError(f"Non-finite query_x[{c_idx}]: {qv}")

    # Augmented with intercept column [1, x1, ..., xp]
    design = [[1.0, *[float(v) for v in row]] for row in X]
    cols = p + 1

    # Column-L2-normalized Gram matrix G_norm = X_norm^T @ X_norm (scale-invariant in [0, 1])
    norms = [math.sqrt(sum(design[r][c] * design[r][c] for r in range(n))) for c in range(cols)]
    if any(norm == 0.0 for norm in norms):
        det = 0.0
    else:
        x_norm = [[design[r][c] / norms[c] for c in range(cols)] for r in range(n)]
        gram_norm = [[sum(x_norm[r][i] * x_norm[r][j] for r in range(n)) for j in range(cols)] for i in range(cols)]

        mat = [row[:] for row in gram_norm]
        det = 1.0
        for i in range(cols):
            pivot = max(range(i, cols), key=lambda r: abs(mat[r][i]))
            if abs(mat[pivot][i]) < 1e-12:
                det = 0.0
                break
            if pivot != i:
                mat[i], mat[pivot] = mat[pivot], mat[i]
                det = -det
            det *= mat[i][i]
            for r in range(i + 1, cols):
                factor = mat[r][i] / mat[i][i]
                for c in range(i, cols):
                    mat[r][c] -= factor * mat[i][c]
        det = max(0.0, min(1.0, det))

    collinear = abs(det) < 1e-10
    small_sample = n < max(min_samples, cols + 1)

    extrapolation_ratio = 0.0
    if query_x is not None:
        for j in range(p):
            col_vals = [float(row[j]) for row in X]
            lo, hi = min(col_vals), max(col_vals)
            span = max(hi - lo, 1e-12)
            qv = float(query_x[j])
            if qv < lo:
                extrapolation_ratio = max(extrapolation_ratio, (lo - qv) / span)
            elif qv > hi:
                extrapolation_ratio = max(extrapolation_ratio, (qv - hi) / span)

    extrapolating = extrapolation_ratio > max_extrapolation_ratio
    reasons: list[str] = []
    if small_sample:
        reasons.append("insufficient_samples")
    if collinear:
        reasons.append("collinear_features")
    if extrapolating:
        reasons.append("extreme_extrapolation")

    return {
        "applicable": len(reasons) == 0,
        "reasons": reasons,
        "sample_count": n,
        "gram_det": float(det),
        "extrapolation_ratio": float(extrapolation_ratio),
    }


def oracle_sensitivity_grid(
    base_revenue: float,
    base_opex: float,
    growth_rates: Sequence[float],
    gross_margins: Sequence[float],
) -> list[list[dict[str, float]]]:
    """Compute exact Decimal sensitivity grid: operating_profit = revenue*(1+g)*gm - opex."""
    with localcontext() as ctx:
        ctx.prec = 50
        rev = _to_decimal(base_revenue)
        opex = _to_decimal(base_opex)
        grid: list[list[dict[str, float]]] = []
        for g_raw in growth_rates:
            g = _to_decimal(g_raw)
            row: list[dict[str, float]] = []
            for gm_raw in gross_margins:
                gm = _to_decimal(gm_raw)
                projected_rev = rev * (Decimal(1) + g)
                gross_profit = projected_rev * gm
                op_profit = gross_profit - opex
                row.append(
                    {
                        "growth_rate": float(g),
                        "gross_margin": float(gm),
                        "projected_revenue": float(projected_rev),
                        "gross_profit": float(gross_profit),
                        "operating_profit": float(op_profit),
                    }
                )
            grid.append(row)
        return grid


def verify_compute_oracles() -> None:
    """Self-verify all mathematical reference oracles against exact analytical identities."""
    assert math.isclose(oracle_growth_rate(100, 135), 0.35, abs_tol=1e-12)
    assert math.isclose(oracle_cagr(1000, 1728, 3), 0.2, abs_tol=1e-12)

    try:
        oracle_growth_rate(-100, 50)
        raise AssertionError("Expected NegativeBaseError")
    except NegativeBaseError:
        pass

    try:
        oracle_growth_rate(0, 50)
        raise AssertionError("Expected ZeroDivisionError")
    except ZeroDivisionError:
        pass

    fx_sum = oracle_fx_unit_sum(
        [
            {"value": 100, "unit": "M", "currency": "USD"},
            {"value": 720, "unit": "M", "currency": "CNY"},
            {"value": 100, "unit": "M", "currency": "EUR"},
        ],
        {"CNY_PER_USD": "7.20", "USD_PER_EUR": "1.08"},
        "USD",
        "M",
    )
    assert math.isclose(fx_sum, 308.0, abs_tol=1e-12)

    qtd = oracle_ytd_to_qtd([100, 240, 420])
    assert qtd == [100.0, 140.0, 180.0]
    assert math.isclose(oracle_growth_rate(qtd[1], qtd[2]), 2.0 / 7.0, abs_tol=1e-12)

    ts = oracle_rolling_ts([10.0, 20.0, 30.0, 40.0], window=3)
    assert ts["rolling_mean"][2] == 20.0 and ts["rolling_mean"][3] == 30.0

    port = oracle_portfolio(
        [0.4, 0.35, 0.25],
        [
            [0.02, 0.01, 0.03],
            [0.04, 0.02, 0.01],
            [-0.01, 0.03, 0.02],
            [0.03, 0.02, 0.04],
            [0.01, 0.00, 0.02],
            [0.05, 0.03, 0.01],
        ],
    )
    assert math.isclose(port["expected_return"], 0.127 / 6.0, abs_tol=1e-12)

    q_res = oracle_quantiles_iqr(list(range(1, 26)))
    assert q_res["p50"] == 13.0 and q_res["iqr"] == 12.0

    g_res = oracle_graph_metrics(
        ["A", "B", "C"],
        [{"from": "A", "to": "B", "weight": 2.0}, {"from": "B", "to": "C", "weight": 3.0}],
        {"A": 1.0, "B": 2.0, "C": 4.0},
    )
    assert g_res["one_hop"]["A"] == 4.0 and g_res["two_hop"]["A"] == 24.0

    g50 = oracle_50_entity_graph(
        [
            {"id": "E1", "sector": "S1", "revenue": 100.0, "cogs": 60.0},
            {"id": "E2", "sector": "S1", "revenue": 100.0, "cogs": 80.0},
        ]
    )
    assert math.isclose(g50["market_mean"], 0.3, abs_tol=1e-12) and g50["ranking"] == ["E1", "E2"]

    st, sol = oracle_lp_2d_exact(
        [30, 45],
        [
            ([1, 1], "<=", 50),
            ([2, 1], "<=", 80),
            ([1, 2], "<=", 70),
            ([1, 0], ">=", 0),
            ([0, 1], ">=", 0),
        ],
    )
    assert st == "Optimal" and sol is not None
    assert math.isclose(sol["x1"], 30.0, abs_tol=1e-12)
    assert math.isclose(sol["x2"], 20.0, abs_tol=1e-12)
    assert math.isclose(sol["objective"], 1800.0, abs_tol=1e-12)

    st_inf, sol_inf = oracle_lp_2d_exact(
        [1, 1],
        [([1, 1], "<=", 10), ([1, 0], ">=", 8), ([0, 1], ">=", 5)],
    )
    assert st_inf == "Infeasible" and sol_inf is None

    u_add = oracle_uncertainty_prop("add", 100.0, 2.0, 50.0, 1.0, mode="quadrature")
    assert math.isclose(u_add["value"], 150.0) and math.isclose(u_add["uncertainty"], math.sqrt(5.0), abs_tol=1e-12)

    raw_all = [10.0, 12.0, 14.0, 20.0, 22.0, 30.0, 35.0, 40.0]
    sh1, sh2 = raw_all[:3], raw_all[3:]

    def _shard_stats(xs: list[float]) -> dict[str, float]:
        m = statistics.mean(xs)
        return {"n": len(xs), "mean": m, "m2": sum((v - m) ** 2 for v in xs)}

    merged = oracle_pebay_merge([_shard_stats(sh1), _shard_stats(sh2)])
    assert math.isclose(merged["mean"], statistics.mean(raw_all), abs_tol=1e-12)
    assert math.isclose(merged["variance"], statistics.variance(raw_all), abs_tol=1e-12)

    ols_col = oracle_ols_diagnostics(
        [[1.0, 2.0], [2.0, 4.0], [3.0, 6.0], [4.0, 8.0], [5.0, 10.0]],
        [3.0, 6.0, 9.0, 12.0, 15.0],
    )
    assert not ols_col["applicable"] and "collinear_features" in ols_col["reasons"]

    # Edge verification 1: Unbounded LP & parallel feasible strip LP
    st_ub1, sol_ub1 = oracle_lp_2d_exact([1, 1], [([1, 0], ">=", 0), ([0, 1], ">=", 0)])
    assert st_ub1 == "Unbounded" and sol_ub1 is None
    st_ub2, sol_ub2 = oracle_lp_2d_exact([1, 1], [([1, 1], ">=", 2), ([1, 0], ">=", 0), ([0, 1], ">=", 0)])
    assert st_ub2 == "Unbounded" and sol_ub2 is None
    st_strip_opt, sol_strip_opt = oracle_lp_2d_exact([1, 1], [([1, 1], "<=", 10), ([1, 1], ">=", 5)])
    assert st_strip_opt == "Optimal" and sol_strip_opt is not None and math.isclose(sol_strip_opt["objective"], 10.0, abs_tol=1e-12)
    st_strip_ub, sol_strip_ub = oracle_lp_2d_exact([1, 0], [([1, 1], "<=", 10), ([1, 1], ">=", 5)])
    assert st_strip_ub == "Unbounded" and sol_strip_ub is None
    st_strip_inf, sol_strip_inf = oracle_lp_2d_exact([1, 1], [([1, 1], "<=", 4), ([1, 1], ">=", 5)])
    assert st_strip_inf == "Infeasible" and sol_strip_inf is None

    # Edge verification 2: Small-scale orthogonal OLS features (1e-4) must NOT be misclassified as collinear
    ols_small = oracle_ols_diagnostics(
        [[1e-4, 0.0], [0.0, 1e-4], [-1e-4, 0.0], [0.0, -1e-4], [1e-4, 1e-4]],
        [1.0, 2.0, 3.0, 4.0, 5.0],
        query_x=[0.5e-4, 0.5e-4],
    )
    assert ols_small["applicable"] and "collinear_features" not in ols_small["reasons"] and ols_small["gram_det"] > 0.1
    try:
        oracle_ols_diagnostics([[1.0, 2.0]] * 5, [1.0] * 5, query_x=[1.0])
        raise AssertionError("Expected ValueError for query_x length mismatch")
    except ValueError:
        pass

    # Edge verification 3: oracle_portfolio rejects NaN/Inf inputs
    for bad_num in (float("nan"), float("inf")):
        try:
            oracle_portfolio([0.5, 0.5], [[0.01, bad_num], [0.02, 0.03]])
            raise AssertionError("Expected NonFiniteInputError in oracle_portfolio")
        except NonFiniteInputError:
            pass
