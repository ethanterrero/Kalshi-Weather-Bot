//! `fairvalue-replay` — bias, calibration, and a fee-adjusted residual.
//!
//! The test window is 2026-11-16 .. 2026-11-29. Nothing in that window
//! chooses a parameter.
//!
//! * Station bias for GFS, ECMWF IFS, and HRRR is the mean
//!   (CLI − hourly extreme) on 2026-10-01 .. 2026-10-31. A day is
//!   dropped when a final Weather Company integer exists and differs
//!   from CLI. October days with no Weather Company row still use CLI:
//!   the feed is incomplete that far back.
//! * The nowcast prior on every later day is the mean of the
//!   bias-corrected models. σ is the cross-model sample spread, floored
//!   at 1.2°F (1.6°F when only one model returned). HRRR is not in the
//!   blend: on this API `gfs_hrrr` and `ncep_hrrr_conus` returned the
//!   same hours as `gfs_seamless` (48/48 on 15–16 Oct 2026).
//! * Platt and the shrink toward the market mid are fit on
//!   2026-11-01 .. 2026-11-10.
//! * The disagreement threshold is the validation-window value
//!   (2026-11-11 .. 2026-11-15) with the best uncapped paper P&L, and
//!   only if that P&L is positive with at least 15 fills. Otherwise the
//!   frozen policy does not trade.
//!
//! NBM percentiles are not in this run. Open-Meteo's ensemble archive
//! returns the member schema for October 2026 with every temperature
//! null, and the NWS gridpoint feed is a current forecast, not a
//! history.
//!
//! Minute coverage under 0.50 is skipped. Coverage under 0.80 widens
//! the nowcast. Those cutoffs were set before this run.
//!
//!   cargo run -p weather-backtest --bin fairvalue-replay

use anyhow::Result;
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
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
    apply_platt, blend_toward_market, ensemble_prior, fit_market_shrink, fit_platt,
    hour_into_window, mean_bias, nowcast_yes_probability, NowcastObs, PlattMap, COVERAGE_SKIP,
    COVERAGE_WIDEN,
};
use weather_scanner::{KalshiClient, PeriodInterval};
use weather_strategy::{decide, estimate_fee_per_contract, Decision, FeeModel};
use weather_types::{
    cities, daily_high_window_utc, daily_low_window_utc, CitySpec, KalshiMarket, Side, TempStat,
    ThresholdDirection, WeatherThreshold,
};

const KALSHI_URL: &str = "https://api.elections.kalshi.com/trade-api/v2";
const MODELS: [&str; 2] = ["gfs_seamless", "ecmwf_ifs025"];
const HOURS_LST: [i64; 6] = [8, 11, 14, 16, 18, 21];
const THRESHOLDS: [f64; 8] = [0.02, 0.04, 0.06, 0.08, 0.10, 0.12, 0.15, 0.20];
const MAX_OPEN_POSITIONS: usize = 10;
const MIN_VALIDATION_FILLS: u64 = 15;

fn max_position_usd() -> Decimal {
    Decimal::from(5)
}

fn max_open_usd() -> Decimal {
    Decimal::from(50)
}

