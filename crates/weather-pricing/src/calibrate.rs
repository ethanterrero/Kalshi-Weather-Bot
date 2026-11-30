//! Out-of-sample calibration of a nowcast probability.
//!
//! The fit itself lives in `fairvalue-replay`. This module is the pure
//! math that replay freezes and the bot then applies:
//!
//! * Platt scaling on the logit of the raw nowcast,
//! * a shrink of that calibrated probability toward the market mid,
//! * a minimum |blend − mid| before a residual is allowed to trade,
//! * the minute-coverage rule for gappy ASOS files.
//!
//! None of these functions look at a date. The caller decides which rows
//! are training rows. [`PUBLISHED`] is the map `fairvalue-replay` fit on
//! days before 2026-11-16.

/// Below this fraction of elapsed minutes, the running extreme is not
/// a trade. A gap can hide the high or the low.
pub const COVERAGE_SKIP: f64 = 0.50;
/// Below this, and at or above [`COVERAGE_SKIP`], the nowcast still
/// prices but with a wider open-tail σ and a lower cap on `p_final`.
pub const COVERAGE_WIDEN: f64 = 0.80;

/// What to do with a station-day whose minute file is incomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageClass {
    /// Coverage under [`COVERAGE_SKIP`]. Do not trade the nowcast.
    Skip,
    /// Coverage under [`COVERAGE_WIDEN`]. Widen σ and cap `p_final`.
    Widen,
    /// Enough of the climate day is in the file to trust the extreme.
    Trust,
}

pub fn classify_coverage(coverage: f64) -> CoverageClass {
    if coverage < COVERAGE_SKIP {
        CoverageClass::Skip
    } else if coverage < COVERAGE_WIDEN {
        CoverageClass::Widen
    } else {
        CoverageClass::Trust
    }
}

/// `a` and `b` in `sigmoid(a * logit(p) + b)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlattMap {
    pub slope: f64,
    pub intercept: f64,
}

impl PlattMap {
    pub const IDENTITY: Self = Self {
        slope: 1.0,
        intercept: 0.0,
    };
}

pub fn logit(p: f64) -> f64 {
    let p = p.clamp(1e-4, 1.0 - 1e-4);
    (p / (1.0 - p)).ln()
}

