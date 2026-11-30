//! Shared domain types for the Kalshi weather trading bot.
//!
//! Kalshi-specific naming: a "market" is a single binary contract (e.g. "NYC
//! high ≥ 75°F on 2026-07-04"). Markets are grouped under "events" (the
//! underlying real-world question, e.g. "NYC high on 2026-07-04") which are
//! grouped under "series" (the recurring contract template, e.g. "KXHIGH-NY").
//! Threshold values live on the market, not the event.

pub mod cities;
pub mod tempwindow;

pub use cities::{
    all_mapped_series, cities, lookup_city, lookup_cli_product, lookup_series, CitySpec,
};
pub use tempwindow::{daily_high_window_utc, daily_low_window_utc};

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A single binary contract listed on Kalshi.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KalshiMarket {
    /// Per-market unique ticker (e.g. "KXHIGH-NY-26JUL04-T75").
    pub ticker: String,
    /// The recurring series this market belongs to (e.g. "KXHIGH-NY").
    pub series_ticker: String,
    /// The event this market resolves under (e.g. "KXHIGH-NY-26JUL04").
    pub event_ticker: String,
    /// Human-readable title shown in the Kalshi UI.
    pub title: String,
    /// What "YES" means in plain English ("≥ 75°F", etc.).
    pub yes_sub_title: String,
    /// Resolution date (the day the underlying weather event occurs).
    pub resolution_date: NaiveDate,
    /// Market closes for trading at this UTC instant.
    pub close_time: DateTime<Utc>,
    /// Best ask price for YES, in dollars (0.0–1.0). None if no asks resting.
    pub yes_ask: Option<Decimal>,
    /// Best bid price for YES, in dollars.
    pub yes_bid: Option<Decimal>,
    /// Most recent trade price for YES, in dollars.
    pub last_price: Option<Decimal>,
    /// Total volume traded so far, in dollars.
    pub volume: Decimal,
    /// Open interest (notional resting), in dollars.
    pub open_interest: Decimal,
}

/// Threshold-shaped weather contract details parsed out of a `KalshiMarket`.
/// Tail strikes are `≥ T` / `≤ T`. Ladder middles are inclusive between-bins
/// (`44° to 45°`): `direction = Between`, `temperature_f` is the low bound,
/// and `range_high_f` is the high bound.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeatherThreshold {
    /// Canonical city code from the station table ("NY", "CHI", "DFW", ...).
    pub city: String,
    /// Whether this is a daily HIGH or daily LOW market.
    pub stat: TempStat,
    /// How YES resolves against the realised integer temperature.
    pub direction: ThresholdDirection,
    /// Tail strike, or the inclusive low bound of a between-bin.
    pub temperature_f: i32,
    /// Inclusive high bound when `direction` is [`ThresholdDirection::Between`].
    #[serde(default)]
    pub range_high_f: Option<i32>,
    pub date: NaiveDate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TempStat {
    DailyHigh,
    DailyLow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThresholdDirection {
    AtOrAbove,
    AtOrBelow,
    /// Inclusive integer range `[temperature_f, range_high_f]`.
    Between,
}

/// A point-forecast snapshot pulled from NOAA NWS for a specific lat/lon.
/// Source of truth for converting to a probability over a market's threshold.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Forecast {
    pub lat: f64,
    pub lon: f64,
    pub fetched_at: DateTime<Utc>,
    /// When NWS generated this forecast (`properties.updateTime` /
    /// `generatedAt`). Distinct from `fetched_at`: NWS may have issued the
    /// forecast 90 min ago and we just polled it. Backtests and lockout
    /// windows want the *issue* time, not our fetch time.
    #[serde(default)]
    pub generated_at: Option<DateTime<Utc>>,
    pub periods: Vec<ForecastPeriod>,
}

/// One 12-hour period in the NWS 7-day forecast. NWS alternates day/night.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForecastPeriod {
    /// "Today", "Tonight", "Wednesday", "Wednesday Night", etc.
    pub name: String,
    /// True for daytime period (corresponds to daily HIGH); false for night (LOW).
    pub is_daytime: bool,
    /// Temperature in °F (NWS always returns Fahrenheit for US points).
    pub temperature_f: i32,
    /// Probability of precipitation in percent (0–100), if NWS provided one.
    pub precipitation_probability_pct: Option<i32>,
    pub start_time: DateTime<Utc>,
    pub end_time: DateTime<Utc>,
    /// Free-form NWS prose ("Sunny, with a high near 76. North wind ...").
    pub detailed_forecast: String,
}

/// Side of a Kalshi binary market.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Yes,
    No,
}

/// Output of the strategy: take a position on this market with this size.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Signal {
    pub id: Uuid,
    pub market_ticker: String,
    pub side: Side,
    /// Limit price in dollars (0.0–1.0). Use the resting opposite-side ask.
    pub limit_price: Decimal,
    /// Number of contracts to buy.
    pub contracts: u32,
    /// Model's probability of YES resolving true.
    pub model_yes_probability: Decimal,
    /// Edge: model_yes_probability − market_yes_price (signed for YES side).
    pub edge: Decimal,
    pub generated_at: DateTime<Utc>,
}

/// An open Kalshi position. Kalshi reports positions by market ticker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub market_ticker: String,
    /// Net YES contracts (positive = long YES, negative = long NO).
    pub net_contracts: i32,
    /// Cost basis in dollars (sum of fills).
    pub cost_basis: Decimal,
    pub opened_at: DateTime<Utc>,
}

/// Best bid/ask for a Kalshi market, in dollars per contract.
///
/// Kalshi orderbooks are binary: there's a YES book and a NO book, but by
/// no-arbitrage `NO ask = 1 - YES bid` and `NO bid = 1 - YES ask`. We
/// only carry the YES side and derive the NO side on demand. Centralised
/// here (rather than in `weather-strategy`) so the scanner, executor,
/// and stale-quote checks can share the same shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderbookQuote {
    pub yes_bid: Option<Decimal>,
    pub yes_ask: Option<Decimal>,
}

impl OrderbookQuote {
    /// Pull the resting top-of-book directly from a `KalshiMarket`. The
    /// scanner populates these fields from `/markets`.
    pub fn from_market(m: &KalshiMarket) -> Self {
        Self {
            yes_bid: m.yes_bid,
            yes_ask: m.yes_ask,
        }
    }

    /// YES ask is the price you pay to buy YES.
    pub fn yes_ask(&self) -> Option<Decimal> {
        self.yes_ask
    }

    /// NO ask = 1 − YES bid. Selling YES at the bid is equivalent to
    /// buying NO at this implied price; Kalshi's orderbook docs make this
    /// explicit.
    pub fn no_ask(&self) -> Option<Decimal> {
        self.yes_bid.map(|b| Decimal::ONE - b)
    }

    /// YES bid-ask spread, when both sides are quoted.
    pub fn yes_spread(&self) -> Option<Decimal> {
        match (self.yes_ask, self.yes_bid) {
            (Some(a), Some(b)) => Some(a - b),
            _ => None,
        }
    }
}
