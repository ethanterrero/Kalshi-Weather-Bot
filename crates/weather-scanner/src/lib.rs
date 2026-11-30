//! Kalshi market scanner — discovers tradeable weather markets and parses
//! their tickers into structured `WeatherThreshold`s.
//!
//! Wire format pinned against demo-api.kalshi.co responses captured
//! 2026-04-26. Kalshi's `/markets` endpoint is public (no auth), paginates
//! via a `cursor` field, and accepts `series_ticker=...&status=open`.

pub mod candles;
pub mod settlement;

pub use candles::{BookOhlc, Candlestick, CandlesticksResponse, PeriodInterval, TradeOhlc};
pub use settlement::{
    cli_product_from_rules, is_city_daily_temperature_series, sources_disagree,
    stated_settlement_source, stated_source_from_refs, SettlementSourceRef, StatedSettlementSource,
};

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};
use weather_config::AppConfig;
use weather_types::{
    lookup_city, lookup_cli_product, lookup_series, KalshiMarket, TempStat, ThresholdDirection,
    WeatherThreshold,
};

#[derive(Debug, Error)]
pub enum ScannerError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Kalshi {status} for {url}: {body}")]
    Status {
        status: u16,
        url: String,
        body: String,
    },
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

/// One (market, parsed-threshold) pair the scanner has discovered.
#[derive(Debug, Clone)]
pub struct TrackedMarket {
    pub market: KalshiMarket,
    pub threshold: WeatherThreshold,
}

pub struct KalshiClient {
    http: reqwest::Client,
    base_url: String,
}

impl KalshiClient {
    pub fn new(base_url: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url,
        }
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Wrapper exposing `get_with_retry` to sibling modules in this
    /// crate without leaking it to consumers.
    pub(crate) async fn get_with_retry_pub(&self, url: &str) -> Result<bytes::Bytes, ScannerError> {
        self.get_with_retry(url).await
    }

    /// Fetch settled markets for `series_ticker`, paginating until we either
    /// run out of newer markets or cross `lookback_days` worth of `close_time`s.
    /// Kalshi's `?status=settled` returns markets newest-first, so once a
    /// page is entirely older than the cutoff we stop.
    ///
    /// Note: the field on the wire is `"status":"finalized"` (not "settled");
    /// `?status=settled` is the query param, the value in the response is
    /// `finalized`. Both `result` and `settlement_value_dollars` populate on
    /// the response. We only consume `result` here — the dollar value is
    /// the payout, not the temperature.
    pub async fn list_settled_markets_in_series(
        &self,
        series_ticker: &str,
        lookback_days: i64,
    ) -> Result<Vec<RawMarket>, ScannerError> {
        let cutoff = chrono::Utc::now() - chrono::Duration::days(lookback_days);
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        // Safety cap: even at limit=200 we shouldn't need more than ~5 pages
        // for a 60-day lookback on one series.
        const MAX_PAGES: usize = 20;
        for _ in 0..MAX_PAGES {
            let mut url = format!(
                "{}/markets?series_ticker={}&status=settled&limit=200",
                self.base_url, series_ticker
            );
            if let Some(c) = &cursor {
                url.push_str("&cursor=");
                url.push_str(c);
            }
            let bytes = self.get_with_retry(&url).await?;
            let page: MarketsResponse = serde_json::from_slice(&bytes)?;
            if page.markets.is_empty() {
                break;
            }
            // Page sorted newest-first by close_time; stop once the oldest is
            // past the cutoff.
            let oldest_on_page = page.markets.iter().map(|m| m.close_time).min();
            for m in page.markets {
                if m.close_time >= cutoff {
                    out.push(m);
                }
            }
            match (page.cursor, oldest_on_page) {
                (Some(c), Some(oldest)) if !c.is_empty() && oldest >= cutoff => cursor = Some(c),
                _ => break,
            }
        }
        Ok(out)
    }

    /// One open market, if the series has any. Used by series discovery so
    /// we can read `rules_primary` without paging the whole ladder.
    pub async fn peek_open_market(
        &self,
        series_ticker: &str,
    ) -> Result<Option<RawMarket>, ScannerError> {
        let url = format!(
            "{}/markets?series_ticker={}&status=open&limit=1",
            self.base_url, series_ticker
        );
        let bytes = self.get_with_retry(&url).await?;
        let page: MarketsResponse = serde_json::from_slice(&bytes)?;
        Ok(page.markets.into_iter().next())
    }

