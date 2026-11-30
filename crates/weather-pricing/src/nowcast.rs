//! Same-day nowcast of the official integer high or low.
//!
//! The settlement integer is monotone: a daily high cannot finish below
//! the rounded 5-minute running max, and a daily low cannot finish above
//! the rounded running min. What is left is how far the extreme can still
//! move before the local-standard-time climate day ends.
//!
//! The distribution is a mixture:
//!
//! * weight `p_final` on the running integer (the extreme is already in);
//! * weight `1 - p_final` on the forecast normal, truncated to the legal
//!   side of that integer.
//!
//! `p_final` comes from a fixed diurnal prior, not from the validation
//! window. Daily highs usually print in the mid-afternoon standard-time
//! hour (center 15:00 LST). Daily lows usually print around sunrise
//! (center 07:00 LST). A temperature that has already fallen well off the
//! running high (or risen well off the running low) pulls `p_final` up.
//! A morning high cannot lock, and a sparse METAR-only sample cannot
//! lock as tightly as a 1-minute 5-minute mean. A minute file that
//! covers less than half the elapsed climate day is not trusted: the
//! caller skips the trade. Coverage under 80% widens the open tail
//! and caps `p_final`.
//!
//! Every bracket — tails and the middle between bins — is the mass of
//! this distribution on its integers. There is no separate YES-only lock.

use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;

use weather_types::{lookup_city, TempStat, ThresholdDirection, WeatherThreshold};

use crate::{normal_cdf, ModelPricing, PricingError, COVERAGE_SKIP, COVERAGE_WIDEN};

/// JSONL tag for a same-day observation nowcast.
pub const SIGMA_SOURCE_NOWCAST: &str = "nowcast";

/// A bracket whose probability is this close to 0 or 1 is flagged
/// `determined` on the quote. The trading gate does not skip the price
/// band for that flag: on the TWC-validated window the top bin was
/// overconfident, so a near-1 probability still has to clear `max_price`.
pub const NOWCAST_DETERMINED_PROBABILITY: f64 = 0.98;

/// Observations and the forecast prior, as of one instant in the climate day.
#[derive(Debug, Clone, Copy)]
pub struct NowcastObs {
    /// Unrounded official extreme (°F), from the 5-minute mean when dense.
    pub exact_f: f64,
    /// That extreme rounded half away from zero.
    pub rounded_f: i32,
    /// Latest sample, °F. Used to see whether the temperature has left
    /// the running extreme.
    pub latest_f: f64,
    /// Hours since local-standard-time midnight. Not civil clock time:
    /// during DST, 15:00 LST is 16:00 local daylight time.
    pub hour_lst: f64,
    /// `true` when the extreme came from a dense 1-minute 5-minute mean.
    pub dense: bool,
    /// Forecast of the daily extreme, °F. The NWS period high/low live,
    /// or a same-morning model extreme in a replay.
    pub forecast_mu_f: f64,
    /// Forecast σ, °F. Ensemble width live; the settlement-day static
    /// table when the replay has only a deterministic prior.
    pub forecast_sigma_f: f64,
    /// Fraction of elapsed climate-day minutes that have a sample.
    /// See [`crate::classify_coverage`].
    pub coverage: f64,
}

/// Priced nowcast for one bracket.
#[derive(Debug, Clone)]
pub struct NowcastQuote {
    pub pricing: ModelPricing,
    /// `true` when YES is at least [`NOWCAST_DETERMINED_PROBABILITY`] or
    /// at most `1 - that`. Informational. The strategy still applies the
    /// price band.
    pub determined: bool,
    pub rounded_extreme_f: i32,
    pub hour_lst: f64,
    /// Mixture weight on "the running integer is the final integer".
    pub p_final: f64,
}

/// Hours since `window_start`. Clamped to the climate day.
pub fn hour_into_window(
    as_of: chrono::DateTime<chrono::Utc>,
    window_start: chrono::DateTime<chrono::Utc>,
) -> f64 {
    let secs = (as_of - window_start).num_milliseconds() as f64 / 1000.0;
    (secs / 3600.0).clamp(0.0, 24.0)
}

/// Fraction of extreme-uncertainty still ahead. Fixed logistic prior.
///
/// Highs: center 15:00 LST, scale 1.6h. About 0.99 at 08:00, 0.50 at
/// 15:00, 0.06 at 20:00.
/// Lows: center 07:00 LST, scale 1.4h. About 0.95 at 03:00, 0.50 at
/// 07:00, 0.11 at 10:00.
pub fn uncertainty_remaining(stat: TempStat, hour_lst: f64) -> f64 {
    let (center, scale) = match stat {
        TempStat::DailyHigh => (15.0, 1.6),
        TempStat::DailyLow => (7.0, 1.4),
    };
    let z = (hour_lst - center) / scale;
    (1.0 / (1.0 + z.exp())).clamp(0.01, 0.99)
}

