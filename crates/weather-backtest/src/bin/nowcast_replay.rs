//! `nowcast-replay` — same-day nowcast over the TWC-validated climate days.
//!
//! For each mapped city and each local-standard-time climate day in the
//! window, this rebuilds the official running high and low from Iowa
//! State 1-minute ASOS (5-minute mean, round half away from zero) and
//! prices every settled Kalshi bracket at a few hours through the day.
//! The forecast prior is the archived GFS run for that date
//! (`historical-forecast-api`, hourly extreme inside the climate window),
//! with σ = the bot's settlement-day static value. Nothing here is fit
//! on these days.
//!
//! A day is scored only when The Weather Company final integer matches
//! the NWS CLI integer. The label for Brier and P&L is the Kalshi
//! settlement (`yes` / `no`), which is what a contract pays.
//!
//! Paper entries use `weather_strategy::decide`: edge, fees, spread, EV,
//! and the price band. A probability near 0 or 1 does not skip the band.
//! The book is held to the climate-day close and is capped at the live
//! risk defaults as an open book: $5 per position, $50 open, 10 open,
//! $100 bankroll. The live loop resets the $50 counter every pass; this
//! replay does not, so the reported P&L cannot stack a fresh $50 every hour.
//!
//!   cargo run -p weather-backtest --bin nowcast-replay -- --start 2026-11-16 --end 2026-11-29

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use clap::Parser;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use weather_config::StrategyConfig;
use weather_forecast::{
    official_extreme, HistoricalForecast, HistoricalForecastClient, IemAsosClient, IemCliClient,
    TempSample, TwcClimateClient, TwcObservation,
};
use weather_pricing::{
    forecast_yes_probability, hour_into_window, nowcast_yes_probability, sigma_for_horizon,
    NowcastObs,
};
use weather_scanner::{KalshiClient, PeriodInterval};
use weather_strategy::{decide, estimate_fee_per_contract, Decision, FeeModel};
use weather_types::{
    cities, daily_high_window_utc, daily_low_window_utc, CitySpec, KalshiMarket, Side, TempStat,
    ThresholdDirection, WeatherThreshold,
};

const KALSHI_URL: &str = "https://api.elections.kalshi.com/trade-api/v2";
const HOURS_LST: [i64; 6] = [8, 11, 14, 16, 18, 21];
const MAX_OPEN_POSITIONS: usize = 10;

fn max_position_usd() -> Decimal {
    Decimal::from(5)
}

fn max_open_usd() -> Decimal {
    Decimal::from(50)
}

#[derive(Debug, Parser)]
#[command(
    name = "nowcast-replay",
    about = "Replay the same-day nowcast over TWC-validated climate days"
)]
struct Args {
    /// First climate day, inclusive (YYYY-MM-DD).
    #[arg(long, default_value = "2026-11-16")]
    start: NaiveDate,
    /// Last climate day, inclusive.
    #[arg(long, default_value = "2026-11-29")]
    end: NaiveDate,
}

#[derive(Clone, Copy, Default)]
struct Score {
    n: u64,
    brier: f64,
    log_loss: f64,
}

impl Score {
    fn add(&mut self, probability: f64, outcome: f64) {
        let p = probability.clamp(1e-4, 1.0 - 1e-4);
        self.n += 1;
        self.brier += (p - outcome).powi(2);
        self.log_loss += -(outcome * p.ln() + (1.0 - outcome) * (1.0 - p).ln());
    }

    fn mean_brier(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.brier / self.n as f64
        }
    }

    fn mean_log_loss(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.log_loss / self.n as f64
        }
    }
}

type CliDays = HashMap<NaiveDate, (Option<i32>, Option<i32>)>;

struct Candidate {
    as_of: DateTime<Utc>,
    settle_at: DateTime<Utc>,
    ticker: String,
    city: String,
    probability: f64,
    outcome: f64,
    threshold: WeatherThreshold,
    market: KalshiMarket,
}