    /// Full series catalog. Kalshi returns the climate category in one
    /// page today; we still follow `cursor` when it is present.
    pub async fn list_series(&self) -> Result<Vec<RawSeries>, ScannerError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        const MAX_PAGES: usize = 20;
        for _ in 0..MAX_PAGES {
            let mut url = format!("{}/series?limit=500", self.base_url);
            if let Some(c) = &cursor {
                url.push_str("&cursor=");
                url.push_str(&urlencoding_cursor(c));
            }
            let bytes = self.get_with_retry(&url).await?;
            let page: SeriesListResponse = serde_json::from_slice(&bytes)?;
            let n = page.series.len();
            out.extend(page.series);
            match page.cursor {
                Some(c) if !c.is_empty() && n > 0 => cursor = Some(c),
                _ => break,
            }
        }
        Ok(out)
    }

    /// Fetch all open markets for `series_ticker`, auto-paginating through
    /// the cursor field until Kalshi returns an empty cursor.
    pub async fn list_open_markets_in_series(
        &self,
        series_ticker: &str,
    ) -> Result<Vec<RawMarket>, ScannerError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut url = format!(
                "{}/markets?series_ticker={}&status=open&limit=200",
                self.base_url, series_ticker
            );
            if let Some(c) = &cursor {
                url.push_str("&cursor=");
                url.push_str(c);
            }
            let bytes = self.get_with_retry(&url).await?;
            let page: MarketsResponse = serde_json::from_slice(&bytes)?;
            out.extend(page.markets);
            // Kalshi returns a cursor even on the last page; the convention is
            // that the response is empty when there's nothing left.
            match page.cursor {
                Some(c) if !c.is_empty() && !out.is_empty() && out.len() % 200 == 0 => {
                    cursor = Some(c);
                }
                _ => break,
            }
        }
        Ok(out)
    }

    /// GET with exponential backoff on 429 / 503. Demo-api rate-limits at
    /// roughly 5 RPS; bursting 10 series fetches at startup easily trips it.
    async fn get_with_retry(&self, url: &str) -> Result<bytes::Bytes, ScannerError> {
        const MAX_ATTEMPTS: u32 = 4;
        const BASE_DELAY_MS: u64 = 250;
        for attempt in 0..MAX_ATTEMPTS {
            let resp = self.http.get(url).send().await?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp.bytes().await?);
            }
            // 429 (rate limit) and 503 (overloaded) are worth retrying;
            // everything else is a hard failure.
            let retriable = status.as_u16() == 429 || status.as_u16() == 503;
            if !retriable || attempt + 1 == MAX_ATTEMPTS {
                let body = resp.text().await.unwrap_or_default();
                return Err(ScannerError::Status {
                    status: status.as_u16(),
                    url: url.to_string(),
                    body,
                });
            }
            // 250ms, 500ms, 1s, 2s — total ~3.75s worst case before giving up.
            let delay = BASE_DELAY_MS * (1u64 << attempt);
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        unreachable!("loop returns or errors before exiting normally")
    }
}

pub struct MarketScanner {
    client: KalshiClient,
    /// Fallback series used when discovery is off or the catalog request fails.
    series_tickers: Vec<String>,
    /// When true, refresh asks Kalshi which daily high/low series are open
    /// instead of trusting `series_tickers` alone.
    discover_daily_temperature: bool,
    state: Arc<RwLock<Vec<TrackedMarket>>>,
}

/// One open daily temperature series, after we have read its rules.
#[derive(Debug, Clone)]
pub struct DiscoveredSeries {
    pub series_ticker: String,
    pub city_code: Option<String>,
    pub icao: Option<&'static str>,
    pub cli_product: Option<String>,
    pub series_source: StatedSettlementSource,
    pub rules_source: StatedSettlementSource,
    /// `false` when the station in the rules is not in the city table.
    /// Those series are logged and not traded.
    pub mapped: bool,
}