fn ymd(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("fixed calendar date")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slice {
    Fit,
    Val,
    Test,
}

type CliDays = HashMap<NaiveDate, (Option<i32>, Option<i32>)>;
type ModelSet = [Option<HistoricalForecast>; 2];

struct Row {
    as_of: DateTime<Utc>,
    settle_at: DateTime<Utc>,
    ticker: String,
    city: String,
    hour: i64,
    raw_p: f64,
    outcome: f64,
    mid: Option<f64>,
    market: Option<KalshiMarket>,
    threshold: WeatherThreshold,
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

struct Fill {
    hour: i64,
    city: String,
    side: &'static str,
    bucket: &'static str,
    pnl: Decimal,
    per_contract: f64,
}

struct OpenPosition {
    exposure: Decimal,
    settle_at: DateTime<Utc>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let bias_start = ymd(2026, 10, 1);
    let bias_end = ymd(2026, 10, 31);
    let fit_start = ymd(2026, 11, 1);
    let fit_end = ymd(2026, 11, 10);
    let val_end = ymd(2026, 11, 15);
    let test_start = ymd(2026, 11, 16);
    let test_end = ymd(2026, 11, 29);
    println!("fairvalue replay");
    println!("  bias     {bias_start} .. {bias_end}   (CLI, drop a day if TWC exists and differs)");
    println!("  fit      {fit_start} .. {fit_end}   Platt + shrink toward the mid");
    println!(
        "  validate {} .. {val_end}   disagreement threshold",
        ymd(2026, 11, 11)
    );
    println!("  test     {test_start} .. {test_end}   scored once, not used to fit");
    println!(
        "  models   {}  (HRRR archive matched GFS; NBM archive unavailable)",
        MODELS.join(", ")
    );
    println!("  coverage skip < {COVERAGE_SKIP:.2}, widen < {COVERAGE_WIDEN:.2}");

    let twc_client = TwcClimateClient::weather_com_default();
    let cli_client = IemCliClient::iem_default();
    let asos_client = IemAsosClient::iem_default();
    let forecast_client = HistoricalForecastClient::open_meteo();

    let dates = dates_inclusive(bias_start, test_end);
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
    let mut models_by_city: HashMap<String, ModelSet> = HashMap::new();
    let fetch_start = bias_start - Duration::days(1);
    let fetch_end = test_end + Duration::days(1);
    for city in cities() {
        let (range_start, _) = daily_high_window_utc(city, bias_start);
        let (_, range_end) = daily_high_window_utc(city, test_end);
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

        let mut set: ModelSet = [None, None];
        for (i, model) in MODELS.iter().enumerate() {
            match fetch_model_retry(
                &forecast_client,
                city.lat,
                city.lon,
                fetch_start,
                fetch_end,
                model,
            )
            .await
            {
                Ok(forecast) => {
                    println!(
                        "  {model} {}: {} hours",
                        city.kalshi_code,
                        forecast.times.len()
                    );
                    set[i] = Some(forecast);
                }
                Err(e) => println!("  {model} {} failed: {e}", city.kalshi_code),
            }
        }
        models_by_city.insert(city.kalshi_code.to_string(), set);
    }

    let biases = fit_biases(
        &models_by_city,
        &cli_by_city,
        &twc_by_date,
        bias_start,
        bias_end,
    );
    print_biases(&biases);

    let kalshi = Arc::new(KalshiClient::new(KALSHI_URL.to_string()));
    let lookback = (Utc::now().date_naive() - fit_start).num_days() + 3;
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
        if threshold.date < fit_start || threshold.date > test_end {
            continue;
        }
        let Some(city) = weather_types::lookup_city(&threshold.city) else {
            continue;
        };
        let (start, end) = window_for(city, &threshold);
        jobs.push((
            market.clone(),
            threshold,
            series_of(&market.event_ticker),
            start.timestamp(),
            end.timestamp(),
        ));
    }
    println!("brackets in 1-29 Nov: {}", jobs.len());

    let sem = Arc::new(Semaphore::new(6));
    let mut set = JoinSet::new();
    for (idx, (market, _threshold, series, start_ts, end_ts)) in jobs.iter().cloned().enumerate() {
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

    let mut fit_rows = Vec::new();
    let mut val_rows = Vec::new();
    let mut test_rows = Vec::new();
    let mut skipped_untrusted = 0u64;
    let mut skipped_gap = 0u64;
    let mut widened = 0u64;
    let mut skipped_no_forecast = 0u64;
    let mut settlement_mismatch = 0u64;

    for (idx, (market, threshold, _series, _start, _end)) in jobs.iter().enumerate() {
        let Some(city) = weather_types::lookup_city(&threshold.city) else {
            continue;
        };
        let Some(slice) = slice_of(threshold.date, fit_end, val_end, test_start) else {
            continue;
        };
        let Some(yes_won) = market.result.as_deref().and_then(parse_yes) else {
            continue;
        };
        if !november_label_ok(
            &twc_by_date,
            &cli_by_city,
            city.icao,
            threshold.date,
            threshold.stat,
        ) {
            skipped_untrusted += 1;
            continue;
        }
        if let Some(temp) = twc_temp(&twc_by_date, city.icao, threshold.date, threshold.stat) {
            if implies_yes(temp, threshold) != yes_won {
                settlement_mismatch += 1;
            }
        }
        let Some(samples) = asos_by_city.get(city.icao) else {
            skipped_gap += 1;
            continue;
        };
        let Some(models) = models_by_city.get(city.kalshi_code) else {
            skipped_no_forecast += 1;
            continue;
        };
        let high = matches!(threshold.stat, TempStat::DailyHigh);
        let Some((mu, sigma)) = prior_for(models, &biases, city, threshold.date, high) else {
            skipped_no_forecast += 1;
            continue;
        };
        let (start, end) = window_for(city, threshold);
        let candles = candles_by_idx.get(&idx).map(Vec::as_slice).unwrap_or(&[]);
        let outcome = if yes_won { 1.0 } else { 0.0 };
        for hour in HOURS_LST {
            let as_of = start + Duration::hours(hour);
            if as_of >= end {
                continue;
            }
            let Some(extreme) = official_extreme(samples, start, end, as_of, high) else {
                skipped_gap += 1;
                continue;
            };
            if extreme.coverage < COVERAGE_SKIP {
                skipped_gap += 1;
                continue;
            }
            if extreme.coverage < COVERAGE_WIDEN {
                widened += 1;
            }
            let obs = NowcastObs {
                exact_f: extreme.exact_f,
                rounded_f: extreme.rounded_f,
                latest_f: extreme.latest_f,
                hour_lst: hour_into_window(as_of, start),
                dense: extreme.dense,
                forecast_mu_f: mu,
                forecast_sigma_f: sigma,
                coverage: extreme.coverage,
            };
            let raw_p = nowcast_yes_probability(threshold, &obs);
            let book = book_at(candles, as_of).and_then(|candle| {
                let bid = candle.yes_bid.close;
                let ask = candle.yes_ask.close;
                if bid <= Decimal::ZERO || ask <= Decimal::ZERO || ask < bid {
                    None
                } else {
                    let mid = ((bid + ask) / Decimal::new(2, 0)).to_f64();
                    Some((mid, quoted_market(market, threshold, bid, ask)))
                }
            });
            let row = Row {
                as_of,
                settle_at: end,
                ticker: market.ticker.clone(),
                city: city.kalshi_code.to_string(),
                hour,
                raw_p,
                outcome,
                mid: book.as_ref().and_then(|(mid, _)| *mid),
                market: book.map(|(_, quoted)| quoted),
                threshold: threshold.clone(),
            };
            match slice {
                Slice::Fit => fit_rows.push(row),
                Slice::Val => val_rows.push(row),
                Slice::Test => test_rows.push(row),
            }
        }
    }

    println!();
    println!("rows after the coverage skip");
    println!(
        "  fit {}  validate {}  test {}",
        fit_rows.len(),
        val_rows.len(),
        test_rows.len()
    );
    println!("  skipped (untrusted label): {skipped_untrusted}");
    println!("  skipped (no minute file, or coverage < {COVERAGE_SKIP:.2}): {skipped_gap}");
    println!("  widened (coverage < {COVERAGE_WIDEN:.2}, still scored): {widened}");
    println!("  skipped (no model prior): {skipped_no_forecast}");
    println!("  TWC integer vs Kalshi result mismatches: {settlement_mismatch}");

    let platt_pairs: Vec<(f64, f64)> = fit_rows
        .iter()
        .map(|row| (row.raw_p, row.outcome))
        .collect();
    let platt = fit_platt(&platt_pairs);
    let shrink_pairs: Vec<(f64, f64, f64)> = fit_rows
        .iter()
        .filter_map(|row| {
            let mid = row.mid?;
            Some((apply_platt(row.raw_p, platt), mid, row.outcome))
        })
        .collect();
    let shrink = fit_market_shrink(&shrink_pairs);
    println!();
    println!("fit on {} .. {} only", fit_start, fit_end);
    println!(
        "  Platt slope {:.4}  intercept {:.4}  (n={})",
        platt.slope,
        platt.intercept,
        platt_pairs.len()
    );
    println!(
        "  shrink weight {:.4}  (n with a book = {})",
        shrink,
        shrink_pairs.len()
    );
    println!(
        "FROZEN platt_slope={:.6} platt_intercept={:.6} shrink={:.6}",
        platt.slope, platt.intercept, shrink
    );

    println!();
    println!(
        "validation threshold grid (uncapped $5, one fill per ticker, {} .. {})",
        ymd(2026, 11, 11),
        val_end
    );
    let mut best: Option<(f64, Decimal, u64)> = None;
    for threshold in THRESHOLDS {
        let sim = simulate(&val_rows, platt, shrink, threshold, false);
        println!(
            "  t={threshold:.2}  fills={:<5} pnl=${:.2}",
            sim.filled, sim.pnl
        );
        let improves = best.map(|(_, pnl, _)| sim.pnl > pnl).unwrap_or(true);
        if sim.filled >= MIN_VALIDATION_FILLS && improves {
            best = Some((threshold, sim.pnl, sim.filled));
        }
    }
    let (min_disagreement, trade) = match best {
        Some((threshold, pnl, n)) if pnl > Decimal::ZERO => {
            println!("  chosen t={threshold:.2}  validation pnl=${pnl:.2} on {n} fills");
            (threshold, true)
        }
        Some((threshold, pnl, n)) => {
            println!(
                "  best validation book is still negative (t={threshold:.2}, ${pnl:.2}, {n} fills); frozen policy does not trade"
            );
            (1.0, false)
        }
        None => {
            println!("  no validation threshold had {MIN_VALIDATION_FILLS} fills; frozen policy does not trade");
            (1.0, false)
        }
    };
    println!(
        "FROZEN min_disagreement={min_disagreement:.6} trade={}",
        if trade { "yes" } else { "no" }
    );

    println!();
    println!(
        "held-out test {} .. {} (parameters already frozen)",
        test_start, test_end
    );
    let mut raw_book = Score::default();
    let mut platt_book = Score::default();
    let mut blend_book = Score::default();
    let mut market_book = Score::default();
    let mut raw_all = Score::default();
    let mut blend_all = Score::default();
    let mut bins = [Bin::default(); 10];
    for row in &test_rows {
        let p_cal = apply_platt(row.raw_p, platt);
        let p_blend = match row.mid {
            Some(mid) => blend_toward_market(p_cal, mid, shrink),
            None => p_cal,
        };
        raw_all.add(row.raw_p, row.outcome);
        blend_all.add(p_blend, row.outcome);
        if let Some(mid) = row.mid {
            raw_book.add(row.raw_p, row.outcome);
            platt_book.add(p_cal, row.outcome);
            blend_book.add(p_blend, row.outcome);
            market_book.add(mid, row.outcome);
            let bin = ((p_blend * 10.0).floor() as usize).min(9);
            bins[bin].add(p_blend, row.outcome);
        }
    }
    print_score("raw nowcast, all test rows", &raw_all);
    print_score("blend, all test rows", &blend_all);
    print_score("raw nowcast, rows with a book", &raw_book);
    print_score("Platt only, rows with a book", &platt_book);
    print_score("blend, rows with a book", &blend_book);
    print_score("market mid, rows with a book", &market_book);
    println!("blend reliability on test rows with a book");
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
        "paper book on the test window (open cap ${}, ${}/position, {MAX_OPEN_POSITIONS} positions, held to the climate-day end)",
        max_open_usd(),
        max_position_usd()
    );
    let policy = simulate(&test_rows, platt, shrink, min_disagreement, true);
    println!("  signals the edge gate accepted: {}", policy.signals);
    println!("  rejected because the book was full: {}", policy.capped);
    println!(
        "  filled: {} ({} YES, {} NO)",
        policy.filled, policy.yes_fills, policy.no_fills
    );
    println!("  wins: {}  losses: {}", policy.wins, policy.losses);
    println!("  fees: ${:.2}", policy.fees);
    println!("  net P&L after fees: ${:.2}", policy.pnl);
    println!("  cities traded: {}", policy.cities.len());
    if !trade {
        println!("  policy is do-not-trade because validation P&L was not positive");
    }
    println!();
    println!("policy fills by slice (this is the book above, not a second search)");
    print_fill_slices(&policy.fills);

    println!();
    println!("diagnostic: every test quote, preferred side by fee-adjusted edge");
    println!("  per contract, not a portfolio; quotes overlap across hours");
    println!("  not used to choose the threshold");
    print_diagnostic(&test_rows, platt, shrink);
    Ok(())
}

struct Sim {
    pnl: Decimal,
    signals: u64,
    capped: u64,
    filled: u64,
    yes_fills: u64,
    no_fills: u64,
    wins: u64,
    losses: u64,
    fees: Decimal,
    cities: HashSet<String>,
    fills: Vec<Fill>,
}

fn simulate(
    rows: &[Row],
    platt: PlattMap,
    shrink: f64,
    min_disagreement: f64,
    cap_book: bool,
) -> Sim {
    let strategy = paper_strategy();
    let fees = FeeModel::default();
    let bankroll = Decimal::new(100, 0);
    let mut ordered: Vec<&Row> = rows.iter().collect();
    ordered.sort_by_key(|row| row.as_of);
    let mut open: Vec<OpenPosition> = Vec::new();
    let mut held: HashSet<String> = HashSet::new();
    let mut open_exposure = Decimal::ZERO;
    let mut sim = Sim {
        pnl: Decimal::ZERO,
        signals: 0,
        capped: 0,
        filled: 0,
        yes_fills: 0,
        no_fills: 0,
        wins: 0,
        losses: 0,
        fees: Decimal::ZERO,
        cities: HashSet::new(),
        fills: Vec::new(),
    };
    for row in ordered {
        let mut still_open = Vec::new();
        for position in open.drain(..) {
            if position.settle_at <= row.as_of {
                open_exposure -= position.exposure;
            } else {
                still_open.push(position);
            }
        }
        open = still_open;
        if held.contains(&row.ticker) {
            continue;
        }
        let Some(market) = row.market.as_ref() else {
            continue;
        };
        let Some(mid) = row.mid else {
            continue;
        };
        let p_cal = apply_platt(row.raw_p, platt);
        let p_blend = blend_toward_market(p_cal, mid, shrink);
        if (p_blend - mid).abs() + 1e-9 < min_disagreement {
            continue;
        }
        let pricing = weather_pricing::ModelPricing {
            yes_probability: Decimal::from_f64(p_blend).unwrap_or(Decimal::ZERO),
            forecast_temp_f: row.threshold.temperature_f,
            sigma_f: 1.6,
            horizon_days: 0,
            settlement_station: "",
            sigma_source: weather_pricing::SIGMA_SOURCE_NOWCAST_CALIBRATED,
        };
        let Decision::Trade(signal, _) = decide(market, &pricing, &strategy, &fees, bankroll)
        else {
            continue;
        };
        sim.signals += 1;
        if cap_book && (open.len() >= MAX_OPEN_POSITIONS || open_exposure >= max_open_usd()) {
            sim.capped += 1;
            continue;
        }
        let price = signal.limit_price;
        if price <= Decimal::ZERO {
            continue;
        }
        let by_position = (max_position_usd() / price).floor().to_u32().unwrap_or(0);
        let room = if cap_book {
            ((max_open_usd() - open_exposure) / price)
                .floor()
                .to_u32()
                .unwrap_or(0)
        } else {
            by_position
        };
        let contracts = signal.contracts.min(by_position).min(room);
        if contracts == 0 {
            sim.capped += 1;
            continue;
        }
        let fee_per = estimate_fee_per_contract(price, &fees);
        let fee = fee_per * Decimal::from(contracts);
        let exposure = price * Decimal::from(contracts);
        let won = match signal.side {
            Side::Yes => row.outcome > 0.5,
            Side::No => row.outcome < 0.5,
        };
        let payout = if won {
            Decimal::from(contracts)
        } else {
            Decimal::ZERO
        };
        let trade_pnl = payout - exposure - fee;
        sim.pnl += trade_pnl;
        sim.fees += fee;
        sim.filled += 1;
        sim.cities.insert(row.city.clone());
        let side = match signal.side {
            Side::Yes => {
                sim.yes_fills += 1;
                "YES"
            }
            Side::No => {
                sim.no_fills += 1;
                "NO"
            }
        };
        if won {
            sim.wins += 1;
        } else {
            sim.losses += 1;
        }
        let per_contract = trade_pnl.to_f64().unwrap_or(0.0) / f64::from(contracts);
        sim.fills.push(Fill {
            hour: row.hour,
            city: row.city.clone(),
            side,
            bucket: price_bucket(price.to_f64().unwrap_or(0.0)),
            pnl: trade_pnl,
            per_contract,
        });
        held.insert(row.ticker.clone());
        if cap_book {
            open.push(OpenPosition {
                exposure,
                settle_at: row.settle_at,
            });
            open_exposure += exposure;
        }
    }
    sim
}

fn print_fill_slices(fills: &[Fill]) {
    if fills.is_empty() {
        println!("  (no fills)");
        return;
    }
    print_group("hour LST", fills, |fill| fill.hour.to_string());
    print_group("city", fills, |fill| fill.city.clone());
    print_group("side", fills, |fill| fill.side.to_string());
    print_group("price", fills, |fill| fill.bucket.to_string());
}

fn print_group(label: &str, fills: &[Fill], key: impl Fn(&Fill) -> String) {
    let mut keys: Vec<String> = fills.iter().map(&key).collect();
    keys.sort();
    keys.dedup();
    println!("  by {label}");
    for name in keys {
        let mut n = 0u64;
        let mut pnl = Decimal::ZERO;
        let mut per = 0.0;
        for fill in fills {
            if key(fill) == name {
                n += 1;
                pnl += fill.pnl;
                per += fill.per_contract;
            }
        }
        println!(
            "    {name:<12} n={:<5} pnl=${:.2}  mean/contract=${:.4}",
            n,
            pnl,
            per / n as f64
        );
    }
}

#[derive(Default)]
struct Diag {
    n: u64,
    edge: f64,
    realized: f64,
}

fn print_diagnostic(rows: &[Row], platt: PlattMap, shrink: f64) {
    let fees = FeeModel::default();
    let mut by_hour: HashMap<i64, Diag> = HashMap::new();
    let mut by_city: HashMap<String, Diag> = HashMap::new();
    let mut by_side: HashMap<&'static str, Diag> = HashMap::new();
    let mut by_bucket: HashMap<&'static str, Diag> = HashMap::new();
    let mut positive_edge = 0u64;
    let mut positive_realized = 0u64;
    for row in rows {
        let Some(market) = row.market.as_ref() else {
            continue;
        };
        let Some(mid) = row.mid else {
            continue;
        };
        let (bid, ask) = match (market.yes_bid, market.yes_ask) {
            (Some(bid), Some(ask)) => (bid, ask),
            _ => continue,
        };
        let p = blend_toward_market(apply_platt(row.raw_p, platt), mid, shrink);
        let yes_fee = estimate_fee_per_contract(ask, &fees);
        let no_price = Decimal::ONE - bid;
        let no_fee = estimate_fee_per_contract(no_price, &fees);
        let yes_edge = p - ask.to_f64().unwrap_or(0.0) - yes_fee.to_f64().unwrap_or(0.0);
        let no_edge = (1.0 - p) - no_price.to_f64().unwrap_or(0.0) - no_fee.to_f64().unwrap_or(0.0);
        let (side, price, fee, edge) = if yes_edge >= no_edge {
            ("YES", ask, yes_fee, yes_edge)
        } else {
            ("NO", no_price, no_fee, no_edge)
        };
        if edge > 0.0 {
            positive_edge += 1;
        }
        let won = match side {
            "YES" => row.outcome > 0.5,
            _ => row.outcome < 0.5,
        };
        let realized = if won {
            Decimal::ONE - price - fee
        } else {
            -price - fee
        };
        let realized_f = realized.to_f64().unwrap_or(0.0);
        if realized_f > 0.0 {
            positive_realized += 1;
        }
        let bucket = price_bucket(price.to_f64().unwrap_or(0.0));
        add_diag(by_hour.entry(row.hour).or_default(), edge, realized_f);
        add_diag(
            by_city.entry(row.city.clone()).or_default(),
            edge,
            realized_f,
        );
        add_diag(by_side.entry(side).or_default(), edge, realized_f);
        add_diag(by_bucket.entry(bucket).or_default(), edge, realized_f);
    }
    println!("  quotes with a book, preferred side: see groups");
    println!("  quotes whose ex-ante fee-adjusted edge is positive: {positive_edge}");
    println!("  quotes whose realized per-contract pnl is positive: {positive_realized}");
    print_diag_map("hour LST", &by_hour, |hour| hour.to_string());
    print_diag_map("city", &by_city, |city| city.clone());
    print_diag_map("side", &by_side, |side| (*side).to_string());
    print_diag_map("price", &by_bucket, |bucket| (*bucket).to_string());
}

fn add_diag(diag: &mut Diag, edge: f64, realized: f64) {
    diag.n += 1;
    diag.edge += edge;
    diag.realized += realized;
}

fn print_diag_map<K: Ord + std::hash::Hash>(
    label: &str,
    map: &HashMap<K, Diag>,
    name: impl Fn(&K) -> String,
) {
    let mut keys: Vec<&K> = map.keys().collect();
    keys.sort();
    println!("  by {label}");
    for key in keys {
        let diag = &map[key];
        if diag.n == 0 {
            continue;
        }
        let n = diag.n as f64;
        println!(
            "    {:<12} n={:<6} mean ex-ante edge={:+.4}  mean realized/contract=${:+.4}",
            name(key),
            diag.n,
            diag.edge / n,
            diag.realized / n
        );
    }
}

fn price_bucket(price: f64) -> &'static str {
    if price < 0.20 {
        "<0.20"
    } else if price < 0.40 {
        "0.20-0.40"
    } else if price < 0.60 {
        "0.40-0.60"
    } else if price < 0.80 {
        "0.60-0.80"
    } else if price <= 0.92 {
        "0.80-0.92"
    } else {
        ">0.92"
    }
}