/// Probability the running integer is already the settlement integer.
pub fn p_extreme_is_final(stat: TempStat, obs: &NowcastObs) -> f64 {
    let u = uncertainty_remaining(stat, obs.hour_lst);
    let clock_done = 1.0 - u;
    let fell_off = match stat {
        TempStat::DailyHigh => (obs.rounded_f as f64 - obs.latest_f).max(0.0),
        TempStat::DailyLow => (obs.latest_f - obs.rounded_f as f64).max(0.0),
    };
    let obs_done = (fell_off / 3.0).clamp(0.0, 1.0);
    let mut p = clock_done.max(obs_done * (0.55 + 0.40 * clock_done));
    // A morning dip is not the daily high, and the low can still fall
    // before sunrise.
    match stat {
        TempStat::DailyHigh if obs.hour_lst < 12.0 => p = p.min(0.35),
        TempStat::DailyLow if obs.hour_lst < 4.0 => p = p.min(0.35),
        _ => {}
    }
    // One METAR an hour cannot see the 5-minute mean. Keep a wider tail.
    if !obs.dense {
        p = p.min(0.80);
    }
    // Within 0.30°F of the next rounding boundary, one more tenth flips
    // the printed integer. Don't treat the current integer as finished.
    let gap_to_next = match stat {
        TempStat::DailyHigh => (obs.rounded_f as f64 + 0.5 - obs.exact_f).max(0.05),
        TempStat::DailyLow => (obs.exact_f - (obs.rounded_f as f64 - 0.5)).max(0.05),
    };
    if gap_to_next < 0.30 {
        p *= 0.45 + gap_to_next;
    }
    // The day is over only if we actually saw it. A gap through the
    // afternoon is not a finished high.
    if obs.hour_lst >= 23.5 && obs.coverage >= COVERAGE_WIDEN {
        p = p.max(0.995);
    }
    if obs.coverage < COVERAGE_SKIP {
        p = p.min(0.40);
    } else if obs.coverage < COVERAGE_WIDEN {
        p = p.min(0.70);
    }
    p.clamp(0.0, 0.995)
}

/// P(YES) for `threshold` under the nowcast mixture. Partitions of the
/// integer line sum to 1 before the caller clamps anything.
pub fn nowcast_yes_probability(threshold: &WeatherThreshold, obs: &NowcastObs) -> f64 {
    let p_final = p_extreme_is_final(threshold.stat, obs);
    let (mu_open, sigma_open) = open_component(threshold.stat, obs);
    let (lo, hi) = support(threshold.stat, obs.rounded_f, mu_open, sigma_open);
    let mut open_sum = 0.0;
    let mut weights = Vec::with_capacity((hi - lo + 1) as usize);
    for k in lo..=hi {
        let mass = integer_mass(k, mu_open, sigma_open);
        open_sum += mass;
        weights.push((k, mass));
    }
    let mut p = 0.0;
    for (k, mass) in weights {
        let open_p = if open_sum > 1e-12 {
            (1.0 - p_final) * mass / open_sum
        } else if k == obs.rounded_f {
            1.0 - p_final
        } else {
            0.0
        };
        let point = if k == obs.rounded_f { p_final } else { 0.0 };
        if integer_in_bracket(k, threshold) {
            p += point + open_p;
        }
    }
    p.clamp(0.0, 1.0)
}

pub fn price_nowcast(
    threshold: &WeatherThreshold,
    obs: &NowcastObs,
) -> Result<NowcastQuote, PricingError> {
    let city = lookup_city(&threshold.city)
        .ok_or_else(|| PricingError::UnknownCity(threshold.city.clone()))?;
    let p = nowcast_yes_probability(threshold, obs);
    let determined =
        p >= NOWCAST_DETERMINED_PROBABILITY || p <= 1.0 - NOWCAST_DETERMINED_PROBABILITY;
    let (_, sigma_open) = open_component(threshold.stat, obs);
    Ok(NowcastQuote {
        pricing: ModelPricing {
            yes_probability: Decimal::from_f64(p).unwrap_or(Decimal::ZERO),
            forecast_temp_f: obs.rounded_f,
            sigma_f: sigma_open,
            horizon_days: 0,
            settlement_station: city.icao,
            sigma_source: SIGMA_SOURCE_NOWCAST,
        },
        determined,
        rounded_extreme_f: obs.rounded_f,
        hour_lst: obs.hour_lst,
        p_final: p_extreme_is_final(threshold.stat, obs),
    })
}

