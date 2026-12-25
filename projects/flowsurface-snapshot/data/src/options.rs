//! Options-chain analytics on Deribit-style quotes: dealer gamma and delta
//! exposure, gamma flip, call/put walls, max pain and implied-volatility views.
//!
//! Pricing is Black-76 with a zero rate. Each quote is priced off its own
//! forward (`underlying_price`, falling back to spot when it is missing).

use exchange::UnixMs;
use exchange::options::OptionQuote;

/// Dealer-positioning model behind the exposure figures.
pub const DEALER_ASSUMPTION: &str =
    "Assumes dealers are long calls and short puts; this is a model, not observed positioning.";

const MS_PER_YEAR: f64 = 365.0 * 86_400_000.0;
/// Exposure is quoted per 1% move of the underlying.
const GEX_MOVE: f64 = 0.01;
const GRID_POINTS: usize = 121;
const GRID_LOW: f64 = 0.7;
const GRID_HIGH: f64 = 1.3;
const SQRT_2PI: f64 = 2.506_628_274_631_000_5;

#[derive(Debug, Clone, PartialEq)]
pub struct ExpirySummary {
    pub expiry: UnixMs,
    pub call_oi: f64,
    pub put_oi: f64,
    /// `put_oi / call_oi`, `None` when there is no call open interest.
    pub put_call_ratio: Option<f64>,
    pub atm_iv: Option<f64>,
    pub max_pain: Option<f64>,
    /// Net GEX of this expiry at the given spot, `None` when no quote is usable.
    pub net_gex_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StrikeExposure {
    pub strike: f64,
    pub call_oi: f64,
    pub put_oi: f64,
    pub call_gex_usd: f64,
    /// Negative by construction.
    pub put_gex_usd: f64,
    pub net_gex_usd: f64,
    /// Dealer delta in USD under [`DEALER_ASSUMPTION`]. Positive means dealers
    /// are net long the underlying. Every leg is non-negative under that
    /// convention, so this is always >= 0.
    pub net_dex_usd: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GammaReport {
    pub as_of: UnixMs,
    pub spot: f64,
    /// Ascending by strike.
    pub strikes: Vec<StrikeExposure>,
    pub total_gex_usd: f64,
    pub total_dex_usd: f64,
    pub gamma_flip: Option<f64>,
    pub call_wall: Option<f64>,
    pub put_wall: Option<f64>,
    pub quotes_used: usize,
    pub quotes_without_iv: usize,
    pub oi_excluded: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IvPoint {
    pub strike: f64,
    pub iv: f64,
    pub is_call: bool,
}

/// Standard normal density.
fn norm_pdf(x: f64) -> f64 {
    (-0.5 * x * x).exp() / SQRT_2PI
}

/// Standard normal CDF from the Taylor series
/// `Phi(x) = 1/2 + phi(x) * sum_n x^(2n+1) / (1*3*...*(2n+1))`.
/// Every term has the sign of `x`, so the sum has no cancellation.
fn norm_cdf(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x >= 12.0 {
        return 1.0;
    }
    if x <= -12.0 {
        return 0.0;
    }
    let x2 = x * x;
    let mut term = x;
    let mut sum = x;
    let mut n = 0_u32;
    loop {
        n += 1;
        term *= x2 / (2 * n + 1) as f64;
        sum += term;
        if term.abs() <= 1e-17 * sum.abs() || n >= 2000 {
            break;
        }
    }
    0.5 + norm_pdf(x) * sum
}

fn valid_spot(spot: f64) -> bool {
    spot.is_finite() && spot > 0.0
}

/// A quote with its values sanitised. OI that is not finite or negative becomes 0.
#[derive(Debug, Clone, Copy)]
struct View {
    strike: f64,
    is_call: bool,
    oi: f64,
    iv: Option<f64>,
    forward: f64,
}

fn view(q: &OptionQuote, spot: f64) -> Option<View> {
    if !(q.strike.is_finite() && q.strike > 0.0) {
        return None;
    }
    let oi = if q.open_interest.is_finite() && q.open_interest > 0.0 {
        q.open_interest
    } else {
        0.0
    };
    let iv = q.mark_iv.filter(|v| v.is_finite() && *v > 0.0);
    let forward = q
        .underlying_price
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(spot);
    Some(View {
        strike: q.strike,
        is_call: q.is_call,
        oi,
        iv,
        forward,
    })
}

fn views_for(quotes: &[OptionQuote], expiry: UnixMs, spot: f64) -> Vec<View> {
    quotes
        .iter()
        .filter(|q| q.expiry == expiry)
        .filter_map(|q| view(q, spot))
        .collect()
}

/// Years from `as_of` to `expiry`, or `None` when the expiry is not in the future.
fn years_to(expiry: UnixMs, as_of: UnixMs) -> Option<f64> {
    (expiry.0 > as_of.0).then(|| (expiry.0 - as_of.0) as f64 / MS_PER_YEAR)
}

/// One live, OI-bearing quote with its per-quote Black-76 terms precomputed.
#[derive(Debug, Clone, Copy)]
struct Leg {
    strike: f64,
    is_call: bool,
    oi: f64,
    /// sigma * sqrt(T)
    sigma_t: f64,
    /// ln(F/K) + sigma^2 T / 2, so that d1 = x / sigma_t.
    x: f64,
    /// GEX at moneyness m (forward scaled by m) is `scale * m * phi(d1(m))`.
    scale: f64,
    /// Net GEX at the quote's own forward.
    gex: f64,
    /// Dealer delta in USD at the quote's own forward.
    dex: f64,
}

fn make_leg(v: &View, iv: f64, t: f64) -> Leg {
    let sigma_t = iv * t.sqrt();
    let x = (v.forward / v.strike).ln() + 0.5 * iv * iv * t;
    let d1 = x / sigma_t;
    let sign = if v.is_call { 1.0 } else { -1.0 };
    // gamma * OI * F^2 * 0.01 = sign * 0.01 * OI * F * phi(d1) / (sigma sqrt T)
    let scale = sign * GEX_MOVE * v.oi * v.forward / sigma_t;
    // Dealer delta: long call -> N(d1); short put -> -(N(d1) - 1) = 1 - N(d1).
    let dealer_delta = if v.is_call {
        norm_cdf(d1)
    } else {
        1.0 - norm_cdf(d1)
    };
    Leg {
        strike: v.strike,
        is_call: v.is_call,
        oi: v.oi,
        sigma_t,
        x,
        scale,
        gex: scale * norm_pdf(d1),
        dex: dealer_delta * v.oi * v.forward,
    }
}

struct LegSet {
    legs: Vec<Leg>,
    quotes_without_iv: usize,
    oi_excluded: f64,
}

/// Collects usable legs: not expired, matching `expiry` when given, OI > 0.
/// OI-bearing quotes without a usable IV are counted rather than priced.
fn build_legs(quotes: &[OptionQuote], expiry: Option<UnixMs>, spot: f64, as_of: UnixMs) -> LegSet {
    let mut set = LegSet {
        legs: Vec::new(),
        quotes_without_iv: 0,
        oi_excluded: 0.0,
    };
    for q in quotes {
        if expiry.is_some_and(|e| e != q.expiry) {
            continue;
        }
        let Some(t) = years_to(q.expiry, as_of) else {
            continue;
        };
        let Some(v) = view(q, spot) else {
            continue;
        };
        if v.oi <= 0.0 {
            continue;
        }
        match v.iv {
            Some(iv) => set.legs.push(make_leg(&v, iv, t)),
            None => {
                set.quotes_without_iv += 1;
                set.oi_excluded += v.oi;
            }
        }
    }
    set
}

fn aggregate(legs: &[Leg]) -> Vec<StrikeExposure> {
    let mut sorted: Vec<&Leg> = legs.iter().collect();
    sorted.sort_by(|a, b| a.strike.total_cmp(&b.strike));
    let mut out: Vec<StrikeExposure> = Vec::new();
    for leg in sorted {
        if out.last().is_none_or(|s| s.strike != leg.strike) {
            out.push(StrikeExposure {
                strike: leg.strike,
                call_oi: 0.0,
                put_oi: 0.0,
                call_gex_usd: 0.0,
                put_gex_usd: 0.0,
                net_gex_usd: 0.0,
                net_dex_usd: 0.0,
            });
        }
        if let Some(s) = out.last_mut() {
            if leg.is_call {
                s.call_oi += leg.oi;
                s.call_gex_usd += leg.gex;
            } else {
                s.put_oi += leg.oi;
                s.put_gex_usd += leg.gex;
            }
            s.net_gex_usd = s.call_gex_usd + s.put_gex_usd;
            s.net_dex_usd += leg.dex;
        }
    }
    out
}

/// Moneyness of grid point `i`: 0.7 at i = 0 up to 1.3 at i = 120.
fn grid_moneyness(i: usize) -> f64 {
    GRID_LOW + (GRID_HIGH - GRID_LOW) * i as f64 / (GRID_POINTS - 1) as f64
}

/// Spot price where total GEX changes sign, nearest to `spot`. Every forward is
/// scaled by s / spot over the grid. `None` when there is no sign change.
fn gamma_flip(legs: &[Leg], spot: f64) -> Option<f64> {
    let mut totals = [0.0_f64; GRID_POINTS];
    for (i, total) in totals.iter_mut().enumerate() {
        let m = grid_moneyness(i);
        let ln_m = m.ln();
        *total = legs
            .iter()
            .map(|l| l.scale * m * norm_pdf((l.x + ln_m) / l.sigma_t))
            .sum();
    }
    let price = |i: usize| spot * grid_moneyness(i);
    let mut best: Option<f64> = None;
    for (i, &g) in totals.iter().enumerate() {
        let candidate = if g == 0.0 {
            Some(price(i))
        } else if i + 1 < GRID_POINTS && g * totals[i + 1] < 0.0 {
            let (p0, p1) = (price(i), price(i + 1));
            Some(p0 + (p1 - p0) * g / (g - totals[i + 1]))
        } else {
            None
        };
        if let Some(c) = candidate
            && best.is_none_or(|b| (c - spot).abs() < (b - spot).abs())
        {
            best = Some(c);
        }
    }
    best
}

/// Settlement price that minimises total intrinsic payout over the listed strikes.
/// Ties within a relative 1e-9 go to the strike nearest spot.
fn max_pain(views: &[View], spot: f64) -> Option<f64> {
    let total_oi: f64 = views.iter().map(|v| v.oi).sum();
    if total_oi <= 0.0 {
        return None;
    }
    let mut strikes: Vec<f64> = views.iter().map(|v| v.strike).collect();
    strikes.sort_by(|a, b| a.total_cmp(b));
    strikes.dedup();

    let mut best: Option<(f64, f64)> = None; // (payout, settlement)
    for &s in &strikes {
        let payout: f64 = views
            .iter()
            .map(|v| {
                if v.is_call {
                    v.oi * (s - v.strike).max(0.0)
                } else {
                    v.oi * (v.strike - s).max(0.0)
                }
            })
            .sum();
        best = match best {
            None => Some((payout, s)),
            Some((bp, bs)) => {
                let tol = 1e-9 * bp.abs().max(1.0);
                let nearer = (s - spot).abs() < (bs - spot).abs();
                if payout < bp - tol || ((payout - bp).abs() <= tol && nearer) {
                    Some((payout, s))
                } else {
                    Some((bp, bs))
                }
            }
        };
    }
    best.map(|(_, s)| s)
}

/// Mean IV per strike, ascending by strike.
fn mean_by_strike(mut pts: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut groups: Vec<(f64, f64, f64)> = Vec::new(); // (strike, sum, count)
    for (k, v) in pts {
        match groups.last_mut() {
            Some(last) if last.0 == k => {
                last.1 += v;
                last.2 += 1.0;
            }
            _ => groups.push((k, v, 1.0)),
        }
    }
    groups.into_iter().map(|(k, sum, n)| (k, sum / n)).collect()
}

/// Linear interpolation on an ascending curve at `f`. `None` outside its range.
fn interp_iv(curve: &[(f64, f64)], f: f64) -> Option<f64> {
    let hi = curve.partition_point(|p| p.0 < f);
    if hi < curve.len() && curve[hi].0 == f {
        return Some(curve[hi].1);
    }
    if hi == 0 || hi == curve.len() {
        return None;
    }
    let (k0, v0) = curve[hi - 1];
    let (k1, v1) = curve[hi];
    Some(v0 + (v1 - v0) * (f - k0) / (k1 - k0))
}

/// ATM IV: the expiry's mean forward, interpolated on the per-strike mean of
/// available call/put IVs. OI is not required.
fn atm_iv_of(views: &[View]) -> Option<f64> {
    if views.is_empty() {
        return None;
    }
    let forward = views.iter().map(|v| v.forward).sum::<f64>() / views.len() as f64;
    let points = mean_by_strike(
        views
            .iter()
            .filter_map(|v| v.iv.map(|iv| (v.strike, iv)))
            .collect(),
    );
    interp_iv(&points, forward)
}

/// Expiries strictly after `as_of`, ascending.
pub fn expiries(quotes: &[OptionQuote], as_of: UnixMs) -> Vec<UnixMs> {
    let mut out: Vec<UnixMs> = quotes
        .iter()
        .filter(|q| q.expiry.0 > as_of.0)
        .map(|q| q.expiry)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// One summary per live expiry, ascending. Empty when spot is not usable.
pub fn expiry_summaries(quotes: &[OptionQuote], spot: f64, as_of: UnixMs) -> Vec<ExpirySummary> {
    if !valid_spot(spot) {
        return Vec::new();
    }
    expiries(quotes, as_of)
        .into_iter()
        .map(|expiry| {
            let views = views_for(quotes, expiry, spot);
            let call_oi: f64 = views.iter().filter(|v| v.is_call).map(|v| v.oi).sum();
            let put_oi: f64 = views.iter().filter(|v| !v.is_call).map(|v| v.oi).sum();
            let set = build_legs(quotes, Some(expiry), spot, as_of);
            let net_gex_usd =
                (!set.legs.is_empty()).then(|| set.legs.iter().map(|l| l.gex).sum::<f64>());
            ExpirySummary {
                expiry,
                call_oi,
                put_oi,
                put_call_ratio: (call_oi > 0.0).then(|| put_oi / call_oi),
                atm_iv: atm_iv_of(&views),
                max_pain: max_pain(&views, spot),
                net_gex_usd,
            }
        })
        .collect()
}

/// Dealer gamma and delta exposure for one expiry, or all live expiries when
/// `expiry` is `None`. `None` when spot is not usable or no quote is usable.
pub fn gamma_report(
    quotes: &[OptionQuote],
    expiry: Option<UnixMs>,
    spot: f64,
    as_of: UnixMs,
) -> Option<GammaReport> {
    if !valid_spot(spot) {
        return None;
    }
    let set = build_legs(quotes, expiry, spot, as_of);
    if set.legs.is_empty() {
        return None;
    }
    let strikes = aggregate(&set.legs);

    let mut call_wall: Option<(f64, f64)> = None; // (strike, gex), first strike wins ties
    let mut put_wall: Option<(f64, f64)> = None;
    for s in &strikes {
        if s.call_gex_usd > 0.0 && call_wall.is_none_or(|(_, best)| s.call_gex_usd > best) {
            call_wall = Some((s.strike, s.call_gex_usd));
        }
        if s.put_gex_usd < 0.0 && put_wall.is_none_or(|(_, best)| s.put_gex_usd < best) {
            put_wall = Some((s.strike, s.put_gex_usd));
        }
    }

    Some(GammaReport {
        as_of,
        spot,
        total_gex_usd: strikes.iter().map(|s| s.net_gex_usd).sum(),
        total_dex_usd: strikes.iter().map(|s| s.net_dex_usd).sum(),
        gamma_flip: gamma_flip(&set.legs, spot),
        call_wall: call_wall.map(|(k, _)| k),
        put_wall: put_wall.map(|(k, _)| k),
        quotes_used: set.legs.len(),
        quotes_without_iv: set.quotes_without_iv,
        oi_excluded: set.oi_excluded,
        strikes,
    })
}

/// Out-of-the-money IV per strike for one expiry: puts below spot, calls at or
/// above spot. Ascending by strike. Empty when spot is not usable.
pub fn iv_smile(quotes: &[OptionQuote], expiry: UnixMs, spot: f64) -> Vec<IvPoint> {
    if !valid_spot(spot) {
        return Vec::new();
    }
    let pts: Vec<(f64, f64)> = views_for(quotes, expiry, spot)
        .into_iter()
        .filter(|v| v.is_call == (v.strike >= spot))
        .filter_map(|v| v.iv.map(|iv| (v.strike, iv)))
        .collect();
    mean_by_strike(pts)
        .into_iter()
        .map(|(strike, iv)| IvPoint {
            strike,
            iv,
            is_call: strike >= spot,
        })
        .collect()
}

/// ATM IV per live expiry, ascending. Expiries without a computable ATM IV are
/// omitted. Empty when spot is not usable.
pub fn iv_term_structure(quotes: &[OptionQuote], spot: f64, as_of: UnixMs) -> Vec<(UnixMs, f64)> {
    if !valid_spot(spot) {
        return Vec::new();
    }
    expiries(quotes, as_of)
        .into_iter()
        .filter_map(|expiry| {
            let views = views_for(quotes, expiry, spot);
            atm_iv_of(&views).map(|iv| (expiry, iv))
        })
        .collect()
}

/// Strike / forward grid of the surface.
pub const SURFACE_MONEYNESS: [f64; 11] = [
    0.70, 0.80, 0.85, 0.90, 0.95, 1.00, 1.05, 1.10, 1.15, 1.20, 1.30,
];
/// Index of the 1.00 cell in [`SURFACE_MONEYNESS`].
const ATM_CELL: usize = 5;
/// Log-moneyness tolerance for a grid point that sits on a listed strike.
const EDGE_EPS: f64 = 1e-9;

#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceRow {
    pub expiry: UnixMs,
    pub years: f64,
    pub forward: f64,
    /// IV per [`SURFACE_MONEYNESS`] point, `None` outside the quoted strikes.
    pub iv: [Option<f64>; SURFACE_MONEYNESS.len()],
    pub atm_iv: Option<f64>,
    pub risk_reversal_25d: Option<f64>,
    pub butterfly_25d: Option<f64>,
    /// Distinct strikes in the OTM curve.
    pub strikes_used: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VolSurface {
    pub as_of: UnixMs,
    /// Ascending by expiry.
    pub rows: Vec<SurfaceRow>,
    /// Min and max over all cells.
    pub iv_range: Option<(f64, f64)>,
}

/// One IV per strike, ascending: the OTM quote (puts below the forward, calls at
/// or above it), falling back to the other side where the OTM side has no IV.
fn otm_curve(views: &[View], forward: f64) -> Vec<(f64, f64)> {
    let mut otm = Vec::new();
    let mut itm = Vec::new();
    for v in views {
        let Some(iv) = v.iv else {
            continue;
        };
        if v.is_call == (v.strike >= forward) {
            otm.push((v.strike, iv));
        } else {
            itm.push((v.strike, iv));
        }
    }
    let mut curve = mean_by_strike(otm);
    let mut fallback = mean_by_strike(itm);
    // `curve` must stay sorted while it is searched.
    fallback.retain(|(k, _)| curve.binary_search_by(|p| p.0.total_cmp(k)).is_err());
    curve.append(&mut fallback);
    curve.sort_by(|a, b| a.0.total_cmp(&b.0));
    curve
}

/// Linear interpolation of total variance on an ascending `(log-moneyness, w)`
/// curve at `x`. `None` outside its range; a point within `EDGE_EPS` is exact.
fn interp_variance(pts: &[(f64, f64)], x: f64) -> Option<f64> {
    let hi = pts.partition_point(|p| p.0 < x - EDGE_EPS);
    if hi == pts.len() {
        return None;
    }
    let (x1, w1) = pts[hi];
    if x1 - x <= EDGE_EPS {
        return Some(w1);
    }
    if hi == 0 {
        return None;
    }
    let (x0, w0) = pts[hi - 1];
    Some(w0 + (w1 - w0) * (x - x0) / (x1 - x0))
}

/// IV on the grid for one expiry with `t` years to expiry.
fn surface_cells(
    curve: &[(f64, f64)],
    forward: f64,
    t: f64,
) -> [Option<f64>; SURFACE_MONEYNESS.len()] {
    let pts: Vec<(f64, f64)> = curve
        .iter()
        .map(|&(k, iv)| ((k / forward).ln(), iv * iv * t))
        .collect();
    let mut cells = [None; SURFACE_MONEYNESS.len()];
    for (cell, m) in cells.iter_mut().zip(SURFACE_MONEYNESS) {
        *cell = interp_variance(&pts, m.ln())
            .map(|w| (w / t).sqrt())
            .filter(|v| v.is_finite());
    }
    cells
}

/// IV where N(d1) reaches `target` between curve points `i` and `i + 1`.
fn cross(curve: &[(f64, f64)], nd1: &[f64], i: usize, target: f64) -> Option<f64> {
    let (na, nb) = (nd1[i], nd1[i + 1]);
    let (ia, ib) = (curve[i].1, curve[i + 1].1);
    if na == target {
        return Some(ia);
    }
    if nb == target {
        return Some(ib);
    }
    ((na - target) * (nb - target) < 0.0).then(|| ia + (ib - ia) * (target - na) / (nb - na))
}

/// Forward 25-delta call and put IVs. The call is where N(d1) = 0.25 and the put
/// where N(d1) = 0.75, found by scanning adjacent pairs outward from the forward.
fn delta_25(curve: &[(f64, f64)], forward: f64, t: f64) -> (Option<f64>, Option<f64>) {
    let n = curve.len();
    if n < 2 {
        return (None, None);
    }
    let nd1: Vec<f64> = curve
        .iter()
        .map(|&(k, iv)| {
            let d1 = ((forward / k).ln() + 0.5 * iv * iv * t) / (iv * t.sqrt());
            norm_cdf(d1)
        })
        .collect();
    // First strike at or above the forward.
    let c0 = curve.partition_point(|p| p.0 < forward);
    let call = (c0.saturating_sub(1)..n - 1).find_map(|i| cross(curve, &nd1, i, 0.25));
    let put_top = c0.checked_sub(1).map(|i| i.min(n - 2));
    let put = put_top
        .and_then(|top| (0..=top).rev().find_map(|i| cross(curve, &nd1, i, 0.75)))
        // At a high total variance this strike lies above the forward.
        .or_else(|| (c0..n - 1).find_map(|i| cross(curve, &nd1, i, 0.75)));
    (call, put)
}

/// Implied-volatility surface on the [`SURFACE_MONEYNESS`] grid, one row per live
/// expiry. Cells are never extrapolated. `None` when spot is not usable or no
/// expiry has a cell.
pub fn vol_surface(quotes: &[OptionQuote], spot: f64, as_of: UnixMs) -> Option<VolSurface> {
    if !valid_spot(spot) {
        return None;
    }
    let rows: Vec<SurfaceRow> = expiries(quotes, as_of)
        .into_iter()
        .filter_map(|expiry| {
            let t = years_to(expiry, as_of)?;
            let views = views_for(quotes, expiry, spot);
            if views.is_empty() {
                return None;
            }
            let forward = views.iter().map(|v| v.forward).sum::<f64>() / views.len() as f64;
            let curve = otm_curve(&views, forward);
            let iv = surface_cells(&curve, forward, t);
            if iv.iter().all(Option::is_none) {
                return None;
            }
            let atm_iv = iv[ATM_CELL];
            let (call25, put25) = delta_25(&curve, forward, t);
            let butterfly_25d = match (call25, put25, atm_iv) {
                (Some(c), Some(p), Some(a)) => Some((c + p) / 2.0 - a),
                _ => None,
            };
            Some(SurfaceRow {
                expiry,
                years: t,
                forward,
                iv,
                atm_iv,
                risk_reversal_25d: call25.zip(put25).map(|(c, p)| c - p),
                butterfly_25d,
                strikes_used: curve.len(),
            })
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    let iv_range = rows.iter().flat_map(|r| r.iv.iter().flatten()).fold(
        None,
        |acc: Option<(f64, f64)>, &v| {
            Some(match acc {
                None => (v, v),
                Some((lo, hi)) => (lo.min(v), hi.max(v)),
            })
        },
    );
    Some(VolSurface {
        as_of,
        rows,
        iv_range,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: u64 = 86_400_000;
    const AS_OF: UnixMs = UnixMs(1_000_000_000_000);
    const Y1: UnixMs = UnixMs(1_000_000_000_000 + 365 * DAY_MS);
    const Y2: UnixMs = UnixMs(1_000_000_000_000 + 730 * DAY_MS);
    const PAST: UnixMs = UnixMs(1_000_000_000_000 - DAY_MS);

    fn q(
        expiry: UnixMs,
        strike: f64,
        is_call: bool,
        oi: f64,
        iv: Option<f64>,
        und: Option<f64>,
    ) -> OptionQuote {
        OptionQuote {
            instrument: format!("TEST-{strike}-{}", if is_call { "C" } else { "P" }),
            expiry,
            strike,
            is_call,
            open_interest: oi,
            mark_iv: iv,
            underlying_price: und,
        }
    }

    fn assert_close(actual: f64, expected: f64, tol: f64) {
        assert!(
            (actual - expected).abs() <= tol,
            "expected {expected}, got {actual} (tol {tol})"
        );
    }

    /// Reference call delta in Black-76 with zero rate, for test cross-checks.
    fn ref_call_delta(f: f64, k: f64, iv: f64, t: f64) -> f64 {
        let d1 = ((f / k).ln() + 0.5 * iv * iv * t) / (iv * t.sqrt());
        norm_cdf(d1)
    }

    fn ref_gamma(f: f64, k: f64, iv: f64, t: f64) -> f64 {
        let d1 = ((f / k).ln() + 0.5 * iv * iv * t) / (iv * t.sqrt());
        norm_pdf(d1) / (f * iv * t.sqrt())
    }

    #[test]
    fn norm_cdf_matches_reference_values() {
        let cases = [
            (0.0, 0.5),
            (0.5, 0.691_462_461_3),
            (1.0, 0.841_344_746_1),
            (1.96, 0.975_002_104_9),
            (2.0, 0.977_249_868_1),
            (3.0, 0.998_650_102),
            (-1.0, 0.158_655_253_9),
            (-3.0, 0.001_349_898_03),
        ];
        for (x, expected) in cases {
            assert_close(norm_cdf(x), expected, 1e-7);
        }
    }

    #[test]
    fn norm_cdf_is_symmetric_and_bounded() {
        for x in [0.1, 0.7, 1.3, 2.5, 4.0, 8.0] {
            assert_close(norm_cdf(x) + norm_cdf(-x), 1.0, 1e-14);
        }
        assert_eq!(norm_cdf(20.0), 1.0);
        assert_eq!(norm_cdf(-20.0), 0.0);
    }

    #[test]
    fn norm_pdf_at_zero() {
        assert_close(norm_pdf(0.0), 0.398_942_280_4, 1e-9);
    }

    #[test]
    fn gamma_matches_finite_difference_of_delta() {
        // F = K = 100, sigma = 0.2, T = 1: d1 = 0.1, gamma = phi(0.1) / 20.
        let (k, iv, t) = (100.0, 0.2, 1.0);
        let h = 0.01;
        let fd =
            (ref_call_delta(100.0 + h, k, iv, t) - ref_call_delta(100.0 - h, k, iv, t)) / (2.0 * h);
        assert_close(ref_gamma(100.0, k, iv, t), 0.019_847_63, 1e-7);
        assert_close(ref_gamma(100.0, k, iv, t), fd, 1e-6);
    }

    #[test]
    fn report_gex_matches_hand_value() {
        // gamma 0.01984763 * OI 1000 * F^2 * 0.01 = 1984.7627
        let quotes = [q(Y1, 100.0, true, 1000.0, Some(0.2), Some(100.0))];
        let r = gamma_report(&quotes, None, 100.0, AS_OF).unwrap();
        assert_close(r.strikes[0].call_gex_usd, 1984.7627, 1e-3);
        assert_close(r.total_gex_usd, 1984.7627, 1e-3);
        // Dealer delta of a long call: N(0.1) * OI * F.
        assert_close(
            r.strikes[0].net_dex_usd,
            0.539_827_837 * 1000.0 * 100.0,
            1e-2,
        );
    }

    #[test]
    fn put_call_symmetry_at_same_strike() {
        let quotes = [
            q(Y1, 100.0, true, 1000.0, Some(0.2), Some(100.0)),
            q(Y1, 100.0, false, 1000.0, Some(0.2), Some(100.0)),
        ];
        let r = gamma_report(&quotes, None, 100.0, AS_OF).unwrap();
        let s = &r.strikes[0];
        assert_close(s.put_gex_usd, -s.call_gex_usd, 1e-9);
        assert_close(s.net_gex_usd, 0.0, 1e-9);
        assert!(s.put_gex_usd < 0.0 && s.call_gex_usd > 0.0);
        // Put delta = call delta - 1, so the pair's dealer delta is OI * F.
        assert_close(s.net_dex_usd, 1000.0 * 100.0, 1e-6);
        // Put leg alone: (1 - N(0.1)) * OI * F.
        let put_only = [q(Y1, 100.0, false, 1000.0, Some(0.2), Some(100.0))];
        let p = gamma_report(&put_only, None, 100.0, AS_OF).unwrap();
        assert_close(
            p.strikes[0].net_dex_usd,
            0.460_172_163 * 1000.0 * 100.0,
            1e-2,
        );
    }

    #[test]
    fn gamma_flip_is_a_zero_of_total_gex() {
        // Calls far above spot, puts far below: net GEX is positive at spot
        // and turns negative once the forward falls.
        let quotes = [
            q(Y1, 110.0, true, 1000.0, Some(0.2), Some(100.0)),
            q(Y1, 90.0, false, 1000.0, Some(0.2), Some(100.0)),
        ];
        let r = gamma_report(&quotes, None, 100.0, AS_OF).unwrap();
        assert!(r.total_gex_usd > 0.0);
        let flip = r.gamma_flip.expect("sign change expected");
        assert!(flip > 70.0 && flip < 100.0, "flip {flip}");

        // Re-price every forward at the flip: total GEX should be ~0.
        let moved: Vec<OptionQuote> = quotes
            .iter()
            .map(|x| OptionQuote {
                underlying_price: Some(flip),
                ..x.clone()
            })
            .collect();
        let at_flip = gamma_report(&moved, None, 100.0, AS_OF).unwrap();
        assert!(
            at_flip.total_gex_usd.abs() < 5.0,
            "{}",
            at_flip.total_gex_usd
        );
    }

    #[test]
    fn no_flip_when_sign_never_changes() {
        let quotes = [
            q(Y1, 100.0, true, 1000.0, Some(0.2), Some(100.0)),
            q(Y1, 110.0, true, 500.0, Some(0.3), Some(100.0)),
        ];
        let r = gamma_report(&quotes, None, 100.0, AS_OF).unwrap();
        assert_eq!(r.gamma_flip, None);
    }

    #[test]
    fn walls_pick_largest_call_and_most_negative_put() {
        let quotes = [
            q(Y1, 100.0, true, 500.0, Some(0.2), Some(100.0)),
            q(Y1, 110.0, true, 1000.0, Some(0.2), Some(100.0)),
            q(Y1, 90.0, false, 1000.0, Some(0.2), Some(100.0)),
            q(Y1, 100.0, false, 200.0, Some(0.2), Some(100.0)),
        ];
        let r = gamma_report(&quotes, None, 100.0, AS_OF).unwrap();
        // call GEX: 100 -> ~992, 110 -> ~1858.  put GEX: 90 -> ~-1639, 100 -> ~-397.
        assert_eq!(r.call_wall, Some(110.0));
        assert_eq!(r.put_wall, Some(90.0));
    }

    #[test]
    fn walls_are_none_without_that_side() {
        let puts = [q(Y1, 90.0, false, 1000.0, Some(0.2), Some(100.0))];
        let r = gamma_report(&puts, None, 100.0, AS_OF).unwrap();
        assert_eq!(r.call_wall, None);
        assert_eq!(r.put_wall, Some(90.0));
    }

    #[test]
    fn max_pain_minimises_intrinsic_payout() {
        // Calls: 90 x100, 110 x100. Puts: 100 x100, 110 x50.
        // Payout at 90 = 2000, at 100 = 1500, at 110 = 2000. Max pain = 100.
        let quotes = [
            q(Y1, 90.0, true, 100.0, Some(0.5), Some(100.0)),
            q(Y1, 110.0, true, 100.0, Some(0.5), Some(100.0)),
            q(Y1, 100.0, false, 100.0, Some(0.5), Some(100.0)),
            q(Y1, 110.0, false, 50.0, Some(0.5), Some(100.0)),
        ];
        let s = expiry_summaries(&quotes, 105.0, AS_OF);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].max_pain, Some(100.0));
        assert_close(s[0].call_oi, 200.0, 1e-12);
        assert_close(s[0].put_oi, 150.0, 1e-12);
        assert_close(s[0].put_call_ratio.unwrap(), 0.75, 1e-12);
    }

    #[test]
    fn exclusions_are_counted_correctly() {
        let quotes = [
            // Used; underlying missing, so the forward falls back to spot.
            q(Y1, 100.0, true, 1000.0, Some(0.2), None),
            // OI = 0: skipped entirely.
            q(Y1, 100.0, true, 0.0, Some(0.2), Some(100.0)),
            // OI with no IV.
            q(Y1, 100.0, false, 500.0, None, Some(100.0)),
            // OI with IV of zero.
            q(Y1, 90.0, false, 300.0, Some(0.0), Some(100.0)),
            // OI with NaN IV.
            q(Y1, 95.0, false, 200.0, Some(f64::NAN), Some(100.0)),
            // OI with negative IV.
            q(Y1, 110.0, false, 250.0, Some(-0.1), Some(100.0)),
            // Expired (expiry == as_of): silently excluded.
            q(AS_OF, 100.0, true, 400.0, Some(0.2), Some(100.0)),
        ];
        let r = gamma_report(&quotes, None, 100.0, AS_OF).unwrap();
        assert_eq!(r.quotes_used, 1);
        assert_eq!(r.quotes_without_iv, 4);
        assert_close(r.oi_excluded, 1250.0, 1e-12);
        assert_eq!(r.strikes.len(), 1);
        assert_close(r.strikes[0].call_gex_usd, 1984.7627, 1e-3);
        assert_close(r.strikes[0].call_oi, 1000.0, 1e-12);
    }

    #[test]
    fn expired_expiries_are_excluded() {
        let quotes = [
            q(PAST, 100.0, true, 1000.0, Some(0.2), Some(100.0)),
            q(Y1, 100.0, true, 10.0, Some(0.2), Some(100.0)),
        ];
        assert_eq!(expiries(&quotes, AS_OF), vec![Y1]);
        assert_eq!(expiry_summaries(&quotes, 100.0, AS_OF).len(), 1);
        let only_expired = gamma_report(&quotes, Some(PAST), 100.0, AS_OF);
        assert!(only_expired.is_none());
    }

    #[test]
    fn invalid_spot_or_no_usable_quote_returns_none() {
        let quotes = [q(Y1, 100.0, true, 1000.0, Some(0.2), Some(100.0))];
        assert!(gamma_report(&quotes, None, 0.0, AS_OF).is_none());
        assert!(gamma_report(&quotes, None, -1.0, AS_OF).is_none());
        assert!(gamma_report(&quotes, None, f64::NAN, AS_OF).is_none());
        assert!(gamma_report(&quotes, None, f64::INFINITY, AS_OF).is_none());
        let zero_oi = [q(Y1, 100.0, true, 0.0, Some(0.2), Some(100.0))];
        assert!(gamma_report(&zero_oi, None, 100.0, AS_OF).is_none());
        assert!(expiry_summaries(&quotes, 0.0, AS_OF).is_empty());
        assert!(iv_smile(&quotes, Y1, f64::NAN).is_empty());
        assert!(iv_term_structure(&quotes, -5.0, AS_OF).is_empty());
    }

    #[test]
    fn expiry_filter_and_strike_aggregation() {
        let quotes = [
            q(Y1, 100.0, true, 1000.0, Some(0.2), Some(100.0)),
            q(Y2, 100.0, true, 1000.0, Some(0.2), Some(100.0)),
        ];
        let one = gamma_report(&quotes, Some(Y2), 100.0, AS_OF).unwrap();
        assert_eq!(one.quotes_used, 1);
        let all = gamma_report(&quotes, None, 100.0, AS_OF).unwrap();
        assert_eq!(all.strikes.len(), 1);
        assert_close(all.strikes[0].call_oi, 2000.0, 1e-12);
        let y1 = gamma_report(&quotes, Some(Y1), 100.0, AS_OF).unwrap();
        assert_close(
            all.total_gex_usd,
            one.total_gex_usd + y1.total_gex_usd,
            1e-6,
        );
    }

    #[test]
    fn iv_smile_uses_out_of_the_money_side() {
        let quotes = [
            q(Y1, 90.0, false, 1.0, Some(0.60), Some(100.0)),
            q(Y1, 90.0, true, 1.0, Some(0.50), Some(100.0)),
            q(Y1, 95.0, false, 1.0, Some(0.55), Some(100.0)),
            q(Y1, 100.0, false, 1.0, Some(0.45), Some(100.0)),
            q(Y1, 100.0, true, 1.0, Some(0.44), Some(100.0)),
            q(Y1, 110.0, true, 1.0, Some(0.40), Some(100.0)),
        ];
        let smile = iv_smile(&quotes, Y1, 100.0);
        let got: Vec<(f64, f64, bool)> =
            smile.iter().map(|p| (p.strike, p.iv, p.is_call)).collect();
        assert_eq!(
            got,
            vec![
                (90.0, 0.60, false),
                (95.0, 0.55, false),
                (100.0, 0.44, true),
                (110.0, 0.40, true),
            ]
        );
    }

    #[test]
    fn atm_iv_and_term_structure_interpolate() {
        // Y1: strike 90 mean IV = (0.4 + 0.6) / 2 = 0.5; strike 110 IV = 0.7.
        // Forward 100 sits halfway, so ATM = 0.6.
        // Y2: strike 100 IV = 0.8.
        let quotes = [
            q(Y1, 90.0, true, 1.0, Some(0.4), Some(100.0)),
            q(Y1, 90.0, false, 1.0, Some(0.6), Some(100.0)),
            q(Y1, 110.0, true, 1.0, Some(0.7), Some(100.0)),
            q(Y2, 100.0, true, 1.0, Some(0.8), Some(100.0)),
        ];
        let ts = iv_term_structure(&quotes, 100.0, AS_OF);
        assert_eq!(ts.len(), 2);
        assert_eq!(ts[0].0, Y1);
        assert_close(ts[0].1, 0.6, 1e-12);
        assert_eq!(ts[1].0, Y2);
        assert_close(ts[1].1, 0.8, 1e-12);

        let s = expiry_summaries(&quotes, 100.0, AS_OF);
        assert_close(s[0].atm_iv.unwrap(), 0.6, 1e-12);
        assert_close(s[1].atm_iv.unwrap(), 0.8, 1e-12);
    }

    #[test]
    fn performance_1500_quotes() {
        let mut quotes = Vec::new();
        for expiry in [Y1, Y2, UnixMs(AS_OF.0 + 1095 * DAY_MS)] {
            for i in 0..250 {
                let strike = 50.0 + i as f64 * 1.0;
                let iv = 0.4 + (i % 7) as f64 * 0.01;
                quotes.push(q(expiry, strike, true, 10.0 + i as f64, Some(iv), None));
                quotes.push(q(expiry, strike, false, 12.0 + i as f64, Some(iv), None));
            }
        }
        assert_eq!(quotes.len(), 1500);
        let start = std::time::Instant::now();
        let r = gamma_report(&quotes, None, 150.0, AS_OF).unwrap();
        let elapsed = start.elapsed();
        eprintln!("gamma_report on 1500 quotes: {elapsed:?}");
        assert_eq!(r.quotes_used, 1500);
        assert!(elapsed.as_millis() < 2000);
    }

    /// Calls and puts at each strike with the same IV, underlying 100.
    fn chain(expiry: UnixMs, strikes: &[f64], iv: impl Fn(f64) -> f64) -> Vec<OptionQuote> {
        strikes
            .iter()
            .flat_map(|&k| {
                [
                    q(expiry, k, true, 1.0, Some(iv(k)), Some(100.0)),
                    q(expiry, k, false, 1.0, Some(iv(k)), Some(100.0)),
                ]
            })
            .collect()
    }

    /// Strikes 50, 60, ..., 200.
    fn wide_strikes() -> Vec<f64> {
        (5..=20).map(|i| f64::from(i) * 10.0).collect()
    }

    #[test]
    fn surface_flat_smile_is_flat() {
        let quotes = chain(Y1, &wide_strikes(), |_| 0.5);
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        assert_eq!(s.rows.len(), 1);
        let row = &s.rows[0];
        assert_close(row.years, 1.0, 1e-12);
        assert_close(row.forward, 100.0, 1e-12);
        assert_eq!(row.strikes_used, 16);
        for cell in row.iv {
            assert_close(cell.unwrap(), 0.5, 1e-12);
        }
        assert_close(row.atm_iv.unwrap(), 0.5, 1e-12);
        assert_close(row.risk_reversal_25d.unwrap(), 0.0, 1e-12);
        assert_close(row.butterfly_25d.unwrap(), 0.0, 1e-12);
        assert_close(s.iv_range.unwrap().0, 0.5, 1e-12);
        assert_close(s.iv_range.unwrap().1, 0.5, 1e-12);
    }

    #[test]
    fn surface_linear_skew_gives_negative_risk_reversal() {
        // iv(K) = 0.6 - 0.001 (K - 100): puts are richer. Reference values from an
        // independent Python run of the same scan: call25 at 160-170 (IV 0.5344302),
        // put25 at 70-80 (IV 0.6202339).
        let quotes = chain(Y1, &wide_strikes(), |k| 0.6 - 0.001 * (k - 100.0));
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        let row = &s.rows[0];
        assert_close(row.risk_reversal_25d.unwrap(), -0.085_803_647_6, 1e-9);
        assert!(row.risk_reversal_25d.unwrap() < 0.0);
        assert_close(row.atm_iv.unwrap(), 0.6, 1e-12);
    }

    #[test]
    fn surface_cells_outside_listed_strikes_are_none() {
        let quotes = chain(Y1, &[95.0, 105.0], |_| 0.5);
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        let row = &s.rows[0];
        let expected = [
            false, false, false, false, true, true, true, false, false, false, false,
        ];
        for (i, cell) in row.iv.iter().enumerate() {
            assert_eq!(cell.is_some(), expected[i], "cell {i}");
        }
        assert_eq!(row.risk_reversal_25d, None);
        assert_eq!(row.butterfly_25d, None);
    }

    #[test]
    fn surface_single_strike_expiry() {
        let quotes = [q(Y1, 100.0, true, 1.0, Some(0.4), Some(100.0))];
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        let row = &s.rows[0];
        assert_eq!(row.strikes_used, 1);
        for (i, cell) in row.iv.iter().enumerate() {
            assert_eq!(cell.is_some(), i == ATM_CELL, "cell {i}");
        }
        assert_close(row.atm_iv.unwrap(), 0.4, 1e-12);
        assert_eq!(row.risk_reversal_25d, None);
        assert_eq!(s.iv_range, Some((0.4, 0.4)));
    }

    #[test]
    fn surface_expired_expiries_are_left_out() {
        let mut quotes = chain(PAST, &[100.0], |_| 0.9);
        quotes.extend(chain(AS_OF, &[100.0], |_| 0.9));
        assert!(vol_surface(&quotes, 100.0, AS_OF).is_none());
        quotes.extend(chain(Y1, &[100.0], |_| 0.4));
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        assert_eq!(s.rows.len(), 1);
        assert_eq!(s.rows[0].expiry, Y1);
    }

    #[test]
    fn surface_ignores_missing_and_invalid_ivs() {
        let base = chain(Y1, &wide_strikes(), |_| 0.5);
        let mut noisy = base.clone();
        noisy.push(q(Y1, 90.0, false, 1.0, None, Some(100.0)));
        noisy.push(q(Y1, 110.0, true, 1.0, Some(f64::NAN), Some(100.0)));
        noisy.push(q(Y1, 120.0, true, 1.0, Some(0.0), Some(100.0)));
        noisy.push(q(Y1, 130.0, false, 1.0, Some(-0.2), Some(100.0)));
        noisy.push(q(Y1, 95.0, false, 1.0, Some(f64::NAN), Some(100.0)));
        noisy.push(q(Y1, 300.0, true, 1.0, None, Some(100.0)));
        assert_eq!(
            vol_surface(&noisy, 100.0, AS_OF),
            vol_surface(&base, 100.0, AS_OF)
        );
    }

    #[test]
    fn surface_prefers_otm_side_and_falls_back() {
        let quotes = [
            q(Y1, 80.0, false, 1.0, Some(0.3), Some(100.0)),
            // Put at 90 has no IV, so the call at 90 (in the money) is used.
            q(Y1, 90.0, false, 1.0, None, Some(100.0)),
            q(Y1, 90.0, true, 1.0, Some(0.5), Some(100.0)),
            // The OTM call at 100 wins over the ITM put at 100.
            q(Y1, 100.0, true, 1.0, Some(0.3), Some(100.0)),
            q(Y1, 100.0, false, 1.0, Some(0.9), Some(100.0)),
            q(Y1, 110.0, true, 1.0, Some(0.3), Some(100.0)),
            q(Y1, 120.0, true, 1.0, Some(0.3), Some(100.0)),
        ];
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        let row = &s.rows[0];
        assert_eq!(row.strikes_used, 5);
        assert_close(row.iv[1].unwrap(), 0.3, 1e-12);
        assert_close(row.iv[3].unwrap(), 0.5, 1e-12);
        assert_close(row.atm_iv.unwrap(), 0.3, 1e-12);
    }

    #[test]
    fn surface_fallback_never_duplicates_a_strike() {
        // Both sides are quoted at every strike, but three low puts have no IV.
        let mut quotes = Vec::new();
        for i in 0..31 {
            let strike = 50.0 + 5.0 * f64::from(i);
            let put_iv = (i >= 3).then_some(if strike < 100.0 { 0.5 } else { 0.9 });
            let call_iv = if strike < 100.0 { 0.9 } else { 0.5 };
            quotes.push(q(Y1, strike, false, 1.0, put_iv, Some(100.0)));
            quotes.push(q(Y1, strike, true, 1.0, Some(call_iv), Some(100.0)));
        }
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        assert_eq!(s.rows[0].strikes_used, 31);
        for iv in s.rows[0].iv {
            assert_close(iv.unwrap(), 0.5, 1e-12);
        }
    }

    #[test]
    fn surface_finds_a_25_delta_put_above_the_forward() {
        // sigma sqrt(T) = 1.5 puts the 25-delta put strike near 1.12 F.
        let quotes: Vec<_> = (0..40)
            .map(|i| 20.0 * 1.15_f64.powi(i))
            .map(|k| q(Y1, k, k >= 100.0, 1.0, Some(1.5), Some(100.0)))
            .collect();
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        assert_close(s.rows[0].risk_reversal_25d.unwrap(), 0.0, 1e-12);
        assert_close(s.rows[0].butterfly_25d.unwrap(), 0.0, 1e-12);
    }

    #[test]
    fn surface_total_variance_interpolation_matches_hand_value() {
        // Puts 90 @ 0.2 and calls 110 @ 0.4, F = 100, T = 1. The 1.00 cell sits at
        // log-moneyness 0, a fraction 0.525042 of the way from ln(0.9) to ln(1.1).
        // w = 0.04 + 0.12 * 0.525042 = 0.103005, so iv = sqrt(w) = 0.320944.
        // Linear interpolation of IV would give 0.305008 instead.
        let quotes = [
            q(Y1, 90.0, false, 1.0, Some(0.2), Some(100.0)),
            q(Y1, 110.0, true, 1.0, Some(0.4), Some(100.0)),
        ];
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        let row = &s.rows[0];
        assert_close(row.atm_iv.unwrap(), 0.320_943_956_911_481_1, 1e-9);
        assert_close(row.iv[3].unwrap(), 0.2, 1e-12);
        assert_close(row.iv[7].unwrap(), 0.4, 1e-12);
        assert_eq!(row.iv[2], None);
        assert_eq!(row.iv[8], None);
    }

    #[test]
    fn surface_iv_range_spans_all_cells() {
        let quotes = [
            q(Y1, 90.0, false, 1.0, Some(0.2), Some(100.0)),
            q(Y1, 110.0, true, 1.0, Some(0.4), Some(100.0)),
            q(Y2, 100.0, true, 1.0, Some(0.7), Some(100.0)),
        ];
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        let (lo, hi) = s.iv_range.unwrap();
        assert_close(lo, 0.2, 1e-12);
        assert_close(hi, 0.7, 1e-12);
    }

    #[test]
    fn surface_rows_are_sorted_by_expiry() {
        let mut quotes = chain(Y2, &wide_strikes(), |_| 0.6);
        quotes.extend(chain(Y1, &wide_strikes(), |_| 0.5));
        let s = vol_surface(&quotes, 100.0, AS_OF).unwrap();
        assert_eq!(s.rows.len(), 2);
        assert_eq!(s.rows[0].expiry, Y1);
        assert_eq!(s.rows[1].expiry, Y2);
        assert_close(s.rows[0].years, 1.0, 1e-12);
        assert_close(s.rows[1].years, 2.0, 1e-12);
        assert_close(s.rows[0].atm_iv.unwrap(), 0.5, 1e-12);
        assert_close(s.rows[1].atm_iv.unwrap(), 0.6, 1e-12);
        assert_eq!(s.as_of, AS_OF);
    }

    #[test]
    fn surface_invalid_spot_or_no_cells_returns_none() {
        let quotes = chain(Y1, &wide_strikes(), |_| 0.5);
        assert!(vol_surface(&quotes, f64::NAN, AS_OF).is_none());
        assert!(vol_surface(&quotes, 0.0, AS_OF).is_none());
        let far = chain(Y1, &[300.0], |_| 0.5);
        assert!(vol_surface(&far, 100.0, AS_OF).is_none());
    }
}
