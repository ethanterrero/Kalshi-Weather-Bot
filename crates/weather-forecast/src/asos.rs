//! One-minute ASOS temperatures and the official daily-extreme rule.
//!
//! Kalshi's live daily high/low markets settle on The Weather Company.
//! On the 14 days checked by `twc-validate` (2026-11-16 .. 2026-11-29)
//! those integers matched the NWS CLI product 672/672. The CLI integer
//! is not the max of the raw minute readings. It is the extreme of the
//! trailing 5-minute mean temperature inside the local-standard-time
//! climate day, converted from Celsius and rounded half away from zero.
//!
//! Iowa State's public 1-minute file is already whole degrees Fahrenheit
//! (`tmpf`). Averaging those whole degrees and rounding reproduced CLI
//! on every complete station-day in a spot check (NYC, Midway, LAX,
//! Miami, Austin, Dallas, Phoenix, Seattle; 16/20/25 Nov 2026). The raw
//! minute max was about 1°F too extreme on the days they differed.
//! A one-minute spike that the 5-minute mean washes out is the usual
//! cause. METAR T-group tenths (`T02610167` → 26.1°C) are the precise
//! sample when the 1-minute file is stale; they are sparse, so a
//! METAR-only extreme is not treated as a finished 5-minute mean.

use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AsosError {
    #[error("HTTP: {0}")]
    Http(#[from] reqwest::Error),
    #[error("IEM {status} for {url}: {body}")]
    Status {
        status: u16,
        url: String,
        body: String,
    },
}

/// One temperature sample already in °F. `temp_f` may be a whole degree
/// (IEM 1-minute) or a tenth from a METAR T-group.
#[derive(Debug, Clone, PartialEq)]
pub struct TempSample {
    pub timestamp: DateTime<Utc>,
    pub temp_f: f64,
}

/// Running official extreme inside the climate day, as of `as_of`.
#[derive(Debug, Clone, PartialEq)]
pub struct OfficialExtreme {
    /// Extreme of the 5-minute means, in °F, before integer rounding.
    /// Falls back to the raw sample extreme when the samples are too
    /// sparse to form a 5-minute window.
    pub exact_f: f64,
    /// `exact_f` rounded half away from zero. This is the integer the
    /// settlement product would print if the day ended now.
    pub rounded_f: i32,
    pub latest_f: f64,
    pub latest_ts: DateTime<Utc>,
    pub n_samples: usize,
    /// `true` when the samples are dense enough (about one per three
    /// minutes) and a real 5-minute mean was used. Sparse METAR paths
    /// are `false`; the nowcast keeps a wider tail on those.
    pub dense: bool,
    /// Samples in `[window_start, as_of)` divided by minutes elapsed.
    /// A file can look dense across the span of the samples it has and
    /// still have missed most of the climate day (Austin, Hobby, Midway,
    /// Trenton). The nowcast widens or skips on this, not on `dense`.
    pub coverage: f64,
}

/// °C → °F. Linear, so a mean in °C converts to the mean in °F.
pub fn celsius_to_fahrenheit(c: f64) -> f64 {
    c * 1.8 + 32.0
}

/// NWS display rounding: half away from zero. 54.5°F → 55, −0.5°F → −1.
pub fn round_half_away_from_zero(f: f64) -> i32 {
    if !f.is_finite() {
        return 0;
    }
    if f >= 0.0 {
        (f + 0.5).floor() as i32
    } else {
        -((-f + 0.5).floor() as i32)
    }
}

/// METAR remark temperature in tenths of a degree Celsius.
///
/// `T02610167` is +26.1°C (dewpoint +16.7°C, ignored). A leading `1` in
/// either group is the minus sign: `T10281033` is −2.8°C.
pub fn parse_metar_t_group(raw: &str) -> Option<f64> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 9 <= bytes.len() {
        let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary
            && bytes[i] == b'T'
            && is_sign_digit(bytes[i + 1])
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4].is_ascii_digit()
            && is_sign_digit(bytes[i + 5])
            && bytes[i + 6].is_ascii_digit()
            && bytes[i + 7].is_ascii_digit()
            && bytes[i + 8].is_ascii_digit()
        {
            let sign = if bytes[i + 1] == b'1' { -1.0 } else { 1.0 };
            let mag: f64 = std::str::from_utf8(&bytes[i + 2..i + 5])
                .ok()?
                .parse()
                .ok()?;
            return Some(sign * mag / 10.0);
        }
        i += 1;
    }
    None
}

fn is_sign_digit(b: u8) -> bool {
    b == b'0' || b == b'1'
}

/// IEM's 1-minute station id. US ICAOs drop the leading `K` (`KNYC` → `NYC`).
pub fn iem_station_id(icao: &str) -> &str {
    if icao.len() == 4 && icao.starts_with('K') {
        &icao[1..]
    } else {
        icao
    }
}