/// Ask Kalshi for every open daily city high/low series and resolve each
/// one to a station. Unmapped stations come back with `mapped = false`.
pub async fn discover_open_temperature_series(
    client: &KalshiClient,
) -> Result<Vec<DiscoveredSeries>, ScannerError> {
    let catalog = client.list_series().await?;
    let mut out = Vec::new();
    for series in catalog {
        if !is_city_daily_temperature_series(&series.ticker, &series.frequency) {
            continue;
        }
        let sample = match client.peek_open_market(&series.ticker).await {
            Ok(v) => v,
            Err(e) => {
                warn!(series = %series.ticker, error = %e, "open-market peek failed");
                continue;
            }
        };
        let Some(sample) = sample else {
            continue;
        };
        let series_source = stated_source_from_refs(&series.settlement_sources);
        let rules_source = stated_settlement_source(&sample.rules_primary);
        let cli_product = cli_product_from_rules(&sample.rules_primary);
        let mapped_city = lookup_series(&series.ticker)
            .map(|(city, _)| city)
            .or_else(|| cli_product.as_deref().and_then(lookup_cli_product));
        out.push(DiscoveredSeries {
            series_ticker: series.ticker,
            city_code: mapped_city.map(|c| c.kalshi_code.to_string()),
            icao: mapped_city.map(|c| c.icao),
            cli_product,
            series_source,
            rules_source,
            mapped: mapped_city.is_some(),
        });
    }
    Ok(out)
}