fn fit_biases(
    models: &HashMap<String, ModelSet>,
    cli: &HashMap<String, CliDays>,
    twc: &HashMap<NaiveDate, Vec<TwcObservation>>,
    start: NaiveDate,
    end: NaiveDate,
) -> HashMap<String, f64> {
    let mut errors: HashMap<String, Vec<f64>> = HashMap::new();
    for city in cities() {
        let Some(set) = models.get(city.kalshi_code) else {
            continue;
        };
        let mut day = start;
        while day <= end {
            for high in [true, false] {
                let stat = if high {
                    TempStat::DailyHigh
                } else {
                    TempStat::DailyLow
                };
                if !october_label_ok(twc, cli, city.icao, day, stat) {
                    continue;
                }
                let Some(realized) = cli_temp(cli, city.icao, day, stat) else {
                    continue;
                };
                for (i, forecast) in set.iter().enumerate() {
                    let Some(forecast) = forecast else {
                        continue;
                    };
                    let Some(raw) = model_extreme(forecast, city, day, high) else {
                        continue;
                    };
                    errors
                        .entry(bias_key(i, city.kalshi_code, high))
                        .or_default()
                        .push(realized as f64 - raw);
                }
            }
            day += Duration::days(1);
        }
    }
    let mut out = HashMap::new();
    for (key, samples) in errors {
        if let Some(bias) = mean_bias(&samples) {
            out.insert(key, bias);
        }
    }
    out
}