struct OpenPosition {
    exposure: Decimal,
    settle_at: DateTime<Utc>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.end < args.start {
        anyhow::bail!("--end is before --start");
    }
    let dates = dates_inclusive(args.start, args.end);
    println!(
        "nowcast replay  {} .. {}  ({} climate days, hours LST {})",
        args.start,
        args.end,
        dates.len(),
        HOURS_LST
            .iter()
            .map(|h| h.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    println!(
        "prior: archived GFS hourly extreme inside the LST window, σ = {:.1}°F (settlement-day static table)",
        sigma_for_horizon(0)
    );
    println!("parameters were not fit on this window");

    let twc_client = TwcClimateClient::weather_com_default();
    let cli_client = IemCliClient::iem_default();
    let asos_client = IemAsosClient::iem_default();
    let gfs_client = HistoricalForecastClient::open_meteo();

    let mut twc_by_date: HashMap<NaiveDate, Vec<TwcObservation>> = HashMap::new();
    for date in &dates {
        match twc_client.fetch_date(*date).await {
            Ok(day) => {
                twc_by_date.insert(*date, day.observations);
            }
            Err(e) => println!("  TWC {date} fetch failed: {e}"),
        }
    }

    let mut asos_by_city: HashMap<String, Vec<TempSample>> = HashMap::new();
    let mut cli_by_city: HashMap<String, CliDays> = HashMap::new();
    let mut gfs_by_city: HashMap<String, HistoricalForecast> = HashMap::new();
    let gfs_start = args.start - Duration::days(1);
    let gfs_end = args.end + Duration::days(1);
    for city in cities() {
        let (range_start, _) = daily_high_window_utc(city, args.start);
        let (_, range_end) = daily_high_window_utc(city, args.end);
        match fetch_asos_retry(&asos_client, city.icao, range_start, range_end).await {
            Ok(samples) => {
                println!(
                    "  ASOS {} {}: {} minutes",
                    city.kalshi_code,
                    city.icao,
                    samples.len()
                );
                asos_by_city.insert(city.icao.to_string(), samples);
            }
            Err(e) => println!("  ASOS {} failed: {e}", city.icao),
        }
        let mut days = HashMap::new();
        for (year, month) in months_touched(&dates) {
            match cli_client.fetch_month(city.icao, year, month).await {
                Ok(rows) => {
                    for row in rows {
                        days.insert(row.date, (row.high_f, row.low_f));
                    }
                }
                Err(e) => println!("  CLI {} {year}-{month:02} failed: {e}", city.icao),
            }
        }
        cli_by_city.insert(city.icao.to_string(), days);
        match gfs_client
            .fetch_range(city.lat, city.lon, gfs_start, gfs_end)
            .await
        {
            Ok(forecast) => {
                gfs_by_city.insert(city.kalshi_code.to_string(), forecast);
            }
            Err(e) => println!("  GFS {} failed: {e}", city.kalshi_code),
        }
    }

    let kalshi = Arc::new(KalshiClient::new(KALSHI_URL.to_string()));
    let lookback = (Utc::now().date_naive() - args.start).num_days() + 3;
    let mut raw_markets = Vec::new();
    for city in cities() {
        for series in live_series(city) {
            match kalshi
                .list_settled_markets_in_series(series, lookback)
                .await
            {
                Ok(markets) => raw_markets.extend(markets),
                Err(e) => println!("  Kalshi {series} failed: {e}"),
            }
        }
    }
    println!("settled markets fetched: {}", raw_markets.len());

    let mut jobs = Vec::new();
    for market in &raw_markets {
        let Some(threshold) = weather_scanner::parse_weather_threshold_with_bounds(
            &market.ticker,
            &market.strike_type,
            market.floor_strike,
            market.cap_strike,
        ) else {
            continue;
        };
        if threshold.date < args.start || threshold.date > args.end {
            continue;
        }
        let Some(city) = weather_types::lookup_city(&threshold.city) else {
            continue;
        };
        let (start, end) = window_for(city, &threshold);
        let series = series_of(&market.event_ticker);
        jobs.push((
            market.clone(),
            threshold,
            series,
            start.timestamp(),
            end.timestamp(),
        ));
    }
    println!("brackets in the window: {}", jobs.len());

    let sem = Arc::new(Semaphore::new(6));
    let mut set = JoinSet::new();
    for (idx, (market, threshold, series, start_ts, end_ts)) in jobs.iter().cloned().enumerate() {
        let client = kalshi.clone();
        let sem = sem.clone();
        let ticker = market.ticker.clone();
        set.spawn(async move {
            let _permit = sem.acquire().await.expect("semaphore open");
            let candles = client
                .fetch_candlesticks(&series, &ticker, start_ts, end_ts, PeriodInterval::OneHour)
                .await
                .unwrap_or_default();
            (idx, candles)
        });
        let _ = (threshold, market);
    }
    let mut candles_by_idx: HashMap<usize, Vec<weather_scanner::Candlestick>> = HashMap::new();
    let total_jobs = jobs.len();
    let mut finished = 0usize;
    while let Some(joined) = set.join_next().await {
        finished += 1;
        if finished.is_multiple_of(250) || finished == total_jobs {
            println!("  candles {finished}/{total_jobs}");
        }
        if let Ok((idx, candles)) = joined {
            candles_by_idx.insert(idx, candles);
        }
    }

    let mut candidates = Vec::new();
    let mut nowcast_score = Score::default();
    let mut prior_score = Score::default();
    let mut market_score = Score::default();
    let mut paired_nowcast = Score::default();
    let mut by_hour: HashMap<i64, Score> = HashMap::new();
    let mut by_stat: HashMap<&'static str, Score> = HashMap::new();
    let mut bins = [Bin::default(); 10];
    let mut skipped_untrusted = 0u64;
    let mut skipped_no_obs = 0u64;
    let mut skipped_no_forecast = 0u64;
    let mut settlement_mismatch = 0u64;
    let mut scored_rows = 0u64;
    let mut with_book = 0u64;

    for (idx, (market, threshold, _series, _start, _end)) in jobs.iter().enumerate() {
        let Some(city) = weather_types::lookup_city(&threshold.city) else {
            continue;
        };
        let Some(yes_won) = market.result.as_deref().and_then(parse_yes) else {
            continue;
        };
        let trust = day_is_trusted(
            &twc_by_date,
            &cli_by_city,
            city.icao,
            threshold.date,
            threshold.stat,
        );
        if trust != Trust::Match {
            skipped_untrusted += 1;
            continue;
        }
        if let Some(temp) = trusted_temp(&twc_by_date, city.icao, threshold.date, threshold.stat) {
            if implies_yes(temp, threshold) != yes_won {
                settlement_mismatch += 1;
            }
        }
        let Some(samples) = asos_by_city.get(city.icao) else {
            skipped_no_obs += 1;
            continue;
        };
        let Some(forecast) = gfs_by_city.get(city.kalshi_code) else {
            skipped_no_forecast += 1;
            continue;
        };
        let Some(mu) = forecast_mu(forecast, city, threshold) else {
            skipped_no_forecast += 1;
            continue;
        };
        let (start, end) = window_for(city, threshold);
        let candles = candles_by_idx.get(&idx).map(Vec::as_slice).unwrap_or(&[]);
        let outcome = if yes_won { 1.0 } else { 0.0 };
        let stat_name = match threshold.stat {
            TempStat::DailyHigh => "high",
            TempStat::DailyLow => "low",
        };
        for hour in HOURS_LST {
            let as_of = start + Duration::hours(hour);
            if as_of >= end {
                continue;
            }
            let Some(extreme) = official_extreme(
                samples,
                start,
                end,
                as_of,
                matches!(threshold.stat, TempStat::DailyHigh),
            ) else {
                skipped_no_obs += 1;
                continue;
            };
            let obs = NowcastObs {
                exact_f: extreme.exact_f,
                rounded_f: extreme.rounded_f,
                latest_f: extreme.latest_f,
                hour_lst: hour_into_window(as_of, start),
                dense: extreme.dense,
                forecast_mu_f: mu as f64,
                forecast_sigma_f: sigma_for_horizon(0),
                coverage: extreme.coverage,
            };
            let probability = nowcast_yes_probability(threshold, &obs);
            let prior = forecast_yes_probability(mu, threshold, sigma_for_horizon(0));
            nowcast_score.add(probability, outcome);
            prior_score.add(prior, outcome);
            by_hour.entry(hour).or_default().add(probability, outcome);
            by_stat
                .entry(stat_name)
                .or_default()
                .add(probability, outcome);
            let bin = ((probability * 10.0).floor() as usize).min(9);
            bins[bin].add(probability, outcome);
            scored_rows += 1;
            let Some(candle) = book_at(candles, as_of) else {
                continue;
            };
            let bid = candle.yes_bid.close;
            let ask = candle.yes_ask.close;
            if bid <= Decimal::ZERO || ask <= Decimal::ZERO || ask < bid {
                continue;
            }
            let mid = ((bid + ask) / Decimal::new(2, 0)).to_f64().unwrap_or(0.5);
            market_score.add(mid, outcome);
            paired_nowcast.add(probability, outcome);
            with_book += 1;
            let quoted = quoted_market(market, threshold, bid, ask);
            candidates.push(Candidate {
                as_of,
                settle_at: end,
                ticker: market.ticker.clone(),
                city: city.kalshi_code.to_string(),
                probability,
                outcome,
                threshold: threshold.clone(),
                market: quoted,
            });
        }
    }

    candidates.sort_by_key(|c| c.as_of);
    let (pnl, trade_report) = paper_book(&candidates);

    println!();
    println!("settlement");
    println!("  scored nowcast rows: {scored_rows}");
    println!("  rows with a usable book: {with_book}");
    println!("  brackets skipped (TWC != CLI, or a source missing): {skipped_untrusted}");
    println!("  observation/forecast gaps inside trusted days: {skipped_no_obs} obs, {skipped_no_forecast} forecast");
    println!("  trusted days where the TWC integer disagrees with the Kalshi result: {settlement_mismatch}");
    println!();
    println!("calibration (label = Kalshi yes/no, probability clamped only inside the log loss)");
    print_score("nowcast, all trusted rows", &nowcast_score);
    print_score("GFS prior, same rows", &prior_score);
    print_score("nowcast, rows with a book", &paired_nowcast);
    print_score("market mid, rows with a book", &market_score);
    println!();
    println!("nowcast by hour LST");
    let mut hours: Vec<_> = by_hour.iter().collect();
    hours.sort_by_key(|(h, _)| *h);
    for (hour, score) in hours {
        println!(
            "  {hour:>2}h  n={:<6} brier={:.4} logloss={:.4}",
            score.n,
            score.mean_brier(),
            score.mean_log_loss()
        );
    }
    println!("nowcast by stat");
    for (name, score) in &by_stat {
        println!(
            "  {name:<4} n={:<6} brier={:.4} logloss={:.4}",
            score.n,
            score.mean_brier(),
            score.mean_log_loss()
        );
    }
    println!("reliability (nowcast, all trusted rows)");
    println!("  bin        n   mean_p   outcome");
    for (i, bin) in bins.iter().enumerate() {
        if bin.n == 0 {
            continue;
        }
        println!(
            "  {:>2}-{:<3} {:>6}  {:>6.3}   {:>6.3}",
            i * 10,
            (i + 1) * 10,
            bin.n,
            bin.mean_p(),
            bin.outcome_rate()
        );
    }
    println!();
    println!(
        "paper book (open cap ${}, ${}/position, {MAX_OPEN_POSITIONS} positions, held to the climate-day end)",
        max_open_usd(),
        max_position_usd()
    );
    println!("  signals the edge gate accepted: {}", trade_report.signals);
    println!(
        "  rejected because the book was full: {}",
        trade_report.capped
    );
    println!(
        "  filled: {} ({} YES, {} NO)",
        trade_report.filled, trade_report.yes_fills, trade_report.no_fills
    );
    println!(
        "  wins: {}  losses: {}",
        trade_report.wins, trade_report.losses
    );
    println!("  fees: ${:.2}", trade_report.fees);
    println!("  net P&L after fees: ${:.2}", pnl);
    println!("  cities traded: {}", trade_report.cities.len());
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trust {
    Match,
    Untrusted,
}

fn day_is_trusted(
    twc: &HashMap<NaiveDate, Vec<TwcObservation>>,
    cli: &HashMap<String, CliDays>,
    icao: &str,
    date: NaiveDate,
    stat: TempStat,
) -> Trust {
    let Some(twc_temp) = trusted_temp(twc, icao, date, stat) else {
        return Trust::Untrusted;
    };
    let Some(cli_temp) = cli
        .get(icao)
        .and_then(|days| days.get(&date))
        .and_then(|(high, low)| match stat {
            TempStat::DailyHigh => *high,
            TempStat::DailyLow => *low,
        })
    else {
        return Trust::Untrusted;
    };
    if twc_temp == cli_temp {
        Trust::Match
    } else {
        Trust::Untrusted
    }
}

fn trusted_temp(
    twc: &HashMap<NaiveDate, Vec<TwcObservation>>,
    icao: &str,
    date: NaiveDate,
    stat: TempStat,
) -> Option<i32> {
    twc.get(&date).and_then(|rows| {
        rows.iter()
            .find(|row| row.icao.eq_ignore_ascii_case(icao) && row.is_final())
            .and_then(|row| row.temp_f(matches!(stat, TempStat::DailyHigh)))
    })
}

fn implies_yes(temp: i32, threshold: &WeatherThreshold) -> bool {
    let high = threshold.range_high_f.unwrap_or(threshold.temperature_f);
    match threshold.direction {
        ThresholdDirection::AtOrAbove => temp >= threshold.temperature_f,
        ThresholdDirection::AtOrBelow => temp <= threshold.temperature_f,
        ThresholdDirection::Between => (threshold.temperature_f..=high).contains(&temp),
    }
}

fn forecast_mu(
    forecast: &HistoricalForecast,
    city: &CitySpec,
    threshold: &WeatherThreshold,
) -> Option<i32> {
    match threshold.stat {
        TempStat::DailyHigh => forecast.daily_high(city, threshold.date),
        TempStat::DailyLow => forecast.daily_low(city, threshold.date),
    }
}

fn window_for(city: &CitySpec, threshold: &WeatherThreshold) -> (DateTime<Utc>, DateTime<Utc>) {
    match threshold.stat {
        TempStat::DailyHigh => daily_high_window_utc(city, threshold.date),
        TempStat::DailyLow => daily_low_window_utc(city, threshold.date),
    }
}

fn live_series(city: &CitySpec) -> Vec<&'static str> {
    let mut series = Vec::new();
    if let Some(high) = city.high_series.first().copied() {
        series.push(high);
    }
    if let Some(low) = city
        .low_series
        .iter()
        .copied()
        .find(|ticker| ticker.starts_with("KXLOWT"))
    {
        series.push(low);
    }
    series
}

fn series_of(event_ticker: &str) -> String {
    event_ticker
        .rsplit_once('-')
        .map(|(series, _)| series.to_string())
        .unwrap_or_else(|| event_ticker.to_string())
}

fn parse_yes(result: &str) -> Option<bool> {
    match result {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

fn book_at(
    candles: &[weather_scanner::Candlestick],
    as_of: DateTime<Utc>,
) -> Option<&weather_scanner::Candlestick> {
    let ts = as_of.timestamp();
    candles
        .iter()
        .filter(|candle| candle.end_period_ts <= ts + 30)
        .max_by_key(|candle| candle.end_period_ts)
}

fn quoted_market(
    raw: &weather_scanner::RawMarket,
    threshold: &WeatherThreshold,
    yes_bid: Decimal,
    yes_ask: Decimal,
) -> KalshiMarket {
    KalshiMarket {
        ticker: raw.ticker.clone(),
        series_ticker: series_of(&raw.event_ticker),
        event_ticker: raw.event_ticker.clone(),
        title: raw.title.clone(),
        yes_sub_title: raw.yes_sub_title.clone(),
        resolution_date: threshold.date,
        close_time: raw.close_time,
        yes_ask: Some(yes_ask),
        yes_bid: Some(yes_bid),
        last_price: None,
        volume: Decimal::ZERO,
        open_interest: Decimal::ZERO,
    }
}

struct TradeReport {
    signals: u64,
    capped: u64,
    filled: u64,
    yes_fills: u64,
    no_fills: u64,
    wins: u64,
    losses: u64,
    fees: Decimal,
    cities: HashSet<String>,
}

fn paper_book(candidates: &[Candidate]) -> (Decimal, TradeReport) {
    let strategy = paper_strategy();
    let fees = FeeModel::default();
    let bankroll = Decimal::new(100, 0);
    let mut open: Vec<OpenPosition> = Vec::new();
    let mut held: HashSet<String> = HashSet::new();
    let mut open_exposure = Decimal::ZERO;
    let mut report = TradeReport {
        signals: 0,
        capped: 0,
        filled: 0,
        yes_fills: 0,
        no_fills: 0,
        wins: 0,
        losses: 0,
        fees: Decimal::ZERO,
        cities: HashSet::new(),
    };
    let mut pnl = Decimal::ZERO;
    for candidate in candidates {
        let mut still_open = Vec::new();
        for position in open.drain(..) {
            if position.settle_at <= candidate.as_of {
                open_exposure -= position.exposure;
            } else {
                still_open.push(position);
            }
        }
        open = still_open;
        if held.contains(&candidate.ticker) {
            continue;
        }
        let decision = decide(
            &candidate.market,
            &nowcast_pricing(candidate),
            &strategy,
            &fees,
            bankroll,
        );
        let Decision::Trade(signal, _) = decision else {
            continue;
        };
        report.signals += 1;
        if open.len() >= MAX_OPEN_POSITIONS || open_exposure >= max_open_usd() {
            report.capped += 1;
            continue;
        }
        let price = signal.limit_price;
        if price <= Decimal::ZERO {
            continue;
        }
        let by_position = (max_position_usd() / price).floor().to_u32().unwrap_or(0);
        let room = ((max_open_usd() - open_exposure) / price)
            .floor()
            .to_u32()
            .unwrap_or(0);
        let contracts = signal.contracts.min(by_position).min(room);
        if contracts == 0 {
            report.capped += 1;
            continue;
        }
        let fee_per = estimate_fee_per_contract(price, &fees);
        let fee = fee_per * Decimal::from(contracts);
        let exposure = price * Decimal::from(contracts);
        let won = match signal.side {
            Side::Yes => candidate.outcome > 0.5,
            Side::No => candidate.outcome < 0.5,
        };
        let payout = if won {
            Decimal::from(contracts)
        } else {
            Decimal::ZERO
        };
        pnl += payout - exposure - fee;
        report.fees += fee;
        report.filled += 1;
        report.cities.insert(candidate.city.clone());
        match signal.side {
            Side::Yes => report.yes_fills += 1,
            Side::No => report.no_fills += 1,
        }
        if won {
            report.wins += 1;
        } else {
            report.losses += 1;
        }
        held.insert(candidate.ticker.clone());
        open.push(OpenPosition {
            exposure,
            settle_at: candidate.settle_at,
        });
        open_exposure += exposure;
    }
    (pnl, report)
}

fn nowcast_pricing(candidate: &Candidate) -> weather_pricing::ModelPricing {
    weather_pricing::ModelPricing {
        yes_probability: Decimal::from_f64(candidate.probability).unwrap_or(Decimal::ZERO),
        forecast_temp_f: candidate.threshold.temperature_f,
        sigma_f: sigma_for_horizon(0),
        horizon_days: 0,
        settlement_station: "",
        sigma_source: weather_pricing::SIGMA_SOURCE_NOWCAST,
    }
}

fn paper_strategy() -> StrategyConfig {
    StrategyConfig {
        min_edge: Decimal::new(5, 2),
        kelly_fraction: Decimal::new(25, 2),
        safety_buffer: Decimal::new(2, 2),
        fee_multiplier: Decimal::ONE,
        max_spread: Decimal::new(10, 2),
        min_price: Decimal::new(20, 2),
        max_price: Decimal::new(92, 2),
    }
}

fn print_score(label: &str, score: &Score) {
    println!(
        "  {label:<32} n={:<6} brier={:.4} logloss={:.4}",
        score.n,
        score.mean_brier(),
        score.mean_log_loss()
    );
}

#[derive(Clone, Copy, Default)]
struct Bin {
    n: u64,
    p_sum: f64,
    y_sum: f64,
}

impl Bin {
    fn add(&mut self, probability: f64, outcome: f64) {
        self.n += 1;
        self.p_sum += probability;
        self.y_sum += outcome;
    }

    fn mean_p(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.p_sum / self.n as f64
        }
    }

    fn outcome_rate(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.y_sum / self.n as f64
        }
    }
}

async fn fetch_asos_retry(
    client: &IemAsosClient,
    icao: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<TempSample>> {
    let mut last_error = None;
    for attempt in 0..3 {
        match client.fetch_1min(icao, start, end).await {
            Ok(samples) => return Ok(samples),
            Err(e) => {
                let message = e.to_string();
                last_error = Some(message);
                tokio::time::sleep(std::time::Duration::from_secs(2 * (attempt + 1))).await;
            }
        }
    }
    Err(anyhow::Error::msg(
        last_error.unwrap_or_else(|| "1-minute fetch failed".to_string()),
    ))
}

fn dates_inclusive(start: NaiveDate, end: NaiveDate) -> Vec<NaiveDate> {
    let mut out = Vec::new();
    let mut day = start;
    while day <= end {
        out.push(day);
        day += Duration::days(1);
    }
    out
}

fn months_touched(dates: &[NaiveDate]) -> Vec<(i32, u32)> {
    use chrono::Datelike;
    let mut out = Vec::new();
    for date in dates {
        let key = (date.year(), date.month());
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}