fn urlencoding_cursor(cursor: &str) -> String {
    // Cursors are opaque. Percent-encode the characters that would break
    // the query string; leave the rest alone so we don't double-encode
    // a cursor Kalshi already encoded.
    let mut out = String::with_capacity(cursor.len());
    for b in cursor.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl MarketScanner {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            client: KalshiClient::new(config.kalshi.base_url().to_string()),
            series_tickers: config.scanner.series_tickers.clone(),
            discover_daily_temperature: config.scanner.discover_daily_temperature,
            state: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Series to scan this pass. Discovery wins when it returns at least
    /// one mapped open series; otherwise we fall back to the configured
    /// list (or the full station table if that list is empty).
    async fn series_to_scan(&self) -> Vec<String> {
        if self.discover_daily_temperature {
            match discover_open_temperature_series(&self.client).await {
                Ok(found) => {
                    let mut mapped = Vec::new();
                    for d in &found {
                        if sources_disagree(&d.rules_source, &d.series_source) {
                            warn!(
                                series = %d.series_ticker,
                                rules = %d.rules_source,
                                series_meta = %d.series_source,
                                "settlement source disagreement between market rules and series metadata"
                            );
                        }
                        if d.mapped {
                            info!(
                                series = %d.series_ticker,
                                city = d.city_code.as_deref().unwrap_or(""),
                                station = d.icao.unwrap_or(""),
                                cli = d.cli_product.as_deref().unwrap_or(""),
                                settlement = %d.rules_source,
                                "settlement source"
                            );
                            mapped.push(d.series_ticker.clone());
                        } else {
                            warn!(
                                series = %d.series_ticker,
                                cli = d.cli_product.as_deref().unwrap_or(""),
                                settlement = %d.rules_source,
                                "open daily temperature series has no station mapping; skipping"
                            );
                        }
                    }
                    if !mapped.is_empty() {
                        info!(
                            count = mapped.len(),
                            "discovered open daily temperature series"
                        );
                        return mapped;
                    }
                    warn!("temperature series discovery returned no mapped series; using configured fallback");
                }
                Err(e) => {
                    warn!(error = %e, "temperature series discovery failed; using configured fallback");
                }
            }
        }
        if self.series_tickers.is_empty() {
            weather_types::all_mapped_series()
                .into_iter()
                .map(str::to_string)
                .collect()
        } else {
            self.series_tickers.clone()
        }
    }

    /// Hit Kalshi for every configured series, parse each market's ticker
    /// into a `WeatherThreshold`, and store the union. Returns the count of
    /// tracked markets.
    pub async fn refresh(&self) -> Result<usize, ScannerError> {
        let series_list = self.series_to_scan().await;
        let mut tracked = Vec::new();
        for series in &series_list {
            let raws = match self.client.list_open_markets_in_series(series).await {
                Ok(v) => v,
                Err(e) => {
                    warn!(series, error = %e, "series fetch failed; skipping");
                    continue;
                }
            };
            let before = tracked.len();
            let mut logged_source = false;
            for raw in raws {
                if !logged_source {
                    let source = stated_settlement_source(&raw.rules_primary);
                    let cli = cli_product_from_rules(&raw.rules_primary);
                    info!(
                        series,
                        settlement = %source,
                        cli = cli.as_deref().unwrap_or(""),
                        "market settlement source"
                    );
                    if matches!(source, StatedSettlementSource::Unstated) {
                        warn!(series, "market rules did not name a settlement source");
                    }
                    logged_source = true;
                }
                if let Some(threshold) = parse_weather_threshold_with_bounds(
                    &raw.ticker,
                    &raw.strike_type,
                    raw.floor_strike,
                    raw.cap_strike,
                ) {
                    let market = raw.into_market();
                    tracked.push(TrackedMarket { market, threshold });
                }
            }
            debug!(
                series,
                parsed = tracked.len() - before,
                "series scan complete"
            );
        }
        let count = tracked.len();
        *self.state.write().await = tracked;
        info!(count, "Market refresh complete");
        Ok(count)
    }

    pub fn markets(&self) -> Arc<RwLock<Vec<TrackedMarket>>> {
        self.state.clone()
    }
}

// ─── Ticker parser ─────────────────────────────────────────────────────────

/// Parse a Kalshi temperature high/low market ticker + strike type into a
/// `WeatherThreshold`. Returns None for custom-strike multi-leg events and
/// non-temperature series.
///
/// Between-bins (`-B<n>.5`, `strike_type=between`) are the middle rungs of
/// the 6-bracket ladder. `B64.5` is the inclusive integer range 64°–65°.
/// When the market payload carries `floor_strike` / `cap_strike`, those
/// win over the ticker encoding.
///
/// Examples:
///   - "KXHIGHNY-26APR27-T69" + "greater" → high ≥ 70°F
///   - "KXHIGHNY-26APR27-T62" + "less"    → high ≤ 61°F
///   - "KXLOWTNYC-26DEC01-T41" + "greater" → low ≥ 42°F
///   - "KXHIGHNY-26DEC01-B44.5" + "between" → high in 44°..=45°
pub fn parse_weather_threshold(ticker: &str, strike_type: &str) -> Option<WeatherThreshold> {
    parse_weather_threshold_with_bounds(ticker, strike_type, None, None)
}

/// [`parse_weather_threshold`] plus the numeric strike bounds Kalshi sends
/// on the market (`floor_strike`, `cap_strike`).
pub fn parse_weather_threshold_with_bounds(
    ticker: &str,
    strike_type: &str,
    floor_strike: Option<f64>,
    cap_strike: Option<f64>,
) -> Option<WeatherThreshold> {
    // Layout: <series_ticker>-<YYMMDD>-<strike_part>
    let mut parts = ticker.splitn(3, '-');
    let series = parts.next()?;
    let date_part = parts.next()?;
    let strike_part = parts.next()?;

    let (stat, city) = parse_series(series)?;
    let date = parse_kalshi_date(date_part)?;

    if strike_type == "between" {
        let (low, high) = between_bounds(strike_part, floor_strike, cap_strike)?;
        return Some(WeatherThreshold {
            city,
            stat,
            direction: ThresholdDirection::Between,
            temperature_f: low,
            range_high_f: Some(high),
            date,
        });
    }

    let strike_part = strike_part.strip_prefix('T')?;
    let n: i32 = strike_part.parse().ok()?;
    let direction = match strike_type {
        "greater" => ThresholdDirection::AtOrAbove,
        "less" => ThresholdDirection::AtOrBelow,
        _ => return None,
    };
    // Kalshi's "T<N> + greater" reads as "high > N", which on integer
    // Fahrenheit is "≥ N+1". Inverse for "less".
    let temperature_f = match direction {
        ThresholdDirection::AtOrAbove => n + 1,
        ThresholdDirection::AtOrBelow => n - 1,
        ThresholdDirection::Between => return None,
    };

    Some(WeatherThreshold {
        city,
        stat,
        direction,
        temperature_f,
        range_high_f: None,
        date,
    })
}

/// Inclusive integer bounds of a between-bin. API floor/cap win when both
/// are present; otherwise `B64.5` means 64..=65.
fn between_bounds(
    strike_part: &str,
    floor_strike: Option<f64>,
    cap_strike: Option<f64>,
) -> Option<(i32, i32)> {
    if let (Some(lo), Some(hi)) = (floor_strike, cap_strike) {
        if lo.is_finite() && hi.is_finite() {
            let low = lo.round() as i32;
            let high = hi.round() as i32;
            if high >= low {
                return Some((low, high));
            }
        }
    }
    let rest = strike_part.strip_prefix('B')?;
    let mid: f64 = rest.parse().ok()?;
    if !mid.is_finite() {
        return None;
    }
    let low = mid.floor() as i32;
    Some((low, low + 1))
}

fn parse_series(series: &str) -> Option<(TempStat, String)> {
    if let Some((city, stat)) = lookup_series(series) {
        return Some((stat, city.kalshi_code.to_string()));
    }
    // Unknown series: strip the longest temperature prefix and keep the
    // suffix so the strategy can log `unknown_city` instead of dropping
    // the market as an unparsable ticker. Aliases (`NYC` → `NY`) collapse
    // when the suffix is already in the station table.
    let (stat, rest) = if let Some(rest) = series.strip_prefix("KXHIGHT") {
        (TempStat::DailyHigh, rest)
    } else if let Some(rest) = series.strip_prefix("KXHIGH") {
        (TempStat::DailyHigh, rest)
    } else if let Some(rest) = series.strip_prefix("KXLOWT") {
        (TempStat::DailyLow, rest)
    } else {
        let rest = series.strip_prefix("KXLOW")?;
        (TempStat::DailyLow, rest)
    };
    if rest.is_empty() {
        return None;
    }
    let city = lookup_city(rest)
        .map(|c| c.kalshi_code.to_string())
        .unwrap_or_else(|| rest.to_string());
    Some((stat, city))
}

/// "26APR27" → 2026-04-27. Kalshi uses two-digit year + uppercase 3-letter
/// month + two-digit day.
fn parse_kalshi_date(s: &str) -> Option<NaiveDate> {
    if s.len() != 7 {
        return None;
    }
    let yy: i32 = s[0..2].parse().ok()?;
    let mon = match &s[2..5] {
        "JAN" => 1,
        "FEB" => 2,
        "MAR" => 3,
        "APR" => 4,
        "MAY" => 5,
        "JUN" => 6,
        "JUL" => 7,
        "AUG" => 8,
        "SEP" => 9,
        "OCT" => 10,
        "NOV" => 11,
        "DEC" => 12,
        _ => return None,
    };
    let day: u32 = s[5..7].parse().ok()?;
    NaiveDate::from_ymd_opt(2000 + yy, mon, day)
}

// ─── Wire format ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct MarketsResponse {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    markets: Vec<RawMarket>,
}