fn print_biases(biases: &HashMap<String, f64>) {
    println!();
    println!("October station bias, °F added to the model extreme (blank = fewer than 7 days)");
    println!("  city   gfs H   gfs L   ecmwf H  ecmwf L");
    for city in cities() {
        let cell = |model: usize, high: bool| -> String {
            match biases.get(&bias_key(model, city.kalshi_code, high)) {
                Some(bias) => format!("{bias:+6.2}"),
                None => "     .".to_string(),
            }
        };
        println!(
            "  {:<5} {}  {}  {}  {}",
            city.kalshi_code,
            cell(0, true),
            cell(0, false),
            cell(1, true),
            cell(1, false)
        );
    }
}

fn prior_for(
    models: &ModelSet,
    biases: &HashMap<String, f64>,
    city: &CitySpec,
    date: NaiveDate,
    high: bool,
) -> Option<(f64, f64)> {
    let mut values = Vec::new();
    for (i, forecast) in models.iter().enumerate() {
        let Some(forecast) = forecast else {
            continue;
        };
        let Some(raw) = model_extreme(forecast, city, date, high) else {
            continue;
        };
        let bias = biases
            .get(&bias_key(i, city.kalshi_code, high))
            .copied()
            .unwrap_or(0.0);
        values.push(raw + bias);
    }
    ensemble_prior(&values)
}

