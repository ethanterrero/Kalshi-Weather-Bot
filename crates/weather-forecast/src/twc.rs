//! The Weather Company climate feed Kalshi settles daily temperature on.
//!
//! `https://weather.com/kalshi/api/climate/primary?date=YYYY-MM-DD` returns
//! the domestic daily climate report (max, min, precip) for every station
//! the Kalshi page tracks. The page itself is a client app; this is the
//! JSON it requests. There is no separate bulk-history product.
//!
//! What that means in practice, checked 2026-11-30:
//!
//! * Recent climate days (October–November 2026) come back `official` for
//!   essentially every station.
//! * Mid-August 2026, around the partnership cutover, is partial: many
//!   stations are `no_report`.
//! * Early 2026 (January) is empty — every station is `no_report`.
//!
//! So a backtest can compare TWC against NWS/IEM CLI for the window the
//! endpoint still serves, and it cannot reconstruct the pre-partnership
//! year from TWC. [`save_climate_day`] is the collector: one JSON file per
//! climate day, overwritten idempotently, so a daily job accumulates an
//! archive even if the endpoint later drops old dates.
//!
//! `status = "official"` (and `"revised"`) is the settlement-grade value.
//! `"preliminary"` is stored but is not treated as a final disagreement.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TwcError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("TWC responded {status} for {url}: {body}")]
    Status {
        status: u16,
        url: String,
        body: String,
    },
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("TWC payload missing field: {0}")]
    Missing(&'static str),
    #[error("TWC payload has unparseable date '{0}'")]
    BadDate(String),
    #[error("writing TWC snapshot: {0}")]
    Io(#[from] std::io::Error),
}

/// One station-day from the Kalshi climate page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwcObservation {
    pub date: NaiveDate,
    pub icao: String,
    /// CLI product id without the `CLI` prefix when TWC sends it that way
    /// (`"NYC"`). Callers that compare to Kalshi rules should accept both.
    pub cli_id: String,
    pub city: String,
    pub max_temp_f: Option<i32>,
    pub min_temp_f: Option<i32>,
    /// `"official"`, `"revised"`, `"preliminary"`, `"no_report"`, or whatever
    /// the feed adds next.
    pub status: String,
}

impl TwcObservation {
    /// Settlement-grade: the page has published a final (or revised) value.
    pub fn is_final(&self) -> bool {
        matches!(self.status.as_str(), "official" | "revised")
    }

    pub fn temp_f(&self, stat_is_high: bool) -> Option<i32> {
        if stat_is_high {
            self.max_temp_f
        } else {
            self.min_temp_f
        }
    }
}

/// One climate day, every station the feed returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwcClimateDay {
    pub date: NaiveDate,
    #[serde(default)]
    pub source: String,
    pub observations: Vec<TwcObservation>,
}

/// How a TWC temperature lines up with an NWS CLI temperature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempAgreement {
    /// Both sides published the same integer °F.
    Match,
    /// Both sides published a final integer and they differ.
    Differ { delta_f: i32 },
    /// TWC has no final value for this station-day.
    MissingTwc,
    /// CLI has no value.
    MissingCli,
    /// TWC published something that is not final yet.
    Preliminary,
}

/// Compare one integer from each source. `twc_final` is `Some` only when
/// the TWC row is settlement-grade; pass `None` and `preliminary = true`
/// when the feed has a number that is still preliminary.
pub fn compare_temps(
    cli_f: Option<i32>,
    twc_f: Option<i32>,
    twc_preliminary: bool,
) -> TempAgreement {
    match (cli_f, twc_f) {
        (Some(c), Some(t)) if twc_preliminary => {
            let _ = (c, t);
            TempAgreement::Preliminary
        }
        (Some(c), Some(t)) if c == t => TempAgreement::Match,
        (Some(c), Some(t)) => TempAgreement::Differ { delta_f: t - c },
        (None, Some(_)) if twc_preliminary => TempAgreement::Preliminary,
        (None, Some(_)) => TempAgreement::MissingCli,
        (Some(_), None) => TempAgreement::MissingTwc,
        (None, None) => TempAgreement::MissingTwc,
    }
}

/// Parse a `climate/primary?date=` payload.
pub fn parse_twc_climate_json(payload: &str) -> Result<TwcClimateDay, TwcError> {
    let v: serde_json::Value = serde_json::from_str(payload)?;
    let date_str = v
        .get("date")
        .and_then(|d| d.as_str())
        .ok_or(TwcError::Missing("date"))?;
    let date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
        .map_err(|_| TwcError::BadDate(date_str.to_string()))?;
    let source = v
        .get("source")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let arr = v
        .get("results")
        .and_then(|r| r.as_array())
        .ok_or(TwcError::Missing("results"))?;

    let mut observations = Vec::with_capacity(arr.len());
    for entry in arr {
        let station = entry.get("station").ok_or(TwcError::Missing("station"))?;
        let icao = station
            .get("icao")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        let cli_id = station
            .get("cliId")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        let city = station
            .get("city")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let status = entry
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("no_report")
            .to_string();
        let data = entry.get("data").filter(|d| !d.is_null());
        let (max_temp_f, min_temp_f) = match data {
            Some(d) => (json_i32(d.get("maxTemp")), json_i32(d.get("minTemp"))),
            None => (None, None),
        };
        if icao.is_empty() {
            continue;
        }
        observations.push(TwcObservation {
            date,
            icao,
            cli_id,
            city,
            max_temp_f,
            min_temp_f,
            status,
        });
    }
    Ok(TwcClimateDay {
        date,
        source,
        observations,
    })
}