#[derive(Debug, Deserialize)]
struct SeriesListResponse {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    series: Vec<RawSeries>,
}

/// Subset of `GET /series` we need to discover daily temperature contracts.
#[derive(Debug, Deserialize)]
pub struct RawSeries {
    pub ticker: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub frequency: String,
    #[serde(default)]
    pub settlement_sources: Vec<SettlementSourceRef>,
}

/// Subset of fields we consume from Kalshi's `/markets` response.
/// Prices and volume come back as JSON strings (e.g. `"0.4500"`); we use
/// `Option` to distinguish missing fields from explicit zero.
#[derive(Debug, Clone, Deserialize)]
pub struct RawMarket {
    pub ticker: String,
    pub event_ticker: String,
    pub title: String,
    pub yes_sub_title: String,
    pub close_time: DateTime<Utc>,
    pub status: String,
    pub strike_type: String,

    /// Publisher named in the contract rules ("according to The Weather
    /// Company", NWS climatological report, ...). Empty on older fixtures.
    #[serde(default)]
    pub rules_primary: String,

    /// Inclusive lower strike for between-bins, and the ticker strike for
    /// "greater" tails. JSON number, not a string.
    #[serde(default)]
    pub floor_strike: Option<f64>,
    /// Inclusive upper strike for between-bins and "less" tails.
    #[serde(default)]
    pub cap_strike: Option<f64>,

    /// Settlement outcome for finalized markets: `"yes"` or `"no"`. Absent
    /// (`None`) for open / active markets.
    #[serde(default)]
    pub result: Option<String>,

    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub yes_ask_dollars: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub yes_bid_dollars: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub last_price_dollars: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub volume_fp: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub open_interest_fp: Option<Decimal>,
}