/// Append `extra` samples that are strictly newer than the latest primary
/// sample. Used to top up a 1-minute file with a fresher METAR.
pub fn merge_samples(primary: &[TempSample], extra: &[TempSample]) -> Vec<TempSample> {
    let mut out = primary.to_vec();
    out.sort_by_key(|s| s.timestamp);
    let latest = out.last().map(|s| s.timestamp);
    for sample in extra {
        let newer = match latest {
            None => true,
            Some(ts) => sample.timestamp > ts,
        };
        if newer {
            out.push(sample.clone());
        }
    }
    out.sort_by_key(|s| s.timestamp);
    out.dedup_by(|a, b| a.timestamp == b.timestamp);
    out
}

/// Official running high (`take_max`) or low inside `[window_start, as_of)`.
///
/// Samples at or after `window_end` belong to the next climate day.
/// `as_of` is clamped to `window_end` so a caller can pass "now".
pub fn official_extreme(
    samples: &[TempSample],
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    as_of: DateTime<Utc>,
    take_max: bool,
) -> Option<OfficialExtreme> {
    let cutoff = as_of.min(window_end);
    let mut in_window: Vec<TempSample> = samples
        .iter()
        .filter(|s| s.timestamp >= window_start && s.timestamp < cutoff && s.temp_f.is_finite())
        .cloned()
        .collect();
    if in_window.is_empty() {
        return None;
    }
    in_window.sort_by_key(|s| s.timestamp);
    in_window.dedup_by(|a, b| a.timestamp == b.timestamp);

    let latest = in_window.last().cloned()?;
    let raw = extreme_of(in_window.iter().map(|s| s.temp_f), take_max)?;
    let five = five_minute_extreme(&in_window, take_max);
    let (exact_f, dense) = match five {
        Some(mean) if is_dense(&in_window) => (mean, true),
        _ => (raw, false),
    };
    let minutes = (cutoff - window_start).num_minutes().max(1) as f64;
    let coverage = (in_window.len() as f64 / minutes).clamp(0.0, 1.0);
    Some(OfficialExtreme {
        exact_f,
        rounded_f: round_half_away_from_zero(exact_f),
        latest_f: latest.temp_f,
        latest_ts: latest.timestamp,
        n_samples: in_window.len(),
        dense,
        coverage,
    })
}

fn extreme_of(values: impl Iterator<Item = f64>, take_max: bool) -> Option<f64> {
    let mut best: Option<f64> = None;
    for v in values {
        best = Some(match best {
            None => v,
            Some(prev) if take_max => prev.max(v),
            Some(prev) => prev.min(v),
        });
    }
    best
}

/// ASOS daily extreme: mean of the current minute and the previous four,
/// requiring four of those five minutes so a one-minute spike cannot
/// set the official high by itself.
fn five_minute_extreme(samples: &[TempSample], take_max: bool) -> Option<f64> {
    let mut best: Option<f64> = None;
    let mut j = 0;
    for i in 0..samples.len() {
        let t = samples[i].timestamp;
        let cutoff = t - Duration::minutes(4);
        while j < i && samples[j].timestamp < cutoff {
            j += 1;
        }
        let n = i - j + 1;
        if n < 4 {
            continue;
        }
        let sum: f64 = samples[j..=i].iter().map(|s| s.temp_f).sum();
        let mean = sum / n as f64;
        best = Some(match best {
            None => mean,
            Some(prev) if take_max => prev.max(mean),
            Some(prev) => prev.min(mean),
        });
    }
    best
}

fn is_dense(samples: &[TempSample]) -> bool {
    if samples.len() < 30 {
        return false;
    }
    let span = (samples.last().unwrap().timestamp - samples.first().unwrap().timestamp)
        .num_minutes()
        .max(1);
    samples.len() as i64 * 3 >= span
}

pub struct IemAsosClient {
    http: reqwest::Client,
    base_url: String,
}

impl IemAsosClient {
    pub fn new(base_url: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url,
        }
    }

    pub fn iem_default() -> Self {
        Self::new("https://mesonet.agron.iastate.edu".to_string())
    }

    /// One-minute `tmpf` for `icao` over `[start, end)`. The IEM id drops
    /// the leading `K`. Rows outside the requested window are dropped.
    pub async fn fetch_1min(
        &self,
        icao: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<TempSample>, AsosError> {
        let station = iem_station_id(icao);
        let end_req = end + Duration::hours(1);
        let url = format!(
            "{}/cgi-bin/request/asos1min.py?station={}&vars=tmpf&year1={}&month1={}&day1={}&hour1={}&minute1={}&year2={}&month2={}&day2={}&hour2={}&minute2={}&tz=UTC&format=onlycomma&sample=1min&delim=comma",
            self.base_url,
            station,
            start.year(),
            start.month(),
            start.day(),
            start.hour(),
            start.minute(),
            end_req.year(),
            end_req.month(),
            end_req.day(),
            end_req.hour(),
            end_req.minute(),
        );
        let resp = self.http.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(AsosError::Status {
                status: status.as_u16(),
                url,
                body,
            });
        }
        let bytes = resp.bytes().await?;
        let text = String::from_utf8_lossy(&bytes);
        Ok(parse_iem_1min_csv(&text)
            .into_iter()
            .filter(|s| s.timestamp >= start && s.timestamp < end)
            .collect())
    }
}