fn json_i32(v: Option<&serde_json::Value>) -> Option<i32> {
    match v {
        Some(serde_json::Value::Number(n)) => n.as_i64().map(|x| x as i32),
        _ => None,
    }
}

pub struct TwcClimateClient {
    http: reqwest::Client,
    /// Origin that serves `/kalshi/api/climate/primary`. Default
    /// `https://weather.com`.
    base_url: String,
}

impl TwcClimateClient {
    pub fn new(base_url: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url,
        }
    }

    pub fn weather_com_default() -> Self {
        Self::new("https://weather.com".to_string())
    }

    /// Fetch one climate day. `no_report` rows are kept so a collector can
    /// see coverage gaps instead of silently dropping stations.
    pub async fn fetch_date(&self, date: NaiveDate) -> Result<TwcClimateDay, TwcError> {
        let url = format!(
            "{}/kalshi/api/climate/primary?date={}",
            self.base_url.trim_end_matches('/'),
            date.format("%Y-%m-%d")
        );
        let resp = self
            .http
            .get(&url)
            .header(
                "User-Agent",
                "Kalshi-Weather-Bot (twc-climate; contact set in config)",
            )
            .header("Accept", "application/json")
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(TwcError::Status {
                status: status.as_u16(),
                url,
                body,
            });
        }
        let bytes = resp.bytes().await?;
        let text = std::str::from_utf8(&bytes).map_err(|e| {
            serde_json::Error::io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })?;
        parse_twc_climate_json(text)
    }
}

/// Write `day` to `{dir}/{YYYY-MM-DD}.json`, creating `dir` if needed.
/// Re-running the same day overwrites the file, so the collector is safe
/// to cron. Returns the path written.
pub fn save_climate_day(dir: &Path, day: &TwcClimateDay) -> Result<PathBuf, TwcError> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.json", day.date.format("%Y-%m-%d")));
    let body = serde_json::to_vec_pretty(day)?;
    fs::write(&path, body)?;
    Ok(path)
}

/// Load a snapshot previously written by [`save_climate_day`].
pub fn load_climate_day(path: &Path) -> Result<TwcClimateDay, TwcError> {
    let text = fs::read_to_string(path)?;
    serde_json::from_str(&text).map_err(TwcError::from)
}

/// Load every `*.json` snapshot in `dir` (non-recursive).
pub fn load_climate_dir(dir: &Path) -> Result<Vec<TwcClimateDay>, TwcError> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut days = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        days.push(load_climate_day(&path)?);
    }
    days.sort_by_key(|d| d.date);
    Ok(days)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "date": "2026-11-29",
        "source": "live",
        "totalStations": 2,
        "results": [
            {
                "station": {"id": "knyc", "city": "New York City", "icao": "KNYC", "cliId": "NYC"},
                "data": {"maxTemp": 58, "minTemp": 43, "isOfficial": true},
                "status": "official"
            },
            {
                "station": {"id": "kmdw", "city": "Chicago (Midway)", "icao": "kmdw", "cliId": "MDW"},
                "data": null,
                "status": "no_report"
            },
            {
                "station": {"id": "kaus", "city": "Austin", "icao": "KAUS", "cliId": "AUS"},
                "data": {"maxTemp": 65, "minTemp": 38},
                "status": "preliminary"
            }
        ]
    }"#;

    #[test]
    fn parses_official_missing_and_preliminary_rows() {
        let day = parse_twc_climate_json(FIXTURE).unwrap();
        assert_eq!(day.date, NaiveDate::from_ymd_opt(2026, 11, 29).unwrap());
        assert_eq!(day.source, "live");
        assert_eq!(day.observations.len(), 3);

        let nyc = &day.observations[0];
        assert_eq!(nyc.icao, "KNYC");
        assert_eq!(nyc.cli_id, "NYC");
        assert_eq!(nyc.max_temp_f, Some(58));
        assert_eq!(nyc.min_temp_f, Some(43));
        assert!(nyc.is_final());

        let mdw = &day.observations[1];
        assert_eq!(mdw.icao, "KMDW");
        assert!(mdw.max_temp_f.is_none());
        assert!(!mdw.is_final());

        let aus = &day.observations[2];
        assert_eq!(aus.status, "preliminary");
        assert!(!aus.is_final());
        assert_eq!(aus.max_temp_f, Some(65));
    }

    #[test]
    fn agreement_flags_a_one_degree_gap_and_ignores_preliminary_numbers() {
        assert_eq!(
            compare_temps(Some(70), Some(70), false),
            TempAgreement::Match
        );
        assert_eq!(
            compare_temps(Some(70), Some(71), false),
            TempAgreement::Differ { delta_f: 1 }
        );
        assert_eq!(
            compare_temps(Some(70), None, false),
            TempAgreement::MissingTwc
        );
        assert_eq!(
            compare_temps(None, Some(70), false),
            TempAgreement::MissingCli
        );
        assert_eq!(
            compare_temps(Some(70), Some(71), true),
            TempAgreement::Preliminary
        );
    }

    #[test]
    fn collector_round_trips_a_day_file() {
        let day = parse_twc_climate_json(FIXTURE).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "twc-collect-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let path = save_climate_day(&dir, &day).unwrap();
        assert!(path.ends_with("2026-11-29.json"));
        let loaded = load_climate_day(&path).unwrap();
        assert_eq!(loaded, day);
        let all = load_climate_dir(&dir).unwrap();
        assert_eq!(all.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