fn model_extreme(
    forecast: &HistoricalForecast,
    city: &CitySpec,
    date: NaiveDate,
    high: bool,
) -> Option<f64> {
    let (start, end) = if high {
        daily_high_window_utc(city, date)
    } else {
        daily_low_window_utc(city, date)
    };
    forecast.window_extreme_f(start, end, high)
}

fn bias_key(model: usize, city: &str, high: bool) -> String {
    format!("{model}:{city}:{}", if high { "H" } else { "L" })
}

fn slice_of(
    date: NaiveDate,
    fit_end: NaiveDate,
    val_end: NaiveDate,
    test_start: NaiveDate,
) -> Option<Slice> {
    if date <= fit_end {
        Some(Slice::Fit)
    } else if date <= val_end {
        Some(Slice::Val)
    } else if date >= test_start {
        Some(Slice::Test)
    } else {
        None
    }
}

fn october_label_ok(
    twc: &HashMap<NaiveDate, Vec<TwcObservation>>,
    cli: &HashMap<String, CliDays>,
    icao: &str,
    date: NaiveDate,
    stat: TempStat,
) -> bool {
    let Some(cli_value) = cli_temp(cli, icao, date, stat) else {
        return false;
    };
    match twc_temp(twc, icao, date, stat) {
        Some(twc_value) => twc_value == cli_value,
        None => true,
    }
}