pub fn sigmoid(z: f64) -> f64 {
    if z >= 0.0 {
        let e = (-z).exp();
        1.0 / (1.0 + e)
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}

/// Apply a fitted Platt map. Identity `(1, 0)` returns `p`.
pub fn apply_platt(p: f64, map: PlattMap) -> f64 {
    sigmoid(map.slope * logit(p) + map.intercept).clamp(1e-4, 1.0 - 1e-4)
}

/// Maximum-likelihood Platt map on `(raw probability, outcome)` rows.
///
/// `outcome` is 1.0 or 0.0. Fewer than 50 rows, or a Hessian that does
/// not move, returns the identity map. Slope is clamped to `[0.25, 2.5]`
/// and the intercept to `[-2, 2]`, so a small sample cannot flip the
/// probability.
pub fn fit_platt(rows: &[(f64, f64)]) -> PlattMap {
    if rows.len() < 50 {
        return PlattMap::IDENTITY;
    }
    let mut a = 1.0;
    let mut b = 0.0;
    for _ in 0..25 {
        let mut g_a = 0.0;
        let mut g_b = 0.0;
        let mut h_aa = 1e-6;
        let mut h_bb = 1e-6;
        let mut h_ab = 0.0;
        for &(p_raw, y) in rows {
            let z = logit(p_raw);
            let p = sigmoid(a * z + b);
            let w = (p * (1.0 - p)).max(1e-6);
            let err = p - y;
            g_a += err * z;
            g_b += err;
            h_aa += w * z * z;
            h_bb += w;
            h_ab += w * z;
        }
        let det = h_aa * h_bb - h_ab * h_ab;
        if det.abs() < 1e-8 {
            break;
        }
        let da = (h_bb * g_a - h_ab * g_b) / det;
        let db = (h_aa * g_b - h_ab * g_a) / det;
        let next_a = (a - da).clamp(0.25, 2.5);
        let next_b = (b - db).clamp(-2.0, 2.0);
        if (next_a - a).abs() < 1e-6 && (next_b - b).abs() < 1e-6 {
            a = next_a;
            b = next_b;
            break;
        }
        a = next_a;
        b = next_b;
    }
    PlattMap {
        slope: a,
        intercept: b,
    }
}

/// `w` in `w * p_model + (1 - w) * market_mid`, least squares on Brier.
///
/// Rows are `(calibrated probability, market mid, outcome)`. The weight
/// is clamped to `[0, 1]`. A model with no residual skill gets `w = 0`
/// and the blend is the market.
pub fn fit_market_shrink(rows: &[(f64, f64, f64)]) -> f64 {
    let mut num = 0.0;
    let mut den = 0.0;
    for &(p, mid, y) in rows {
        let d = p - mid;
        num += d * (y - mid);
        den += d * d;
    }
    if den < 1e-8 {
        return 0.0;
    }
    (num / den).clamp(0.0, 1.0)
}

pub fn blend_toward_market(p_model: f64, mid: f64, shrink: f64) -> f64 {
    let w = shrink.clamp(0.0, 1.0);
    (w * p_model + (1.0 - w) * mid).clamp(1e-4, 1.0 - 1e-4)
}

/// Mean of `realized − model` errors. `None` below 7 days so one odd
/// October day cannot move a station.
pub fn mean_bias(errors: &[f64]) -> Option<f64> {
    if errors.len() < 7 {
        return None;
    }
    Some(errors.iter().sum::<f64>() / errors.len() as f64)
}

/// Bias-corrected ensemble mean and a σ from the cross-model spread.
///
/// One model has no spread, so σ falls back to the settlement-day static
/// 1.6°F. Two or more use the sample standard deviation, floored at
/// 1.2°F so three models that happen to agree are not treated as certain.
pub fn ensemble_prior(corrected: &[f64]) -> Option<(f64, f64)> {
    if corrected.is_empty() {
        return None;
    }
    let n = corrected.len() as f64;
    let mean = corrected.iter().copied().sum::<f64>() / n;
    let sigma = if corrected.len() >= 2 {
        let var = corrected.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
        var.sqrt().max(1.2)
    } else {
        1.6
    };
    Some((mean, sigma))
}

/// Frozen calibration the paper bot applies on a settlement day.
///
/// Printed by `fairvalue-replay` and not refit after seeing the test
/// window:
///
/// * station bias (GFS and ECMWF, per station): 2026-10-01 .. 2026-10-31
/// * Platt and shrink: 2026-11-01 .. 2026-11-10, n=16644 / 6070 with a book
/// * disagreement threshold: 2026-11-11 .. 2026-11-15
///
/// Every validation threshold with at least 15 fills lost money (best
/// was t=0.02, −$6.46, 18 fills). t=0.08 made +$19.42 on 3 fills, under
/// the pre-set minimum of 15, so it was not selected. The frozen policy
/// does not trade the residual (`min_disagreement = 1`).
pub const PUBLISHED: Calibration = Calibration {
    platt: PlattMap {
        slope: 0.624602,
        intercept: -0.262953,
    },
    shrink: 0.115101,
    min_disagreement: 1.0,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Calibration {
    pub platt: PlattMap,
    pub shrink: f64,
    /// `|blend − mid|` required before a nowcast residual can trade.
    /// `1.0` means the residual never clears (the validation book was
    /// negative at every candidate threshold).
    pub min_disagreement: f64,
}

/// Calibrated YES probability and the absolute residual against the mid.
///
/// Without a mid the shrink is skipped and the residual is reported as
/// 1.0 so the disagreement gate does not invent a block the order book
/// will already refuse.
pub fn calibrate_yes(raw: f64, mid: Option<f64>, cal: Calibration) -> (f64, f64) {
    let p = apply_platt(raw, cal.platt);
    match mid {
        Some(m) => {
            let blended = blend_toward_market(p, m, cal.shrink);
            (blended, (blended - m).abs())
        }
        None => (p, 1.0),
    }
}

pub fn residual_clears(residual: f64, cal: Calibration) -> bool {
    residual + 1e-9 >= cal.min_disagreement
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_platt_leaves_the_probability_alone() {
        for p in [0.05, 0.37, 0.5, 0.87, 0.98] {
            let got = apply_platt(p, PlattMap::IDENTITY);
            assert!((got - p).abs() < 1e-6, "{p} -> {got}");
        }
    }

    #[test]
    fn overconfident_training_rows_pull_the_top_bin_down() {
        // 87 hits and 13 misses at a quoted 0.98. The map is fit only
        // on these rows; a later "test" probability is transformed, not
        // used to choose the slope.
        let mut rows = vec![(0.98, 1.0); 87];
        rows.extend(vec![(0.98, 0.0); 13]);
        let map = fit_platt(&rows);
        let calibrated = apply_platt(0.98, map);
        assert!(
            calibrated < 0.95,
            "slope {} intercept {} left 0.98 at {calibrated}",
            map.slope,
            map.intercept
        );
        assert!(calibrated > 0.70, "{calibrated}");
    }

    #[test]
    fn a_short_sample_does_not_move_the_map() {
        let rows = vec![(0.99, 0.0); 10];
        let map = fit_platt(&rows);
        assert_eq!(map, PlattMap::IDENTITY);
    }

    #[test]
    fn shrink_is_zero_when_the_market_already_matches_the_outcome() {
        let rows = vec![
            (0.90, 1.0, 1.0),
            (0.90, 0.0, 0.0),
            (0.10, 1.0, 1.0),
            (0.10, 0.0, 0.0),
        ];
        let w = fit_market_shrink(&rows);
        assert!(w < 1e-6, "{w}");
    }

    #[test]
    fn shrink_stays_near_one_when_the_model_is_the_outcome() {
        let rows = vec![
            (0.80, 0.50, 1.0),
            (0.20, 0.50, 0.0),
            (0.70, 0.40, 1.0),
            (0.30, 0.60, 0.0),
        ];
        let w = fit_market_shrink(&rows);
        assert!(w > 0.8, "{w}");
    }

    #[test]
    fn blend_weight_is_clamped() {
        assert!((blend_toward_market(0.9, 0.4, 1.5) - 0.9).abs() < 1e-9);
        assert!((blend_toward_market(0.9, 0.4, -1.0) - 0.4).abs() < 1e-9);
    }

    #[test]
    fn bias_needs_a_week_and_the_ensemble_floors_sigma() {
        assert!(mean_bias(&[1.0; 6]).is_none());
        let bias = mean_bias(&[1.0, 2.0, 3.0, 1.0, 2.0, 3.0, 2.0]).unwrap();
        assert!((bias - 2.0).abs() < 1e-9);
        let (mean, sigma) = ensemble_prior(&[70.0, 70.0, 70.0]).unwrap();
        assert!((mean - 70.0).abs() < 1e-9);
        assert!((sigma - 1.2).abs() < 1e-9);
        let (only, sigma) = ensemble_prior(&[68.0]).unwrap();
        assert!((only - 68.0).abs() < 1e-9);
        assert!((sigma - 1.6).abs() < 1e-9);
    }

    #[test]
    fn coverage_class_matches_the_prespecified_cutoffs() {
        assert_eq!(classify_coverage(0.49), CoverageClass::Skip);
        assert_eq!(classify_coverage(0.50), CoverageClass::Widen);
        assert_eq!(classify_coverage(0.79), CoverageClass::Widen);
        assert_eq!(classify_coverage(0.80), CoverageClass::Trust);
    }

    #[test]
    fn published_parameters_stay_inside_the_fit_clamps() {
        assert!((0.25..=2.5).contains(&PUBLISHED.platt.slope));
        assert!((-2.0..=2.0).contains(&PUBLISHED.platt.intercept));
        assert!((0.0..=1.0).contains(&PUBLISHED.shrink));
        assert!((0.0..=1.0).contains(&PUBLISHED.min_disagreement));
    }
}