impl RawMarket {
    fn into_market(self) -> KalshiMarket {
        // event_ticker has the form "KXHIGHNY-26APR27"; strip the date suffix
        // to get the series ticker. Kalshi doesn't return series_ticker on
        // markets directly.
        let series_ticker = self
            .event_ticker
            .rsplit_once('-')
            .map(|(s, _)| s.to_string())
            .unwrap_or_else(|| self.event_ticker.clone());
        // resolution_date == close_time's calendar day in UTC. Good enough for
        // v1; markets always close on the day the weather event happens.
        let resolution_date = self.close_time.date_naive();
        KalshiMarket {
            ticker: self.ticker,
            series_ticker,
            event_ticker: self.event_ticker,
            title: self.title,
            yes_sub_title: self.yes_sub_title,
            resolution_date,
            close_time: self.close_time,
            yes_ask: self.yes_ask_dollars,
            yes_bid: self.yes_bid_dollars,
            last_price: self.last_price_dollars,
            volume: self.volume_fp.unwrap_or(Decimal::ZERO),
            open_interest: self.open_interest_fp.unwrap_or(Decimal::ZERO),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed real demo-api.kalshi.co response captured 2026-04-26
    /// (KXHIGHNY-26APR27 series). Asserts the wire-format deserializer
    /// picks up Kalshi's actual field names — including the `_dollars` /
    /// `_fp` suffixes and the JSON-string number encoding for prices.
    const FIXTURE_MARKETS: &str = r#"{
      "cursor": "CgsIjtK3zwYQiL6SLxIWS1hISUdITlktMjZBUFIyNy1CNjQuNQ",
      "markets": [
        {
          "ticker": "KXHIGHNY-26APR27-T69",
          "event_ticker": "KXHIGHNY-26APR27",
          "title": "Highest temperature in NYC for Apr 27, 2026?",
          "yes_sub_title": "70° or above",
          "close_time": "2026-04-28T04:59:00Z",
          "status": "active",
          "strike_type": "greater",
          "yes_ask_dollars": "0.1700",
          "yes_bid_dollars": "0.0500",
          "last_price_dollars": "0.1600",
          "volume_fp": "11.00",
          "open_interest_fp": "11.00"
        },
        {
          "ticker": "KXHIGHNY-26APR27-T62",
          "event_ticker": "KXHIGHNY-26APR27",
          "title": "Highest temperature in NYC for Apr 27, 2026?",
          "yes_sub_title": "61° or below",
          "close_time": "2026-04-28T04:59:00Z",
          "status": "active",
          "strike_type": "less",
          "yes_ask_dollars": "0.1500",
          "yes_bid_dollars": "0.0400",
          "last_price_dollars": "0.0500",
          "volume_fp": "5.00",
          "open_interest_fp": "5.00"
        },
        {
          "ticker": "KXHIGHNY-26APR27-B64.5",
          "event_ticker": "KXHIGHNY-26APR27",
          "title": "Highest temperature in NYC for Apr 27, 2026?",
          "yes_sub_title": "64° to 65°",
          "close_time": "2026-04-28T04:59:00Z",
          "status": "active",
          "strike_type": "between",
          "yes_ask_dollars": "0.2400",
          "yes_bid_dollars": "0.1800",
          "last_price_dollars": "0.2000",
          "volume_fp": "20.00",
          "open_interest_fp": "20.00"
        }
      ]
    }"#;

    #[test]
    fn deserializes_real_kalshi_markets_response() {
        let parsed: MarketsResponse = serde_json::from_str(FIXTURE_MARKETS).unwrap();
        assert_eq!(parsed.markets.len(), 3);
        let m = &parsed.markets[0];
        assert_eq!(m.ticker, "KXHIGHNY-26APR27-T69");
        assert_eq!(m.strike_type, "greater");
        assert_eq!(m.yes_ask_dollars.unwrap().to_string(), "0.1700");
        assert_eq!(m.volume_fp.unwrap().to_string(), "11.00");
    }

    #[test]
    fn into_market_derives_series_and_resolution_date() {
        let parsed: MarketsResponse = serde_json::from_str(FIXTURE_MARKETS).unwrap();
        let raw = parsed.markets.into_iter().next().unwrap();
        let m = raw.into_market();
        assert_eq!(m.series_ticker, "KXHIGHNY");
        assert_eq!(m.event_ticker, "KXHIGHNY-26APR27");
        assert_eq!(
            m.resolution_date,
            NaiveDate::from_ymd_opt(2026, 4, 28).unwrap(),
            "close_time is 2026-04-28T04:59:00Z, so the UTC calendar day is the 28th"
        );
    }

    #[test]
    fn parses_t_greater_ticker() {
        // KXHIGHNY-26APR27-T69 / "greater" → high ≥ 70°F (Kalshi semantics:
        // "T69 + greater" means high > 69, integer-rounded to ≥ 70).
        let t = parse_weather_threshold("KXHIGHNY-26APR27-T69", "greater").unwrap();
        assert_eq!(t.city, "NY");
        assert_eq!(t.stat, TempStat::DailyHigh);
        assert_eq!(t.direction, ThresholdDirection::AtOrAbove);
        assert_eq!(t.temperature_f, 70);
        assert_eq!(t.date, NaiveDate::from_ymd_opt(2026, 4, 27).unwrap());
    }

    #[test]
    fn parses_t_less_ticker() {
        // KXHIGHNY-26APR27-T62 / "less" → high ≤ 61°F.
        let t = parse_weather_threshold("KXHIGHNY-26APR27-T62", "less").unwrap();
        assert_eq!(t.direction, ThresholdDirection::AtOrBelow);
        assert_eq!(t.temperature_f, 61);
    }

    #[test]
    fn parses_kxlow_series() {
        let t = parse_weather_threshold("KXLOWLAX-26JUL04-T55", "greater").unwrap();
        assert_eq!(t.city, "LAX");
        assert_eq!(t.stat, TempStat::DailyLow);
        assert_eq!(t.temperature_f, 56);
    }

    #[test]
    fn parses_between_bin_as_inclusive_two_degree_range() {
        // Live ladder (KXHIGHNY-26DEC01): B44.5 / floor 44 / cap 45 /
        // yes_sub_title "44° to 45°". The fixture ticker is the same shape.
        let t = parse_weather_threshold("KXHIGHNY-26APR27-B64.5", "between").unwrap();
        assert_eq!(t.city, "NY");
        assert_eq!(t.stat, TempStat::DailyHigh);
        assert_eq!(t.direction, ThresholdDirection::Between);
        assert_eq!(t.temperature_f, 64);
        assert_eq!(t.range_high_f, Some(65));
        assert_eq!(t.date, NaiveDate::from_ymd_opt(2026, 4, 27).unwrap());
    }

    #[test]
    fn between_bounds_prefer_floor_and_cap_from_the_market() {
        let t = parse_weather_threshold_with_bounds(
            "KXHIGHNY-26DEC01-B44.5",
            "between",
            Some(44.0),
            Some(45.0),
        )
        .unwrap();
        assert_eq!(t.temperature_f, 44);
        assert_eq!(t.range_high_f, Some(45));
    }

    #[test]
    fn parses_live_low_series_ticker_onto_the_original_city() {
        // KXLOWNY has no open markets. The live NYC low series is KXLOWTNYC.
        let t = parse_weather_threshold("KXLOWTNYC-26DEC01-T41", "greater").unwrap();
        assert_eq!(t.city, "NY");
        assert_eq!(t.stat, TempStat::DailyLow);
        assert_eq!(t.direction, ThresholdDirection::AtOrAbove);
        assert_eq!(t.temperature_f, 42);
    }

    #[test]
    fn parses_expanded_city_series() {
        let t = parse_weather_threshold("KXHIGHTDAL-26DEC01-B75.5", "between").unwrap();
        assert_eq!(t.city, "DFW");
        assert_eq!(t.stat, TempStat::DailyHigh);
        assert_eq!(t.temperature_f, 75);
        assert_eq!(t.range_high_f, Some(76));

        let low = parse_weather_threshold("KXLOWTPHX-26DEC01-T57", "less").unwrap();
        assert_eq!(low.city, "PHX");
        assert_eq!(low.stat, TempStat::DailyLow);
        assert_eq!(low.temperature_f, 56);
    }

    #[test]
    fn skips_unknown_strike_types() {
        // Custom multi-leg events have strike_type="custom"; not weather.
        assert!(parse_weather_threshold("KXHIGHNY-26APR27-T69", "custom").is_none());
    }

    #[test]
    fn skips_non_weather_series() {
        // KXEPLGAME etc. shouldn't parse as weather even though the layout
        // is similar.
        assert!(parse_weather_threshold("KXEPLGAME-26MAY02-T1", "greater").is_none());
    }

    /// Trimmed real demo-api response captured 2026-05-12 for
    /// `?series_ticker=KXHIGHNY&status=settled`. The `status` field in the
    /// JSON is `"finalized"` (not "settled"), and `result` is `"yes"` /
    /// `"no"`. Both fields plus `strike_type` are what reconciliation
    /// consumes.
    const FIXTURE_SETTLED: &str = r#"{
      "cursor": "",
      "markets": [
        {
          "ticker": "KXHIGHNY-26MAY10-T79",
          "event_ticker": "KXHIGHNY-26MAY10",
          "title": "Will the high temp in NYC be >79 on May 10, 2026?",
          "yes_sub_title": "80° or above",
          "close_time": "2026-05-11T04:59:00Z",
          "status": "finalized",
          "strike_type": "greater",
          "result": "no",
          "yes_ask_dollars": "0.0000",
          "yes_bid_dollars": "0.0000",
          "last_price_dollars": "0.0000"
        },
        {
          "ticker": "KXHIGHNY-26MAY10-T64",
          "event_ticker": "KXHIGHNY-26MAY10",
          "title": "Will the high temp in NYC be >64 on May 10, 2026?",
          "yes_sub_title": "65° or above",
          "close_time": "2026-05-11T04:59:00Z",
          "status": "finalized",
          "strike_type": "greater",
          "result": "yes",
          "yes_ask_dollars": "1.0000",
          "yes_bid_dollars": "1.0000",
          "last_price_dollars": "1.0000"
        }
      ]
    }"#;