fn november_label_ok(
    twc: &HashMap<NaiveDate, Vec<TwcObservation>>,
    cli: &HashMap<String, CliDays>,
    icao: &str,
    date: NaiveDate,
    stat: TempStat,
) -> bool {
    match (
        twc_temp(twc, icao, date, stat),
        cli_temp(cli, icao, date, stat),
    ) {
        (Some(twc_value), Some(cli_value)) => twc_value == cli_value,
        _ => false,
    }
}

fn cli_temp(
    cli: &HashMap<String, CliDays>,
    icao: &str,
    date: NaiveDate,
    stat: TempStat,
) -> Option<i32> {
    cli.get(icao)
        .and_then(|days| days.get(&date))
        .and_then(|(high, low)| match stat {
            TempStat::DailyHigh => *high,
            TempStat::DailyLow => *low,
        })
}

fn twc_temp(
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
                last_error = Some(e.to_string());
                tokio::time::sleep(std::time::Duration::from_secs(2 * (attempt + 1))).await;
            }
        }
    }
    Err(anyhow::Error::msg(
        last_error.unwrap_or_else(|| "1-minute fetch failed".to_string()),
    ))
}

async fn fetch_model_retry(
    client: &HistoricalForecastClient,
    lat: f64,
    lon: f64,
    start: NaiveDate,
    end: NaiveDate,
    model: &str,
) -> Result<HistoricalForecast> {
    let mut last_error = None;
    for attempt in 0..3 {
        match client.fetch_model(lat, lon, start, end, model).await {
            Ok(forecast) => return Ok(forecast),
            Err(e) => {
                last_error = Some(e.to_string());
                tokio::time::sleep(std::time::Duration::from_secs(2 * (attempt + 1))).await;
            }
        }
    }
    Err(anyhow::Error::msg(
        last_error.unwrap_or_else(|| "model fetch failed".to_string()),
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
    let mut out = Vec::new();
    for date in dates {
        let key = (date.year(), date.month());
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}