fn open_component(stat: TempStat, obs: &NowcastObs) -> (f64, f64) {
    let u = uncertainty_remaining(stat, obs.hour_lst);
    let gap_sigma = if obs.coverage < COVERAGE_WIDEN {
        (COVERAGE_WIDEN - obs.coverage).max(0.0) * 6.0
    } else {
        0.0
    };
    let sigma = obs.forecast_sigma_f.max(0.8) * u.sqrt().max(0.20)
        + if obs.dense { 0.45 } else { 1.15 }
        + gap_sigma;
    let mu = match stat {
        TempStat::DailyHigh if obs.forecast_mu_f > obs.rounded_f as f64 => obs.forecast_mu_f,
        TempStat::DailyHigh => obs.rounded_f as f64 + 0.45,
        TempStat::DailyLow if obs.forecast_mu_f < obs.rounded_f as f64 => obs.forecast_mu_f,
        TempStat::DailyLow => obs.rounded_f as f64 - 0.45,
    };
    (mu, sigma)
}

fn support(stat: TempStat, rounded: i32, mu: f64, sigma: f64) -> (i32, i32) {
    match stat {
        TempStat::DailyHigh => {
            let top = ((mu + 6.0 * sigma).ceil() as i32).max(rounded + 8);
            (rounded, top)
        }
        TempStat::DailyLow => {
            let bottom = ((mu - 6.0 * sigma).floor() as i32).min(rounded - 8);
            (bottom, rounded)
        }
    }
}

fn integer_mass(k: i32, mu: f64, sigma: f64) -> f64 {
    let s = sigma.max(0.05);
    let upper = normal_cdf((k as f64 + 0.5 - mu) / s);
    let lower = normal_cdf((k as f64 - 0.5 - mu) / s);
    (upper - lower).max(0.0)
}