    #[test]
    fn deserializes_settled_markets_with_result_field() {
        let parsed: MarketsResponse = serde_json::from_str(FIXTURE_SETTLED).unwrap();
        assert_eq!(parsed.markets.len(), 2);
        assert_eq!(parsed.markets[0].status, "finalized");
        assert_eq!(parsed.markets[0].result.as_deref(), Some("no"));
        assert_eq!(parsed.markets[1].result.as_deref(), Some("yes"));
    }

    #[test]
    fn open_market_fixture_still_parses_without_result_field() {
        // Live `?status=open` responses don't include `result`. The serde
        // default keeps `RawMarket` deserialising the legacy shape cleanly.
        let parsed: MarketsResponse = serde_json::from_str(FIXTURE_MARKETS).unwrap();
        assert!(parsed.markets.iter().all(|m| m.result.is_none()));
    }

    /// Live integration smoke test against demo-api.kalshi.co. Marked
    /// `#[ignore]` so default `cargo test` stays offline; run with
    /// `cargo test -p weather-scanner -- --ignored` when you want to
    /// verify the live endpoint hasn't changed shape.
    #[tokio::test]
    #[ignore]
    async fn smoke_test_demo_api_kxhighny() {
        let client = KalshiClient::new("https://demo-api.kalshi.co/trade-api/v2".to_string());
        let raws = client
            .list_open_markets_in_series("KXHIGHNY")
            .await
            .expect("demo-api fetch");
        assert!(
            !raws.is_empty(),
            "expected at least one open KXHIGHNY market"
        );
        let parsed: Vec<_> = raws
            .iter()
            .filter_map(|r| parse_weather_threshold(&r.ticker, &r.strike_type))
            .collect();
        assert!(
            !parsed.is_empty(),
            "expected at least one ticker to parse as a weather threshold"
        );
        println!("got {} markets, {} parsed", raws.len(), parsed.len());
    }

    #[test]
    fn parses_kalshi_date_format() {
        assert_eq!(
            parse_kalshi_date("26APR27"),
            Some(NaiveDate::from_ymd_opt(2026, 4, 27).unwrap())
        );
        assert_eq!(
            parse_kalshi_date("26DEC31"),
            Some(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap())
        );
        assert_eq!(parse_kalshi_date("26ZZZ27"), None); // bad month
        assert_eq!(parse_kalshi_date("short"), None);
    }
}