/// Parse IEM `format=onlycomma` 1-minute output. The station name can
/// contain commas, so the timestamp and temperature are the last two fields.
pub fn parse_iem_1min_csv(payload: &str) -> Vec<TempSample> {
    let mut out = Vec::new();
    for (i, line) in payload.lines().enumerate() {
        if i == 0 || line.trim().is_empty() {
            continue;
        }
        let mut parts = line.rsplitn(3, ',');
        let temp = parts.next().unwrap_or("").trim();
        let ts = parts.next().unwrap_or("").trim();
        if temp.is_empty() || temp == "M" || temp == "null" {
            continue;
        }
        let Ok(temp_f) = temp.parse::<f64>() else {
            continue;
        };
        let Ok(naive) = chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M") else {
            continue;
        };
        out.push(TempSample {
            timestamp: naive.and_utc(),
            temp_f,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn dt(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 16, h, m, 0).unwrap()
    }

    fn minute_series(start: DateTime<Utc>, temps: &[f64]) -> Vec<TempSample> {
        temps
            .iter()
            .enumerate()
            .map(|(i, t)| TempSample {
                timestamp: start + Duration::minutes(i as i64),
                temp_f: *t,
            })
            .collect()
    }

    #[test]
    fn t_group_parses_tenths_and_a_negative_sign() {
        let raw = "METAR KNYC 161651Z 18010KT 10SM FEW050 26/17 A3012 RMK AO2 T02610167";
        let c = parse_metar_t_group(raw).unwrap();
        assert!((c - 26.1).abs() < 1e-9, "{c}");
        assert!((celsius_to_fahrenheit(c) - 78.98).abs() < 1e-9);
        assert_eq!(round_half_away_from_zero(celsius_to_fahrenheit(c)), 79);
        assert!((parse_metar_t_group("RMK T10281033").unwrap() - -2.8).abs() < 1e-9);
        assert!(parse_metar_t_group("METAR KNYC 161651Z 26/17").is_none());
    }

    #[test]
    fn half_up_rounding_matches_nws_ties() {
        assert_eq!(round_half_away_from_zero(54.5), 55);
        assert_eq!(round_half_away_from_zero(54.49), 54);
        assert_eq!(round_half_away_from_zero(-0.5), -1);
    }

    #[test]
    fn five_minute_mean_ignores_a_one_minute_spike() {
        // Forty minutes of 60°F with a single 70°F spike. The raw max is
        // 70. Every 5-minute window that contains the spike is
        // (70 + 60*4) / 5 = 62, which rounds to 62, not 70.
        let mut temps = vec![60.0; 40];
        temps[20] = 70.0;
        let samples = minute_series(dt(12, 0), &temps);
        let window_end = dt(18, 0);
        let extreme = official_extreme(&samples, dt(12, 0), window_end, dt(13, 0), true).unwrap();
        assert!(extreme.dense);
        assert!((extreme.exact_f - 62.0).abs() < 1e-9, "{}", extreme.exact_f);
        assert_eq!(extreme.rounded_f, 62);
        // 40 samples across the 60 minutes up to as_of. Coverage is the
        // elapsed climate day, not the span of the samples that arrived.
        assert!((extreme.coverage - 40.0 / 60.0).abs() < 1e-9);
    }

    #[test]
    fn coverage_counts_missing_minutes_not_the_span_of_what_arrived() {
        // Ten minutes of data, then a long hole. A span-based density
        // check only sees the ten minutes. Coverage sees the hole.
        let samples = minute_series(dt(12, 0), &[60.0; 10]);
        let extreme = official_extreme(&samples, dt(12, 0), dt(23, 0), dt(22, 0), true).unwrap();
        assert!(extreme.coverage < 0.05, "{}", extreme.coverage);
        assert!(!extreme.dense);
    }

    #[test]
    fn sparse_metar_is_not_a_five_minute_mean() {
        let samples = vec![
            TempSample {
                timestamp: dt(12, 0),
                temp_f: 60.0,
            },
            TempSample {
                timestamp: dt(13, 0),
                temp_f: 64.0,
            },
            TempSample {
                timestamp: dt(14, 0),
                temp_f: 61.0,
            },
        ];
        let extreme = official_extreme(&samples, dt(0, 0), dt(23, 0), dt(15, 0), true).unwrap();
        assert!(!extreme.dense);
        assert!((extreme.exact_f - 64.0).abs() < 1e-9);
        assert_eq!(extreme.rounded_f, 64);
    }

    #[test]
    fn iem_station_id_drops_the_leading_k() {
        assert_eq!(iem_station_id("KNYC"), "NYC");
        assert_eq!(iem_station_id("KPHX"), "PHX");
    }

    #[test]
    fn iem_csv_parses_whole_degree_rows() {
        let csv = "station,station_name,valid(UTC),tmpf\nNYC,NEW YORK CITY,2026-11-16 05:23,42\nNYC,NEW YORK CITY,2026-11-16 05:24,M\n";
        let rows = parse_iem_1min_csv(csv);
        assert_eq!(rows.len(), 1);
        assert!((rows[0].temp_f - 42.0).abs() < 1e-9);
        assert_eq!(rows[0].timestamp, dt(5, 23));
    }
}