fn integer_in_bracket(k: i32, threshold: &WeatherThreshold) -> bool {
    let low = threshold.temperature_f;
    let high = threshold.range_high_f.unwrap_or(low);
    match threshold.direction {
        ThresholdDirection::AtOrAbove => k >= low,
        ThresholdDirection::AtOrBelow => k <= low,
        ThresholdDirection::Between => (low..=high).contains(&k),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use weather_types::TempStat;

    fn high_obs(hour: f64, rounded: i32, latest: f64, forecast: f64) -> NowcastObs {
        NowcastObs {
            exact_f: rounded as f64,
            rounded_f: rounded,
            latest_f: latest,
            hour_lst: hour,
            dense: true,
            forecast_mu_f: forecast,
            forecast_sigma_f: 1.6,
            coverage: 1.0,
        }
    }

    fn threshold(
        stat: TempStat,
        direction: ThresholdDirection,
        low: i32,
        high: Option<i32>,
    ) -> WeatherThreshold {
        WeatherThreshold {
            city: "NY".into(),
            stat,
            direction,
            temperature_f: low,
            range_high_f: high,
            date: NaiveDate::from_ymd_opt(2026, 11, 16).unwrap(),
        }
    }

    #[test]
    fn morning_high_keeps_the_forecast_and_cannot_finish_below_the_running_max() {
        let obs = high_obs(8.0, 48, 48.0, 62.0);
        let at_or_above_60 =
            threshold(TempStat::DailyHigh, ThresholdDirection::AtOrAbove, 60, None);
        let below_running = threshold(TempStat::DailyHigh, ThresholdDirection::AtOrBelow, 47, None);
        let p_up = nowcast_yes_probability(&at_or_above_60, &obs);
        let p_impossible = nowcast_yes_probability(&below_running, &obs);
        assert!(
            p_up > 0.7,
            "morning still expects the forecast high, got {p_up}"
        );
        assert!(
            p_impossible < 1e-6,
            "high cannot finish below the running integer, got {p_impossible}"
        );
        assert!(p_extreme_is_final(TempStat::DailyHigh, &obs) <= 0.35);
    }

    #[test]
    fn evening_high_that_has_fallen_off_puts_mass_on_the_running_integer() {
        let obs = high_obs(20.0, 64, 58.0, 66.0);
        let on_the_high = threshold(
            TempStat::DailyHigh,
            ThresholdDirection::Between,
            64,
            Some(65),
        );
        let already_passed = threshold(
            TempStat::DailyHigh,
            ThresholdDirection::Between,
            66,
            Some(67),
        );
        let at_or_below = threshold(TempStat::DailyHigh, ThresholdDirection::AtOrBelow, 63, None);
        let p_bin = nowcast_yes_probability(&on_the_high, &obs);
        let p_above = nowcast_yes_probability(&already_passed, &obs);
        let p_below = nowcast_yes_probability(&at_or_below, &obs);
        assert!(
            p_bin > 0.7,
            "64-65 should hold the evening high, got {p_bin}"
        );
        assert!(p_above < 0.15, "little room left above 65, got {p_above}");
        assert!(p_below < 1e-6, "cannot settle below 64, got {p_below}");
        let quote = price_nowcast(&on_the_high, &obs).unwrap();
        let priced: f64 = quote.pricing.yes_probability.to_string().parse().unwrap();
        assert!((priced - p_bin).abs() < 1e-6, "{priced} vs {p_bin}");
        assert_eq!(quote.pricing.sigma_source, SIGMA_SOURCE_NOWCAST);
        assert_eq!(quote.pricing.settlement_station, "KNYC");
    }

    #[test]
    fn between_bin_above_a_cleared_high_is_a_determined_no() {
        let obs = high_obs(18.0, 70, 66.0, 68.0);
        let cleared = threshold(
            TempStat::DailyHigh,
            ThresholdDirection::Between,
            64,
            Some(65),
        );
        let quote = price_nowcast(&cleared, &obs).unwrap();
        let p: f64 = quote.pricing.yes_probability.to_string().parse().unwrap();
        assert!(p < 0.02, "64-65 is already impossible, got {p}");
        assert!(quote.determined);
    }

    #[test]
    fn low_after_sunrise_locks_near_the_running_min() {
        let obs = NowcastObs {
            exact_f: 51.0,
            rounded_f: 51,
            latest_f: 57.0,
            hour_lst: 11.0,
            dense: true,
            forecast_mu_f: 48.0,
            forecast_sigma_f: 1.6,
            coverage: 1.0,
        };
        let at_or_below = threshold(TempStat::DailyLow, ThresholdDirection::AtOrBelow, 51, None);
        let still_falling = threshold(TempStat::DailyLow, ThresholdDirection::AtOrBelow, 48, None);
        let p_reached = nowcast_yes_probability(&at_or_below, &obs);
        let p_lower = nowcast_yes_probability(&still_falling, &obs);
        assert!(
            p_reached > 0.85,
            "low of 51 has very likely already printed, got {p_reached}"
        );
        assert!(
            p_lower < 0.2,
            "forecast was colder but the morning has warmed off 51, got {p_lower}"
        );
    }

    #[test]
    fn rounding_boundary_keeps_the_next_degree_alive() {
        let mut on_boundary = high_obs(16.0, 54, 54.0, 54.0);
        on_boundary.exact_f = 54.4;
        let mut comfortable = on_boundary;
        comfortable.exact_f = 54.0;
        comfortable.rounded_f = 54;
        let next = threshold(TempStat::DailyHigh, ThresholdDirection::AtOrAbove, 55, None);
        let p_close = nowcast_yes_probability(&next, &on_boundary);
        let p_far = nowcast_yes_probability(&next, &comfortable);
        assert!(
            p_close > p_far,
            "54.4°F is a tenth from rounding to 55; {p_close} should exceed {p_far}"
        );
    }

    #[test]
    fn bracket_probabilities_partition_the_legal_integers() {
        let obs = high_obs(14.0, 60, 59.0, 63.0);
        let below = threshold(TempStat::DailyHigh, ThresholdDirection::AtOrBelow, 59, None);
        let bin = threshold(
            TempStat::DailyHigh,
            ThresholdDirection::Between,
            60,
            Some(61),
        );
        let above = threshold(TempStat::DailyHigh, ThresholdDirection::AtOrAbove, 62, None);
        let sum = nowcast_yes_probability(&below, &obs)
            + nowcast_yes_probability(&bin, &obs)
            + nowcast_yes_probability(&above, &obs);
        assert!((sum - 1.0).abs() < 1e-9, "{sum}");
    }

    #[test]
    fn a_gappy_minute_file_does_not_lock_the_evening_high() {
        let mut seen = high_obs(18.0, 70, 66.0, 68.0);
        seen.coverage = 1.0;
        let mut gappy = seen;
        gappy.coverage = 0.30;
        let p_seen = p_extreme_is_final(TempStat::DailyHigh, &seen);
        let p_gap = p_extreme_is_final(TempStat::DailyHigh, &gappy);
        assert!(p_seen > 0.8, "{p_seen}");
        assert!(p_gap <= 0.40, "a 30% file must not lock, got {p_gap}");
        // The high is still at least 70: we saw it. What the gap can hide
        // is a hotter hour, so the bracket above the running integer has
        // to stay alive.
        let above = threshold(TempStat::DailyHigh, ThresholdDirection::AtOrAbove, 72, None);
        let p_above_seen = nowcast_yes_probability(&above, &seen);
        let p_above_gap = nowcast_yes_probability(&above, &gappy);
        assert!(
            p_above_gap > p_above_seen,
            "gap {p_above_gap} should exceed the complete-file tail {p_above_seen}"
        );
        assert!(
            p_above_gap > 0.15,
            "missed minutes can still hide a higher high, got {p_above_gap}"
        );
    }
}
