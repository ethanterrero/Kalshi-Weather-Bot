//! `twc-validate` — The Weather Company vs NWS/IEM CLI.
//!
//! Kalshi's live daily temperature markets settle on The Weather Company
//! (`https://weather.com/kalshi`), not on the NWS CLI report this repo's
//! backtests join. This binary fetches the climate JSON the Kalshi page
//! uses, compares each mapped station's max and min to the Iowa State
//! mirror of the NWS CLI, and prints where they disagree.
//!
//! There is no separate bulk TWC history product. The same endpoint serves
//! recent climate days (solid coverage from about October 2026; partial
//! around the August 2026 cutover; empty in early 2026). `--collect-dir`
//! writes one JSON file per day so a daily run accumulates an archive
//! even if the endpoint later drops old dates. Re-running a day overwrites
//! that file.
//!
//! A disagreement means a CLI-joined backtest for that station-day is
//! untrusted. Pass the collect directory to `replay --twc-dir` to drop
//! those rows from headline metrics.
//!
//! Example:
//!
//!   cargo run -p weather-backtest --bin twc-validate -- --lookback-days 14 --collect-dir logs/twc

use anyhow::{Context, Result};
use chrono::{Duration, NaiveDate, Utc};
use clap::Parser;
use std::collections::BTreeMap;
use std::path::PathBuf;

use weather_forecast::{
    compare_temps, save_climate_day, IemCliClient, TempAgreement, TwcClimateClient, TwcClimateDay,
};
use weather_types::{cities, TempStat};

#[derive(Debug, Parser)]
#[command(
    name = "twc-validate",
    about = "Compare Weather Company daily temps to NWS/IEM CLI and archive TWC snapshots"
)]
struct Args {
    /// How many climate days back from yesterday to compare.
    #[arg(long, default_value_t = 14)]
    lookback_days: i64,
    /// Write each fetched TWC day to `{dir}/YYYY-MM-DD.json`.
    #[arg(long)]
    collect_dir: Option<PathBuf>,
    /// Restrict to these ICAO ids. Default is every mapped city.
    #[arg(long, value_delimiter = ',')]
    stations: Vec<String>,
}

struct Cell {
    date: NaiveDate,
    icao: &'static str,
    stat: TempStat,
    cli_f: Option<i32>,
    twc_f: Option<i32>,
    agreement: TempAgreement,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let yesterday = Utc::now().date_naive() - Duration::days(1);
    let start = yesterday - Duration::days(args.lookback_days - 1);
    println!(
        "TWC vs NWS CLI  {start} .. {yesterday}  ({} days)",
        args.lookback_days
    );
    println!("Settlement source for live daily temperature markets is The Weather Company.");
    println!("NWS CLI is a cross-check. Disagreements make CLI backtests untrusted.");
    println!(
        "TWC history on weather.com/kalshi is not a full archive: early-2026 days come back no_report, and August 2026 is partial."
    );

    let wanted: Vec<_> = cities()
        .iter()
        .filter(|c| args.stations.is_empty() || args.stations.iter().any(|s| s == c.icao))
        .collect();
    if wanted.is_empty() {
        anyhow::bail!("no stations selected");
    }

    let twc = TwcClimateClient::weather_com_default();
    let mut days: Vec<TwcClimateDay> = Vec::new();
    let mut date = start;
    while date <= yesterday {
        match twc.fetch_date(date).await {
            Ok(day) => {
                let final_n = day.observations.iter().filter(|o| o.is_final()).count();
                println!(
                    "  TWC {date}: {} stations, {final_n} final",
                    day.observations.len()
                );
                if let Some(dir) = &args.collect_dir {
                    let path = save_climate_day(dir, &day)
                        .with_context(|| format!("writing TWC snapshot for {date}"))?;
                    println!("    collected {}", path.display());
                }
                days.push(day);
            }
            Err(e) => eprintln!("  TWC {date}: fetch failed: {e}"),
        }
        date += Duration::days(1);
    }

    let cli_client = IemCliClient::iem_default();
    let lookback = (args.lookback_days as u32).saturating_add(3);
    let mut cli_rows = Vec::new();
    for city in &wanted {
        match cli_client.fetch_recent(city.icao, lookback).await {
            Ok(chunk) => {
                println!("  CLI {}: {} days", city.icao, chunk.len());
                cli_rows.extend(chunk);
            }
            Err(e) => eprintln!("  CLI {}: fetch failed: {e}", city.icao),
        }
    }

    let mut cells = Vec::new();
    for city in &wanted {
        let mut date = start;
        while date <= yesterday {
            let cli = cli_rows
                .iter()
                .find(|r| r.station.eq_ignore_ascii_case(city.icao) && r.date == date);
            let twc_obs = days.iter().find(|d| d.date == date).and_then(|d| {
                d.observations
                    .iter()
                    .find(|o| o.icao.eq_ignore_ascii_case(city.icao))
            });
            for (stat, cli_f) in [
                (TempStat::DailyHigh, cli.and_then(|r| r.high_f)),
                (TempStat::DailyLow, cli.and_then(|r| r.low_f)),
            ] {
                let (twc_f, preliminary) = match twc_obs {
                    Some(o) if o.is_final() => {
                        (o.temp_f(matches!(stat, TempStat::DailyHigh)), false)
                    }
                    Some(o) => (o.temp_f(matches!(stat, TempStat::DailyHigh)), true),
                    None => (None, false),
                };
                cells.push(Cell {
                    date,
                    icao: city.icao,
                    stat,
                    cli_f,
                    twc_f,
                    agreement: compare_temps(cli_f, twc_f, preliminary),
                });
            }
            date += Duration::days(1);
        }
    }

    print_summary(&cells);
    print_disagreements(&cells);
    Ok(())
}

fn print_summary(cells: &[Cell]) {
    println!();
    println!(
        "{:6} {:>5} {:>6} {:>7} {:>8} {:>11} {:>8}",
        "station", "n", "match", "differ", "no_twc", "prelim", "no_cli"
    );
    let mut by: BTreeMap<&str, [usize; 5]> = BTreeMap::new();
    for c in cells {
        let slot = by.entry(c.icao).or_insert([0; 5]);
        slot[0] += 1;
        match c.agreement {
            TempAgreement::Match => slot[1] += 1,
            TempAgreement::Differ { .. } => slot[2] += 1,
            TempAgreement::MissingTwc => slot[3] += 1,
            TempAgreement::Preliminary => slot[4] += 1,
            TempAgreement::MissingCli => {}
        }
    }
    let mut totals = [0usize; 6];
    for (icao, slot) in &by {
        let missing_cli = cells
            .iter()
            .filter(|c| c.icao == *icao && matches!(c.agreement, TempAgreement::MissingCli))
            .count();
        println!(
            "{:6} {:>5} {:>6} {:>7} {:>8} {:>11} {:>8}",
            icao, slot[0], slot[1], slot[2], slot[3], slot[4], missing_cli
        );
        totals[0] += slot[0];
        totals[1] += slot[1];
        totals[2] += slot[2];
        totals[3] += slot[3];
        totals[4] += slot[4];
        totals[5] += missing_cli;
    }
    println!(
        "{:6} {:>5} {:>6} {:>7} {:>8} {:>11} {:>8}",
        "TOTAL", totals[0], totals[1], totals[2], totals[3], totals[4], totals[5]
    );
    if totals[2] > 0 {
        println!();
        println!(
            "{} station-days DISAGREE. CLI-joined backtests for those days are untrusted.",
            totals[2]
        );
    } else {
        println!();
        println!("No final TWC vs CLI disagreements in this window.");
    }
}

fn print_disagreements(cells: &[Cell]) {
    let diffs: Vec<&Cell> = cells
        .iter()
        .filter(|c| matches!(c.agreement, TempAgreement::Differ { .. }))
        .collect();
    if diffs.is_empty() {
        return;
    }
    println!();
    println!("=== Disagreements ===");
    for c in diffs {
        let stat = match c.stat {
            TempStat::DailyHigh => "high",
            TempStat::DailyLow => "low",
        };
        let delta = match c.agreement {
            TempAgreement::Differ { delta_f } => delta_f,
            _ => 0,
        };
        println!(
            "  {} {} {stat}: CLI {:?}°F  TWC {:?}°F  (TWC-CLI={delta:+})",
            c.date, c.icao, c.cli_f, c.twc_f
        );
    }
}
