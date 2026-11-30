//! City-code → forecast-point + settlement-station mapping.
//!
//! Kalshi daily high/low temperature markets name a climate station in
//! `rules_primary` (for example `CLINYC`, `CLIMDW`) and, as of the Weather
//! Company partnership, settle on the value published at
//! `https://weather.com/kalshi` for that station. The same station still
//! issues an NWS Daily Climate Report, which this bot uses as a forecast
//! anchor and as a cross-check — not as an assumed settlement source.
//!
//! Each row carries:
//!   1. A `(lat, lon)` for the NWS gridded forecast (`/points/{lat},{lon}`).
//!      Coordinates are the NWS station geometry for the settlement site.
//!   2. The ICAO id used for METAR and for the Iowa State IEM CLI mirror.
//!   3. The CLI product id Kalshi prints in the contract rules.
//!   4. The standard-time UTC offset of the climate day. Kalshi's
//!      observation window is local **standard** time, not civil time.
//!   5. The series tickers that settle on this station, including legacy
//!      `KXLOW*` tickers that no longer have open markets. Live lows are
//!      `KXLOWT*`.
//!
//! Series discovery is not this table. The scanner asks Kalshi which daily
//! temperature series are listed and open, then resolves each one through
//! `lookup_series` / `lookup_cli_product`. A series Kalshi adds for a
//! station we have not mapped is logged and skipped.

use chrono::FixedOffset;

/// One supported city. `kalshi_code` is the stable code the rest of the bot
/// logs. Series suffixes that differ (`NYC` vs `NY`, `DAL` vs `DFW`) live
/// in `aliases` and still resolve through [`lookup_city`].
#[derive(Debug, Clone, Copy)]
pub struct CitySpec {
    pub kalshi_code: &'static str,
    /// Extra codes that appear as series suffixes (`"NYC"` for `KXLOWTNYC`).
    pub aliases: &'static [&'static str],
    /// Human-readable name for logs.
    pub name: &'static str,
    /// Forecast point — fed to NWS `/points/{lat},{lon}`.
    pub lat: f64,
    pub lon: f64,
    /// ICAO station id of the climate report (METAR + IEM CLI).
    pub icao: &'static str,
    /// NWS CLI product id as Kalshi writes it in `rules_primary`, e.g. `"CLINYC"`.
    pub cli_product: &'static str,
    /// IANA-style standard-time UTC offset. Used to compute the local-standard
    /// 1:00am→12:59am observation window that Kalshi uses for temperature
    /// settlement (the window is in **standard time**, not local clock time).
    pub standard_utc_offset_hours: i32,
    /// Daily-high series tickers that settle on this station.
    pub high_series: &'static [&'static str],
    /// Daily-low series tickers that settle on this station. Includes legacy
    /// `KXLOW*` tickers that currently have no open markets.
    pub low_series: &'static [&'static str],
}

impl CitySpec {
    /// Standard-time offset as a chrono `FixedOffset`.
    pub fn standard_offset(&self) -> FixedOffset {
        FixedOffset::east_opt(self.standard_utc_offset_hours * 3600)
            .expect("city standard offsets are within ±24h")
    }

    /// Every series ticker, high and low, mapped to this station.
    pub fn series_tickers(&self) -> impl Iterator<Item = &'static str> {
        self.high_series
            .iter()
            .chain(self.low_series.iter())
            .copied()
    }
}

/// Supported cities. The original five (NY, CHI, LAX, MIA, AUS) keep their
/// codes. Coordinates are NWS station geometries captured 2026-11-30.
const CITIES: &[CitySpec] = &[
    CitySpec {
        kalshi_code: "NY",
        aliases: &["NYC"],
        name: "New York (Central Park)",
        lat: 40.7833,
        lon: -73.9667,
        icao: "KNYC",
        cli_product: "CLINYC",
        standard_utc_offset_hours: -5, // EST
        high_series: &["KXHIGHNY"],
        low_series: &["KXLOWTNYC", "KXLOWNY", "KXLOWNYC"],
    },
    CitySpec {
        // KXHIGHCHI / KXLOWTCHI settle on Midway (CLIMDW / KMDW), not O'Hare.
        kalshi_code: "CHI",
        aliases: &[],
        name: "Chicago (Midway)",
        lat: 41.7842,
        lon: -87.7553,
        icao: "KMDW",
        cli_product: "CLIMDW",
        standard_utc_offset_hours: -6, // CST
        high_series: &["KXHIGHCHI"],
        low_series: &["KXLOWTCHI", "KXLOWCHI"],
    },
    CitySpec {
        kalshi_code: "LAX",
        aliases: &[],
        name: "Los Angeles (LAX)",
        lat: 33.9381,
        lon: -118.3889,
        icao: "KLAX",
        cli_product: "CLILAX",
        standard_utc_offset_hours: -8, // PST
        high_series: &["KXHIGHLAX"],
        low_series: &["KXLOWTLAX", "KXLOWLAX"],
    },
    CitySpec {
        kalshi_code: "MIA",
        aliases: &[],
        name: "Miami (MIA)",
        lat: 25.7906,
        lon: -80.3164,
        icao: "KMIA",
        cli_product: "CLIMIA",
        standard_utc_offset_hours: -5, // EST
        high_series: &["KXHIGHMIA"],
        low_series: &["KXLOWTMIA", "KXLOWMIA"],
    },
    CitySpec {
        kalshi_code: "AUS",
        aliases: &[],
        name: "Austin (Bergstrom)",
        lat: 30.1830,
        lon: -97.6799,
        icao: "KAUS",
        cli_product: "CLIAUS",
        standard_utc_offset_hours: -6, // CST
        high_series: &["KXHIGHAUS"],
        low_series: &["KXLOWTAUS", "KXLOWAUS"],
    },
    CitySpec {
        kalshi_code: "BOS",
        aliases: &[],
        name: "Boston (Logan)",
        lat: 42.3606,
        lon: -71.0106,
        icao: "KBOS",
        cli_product: "CLIBOS",
        standard_utc_offset_hours: -5,
        high_series: &["KXHIGHTBOS"],
        low_series: &["KXLOWTBOS"],
    },
    CitySpec {
        kalshi_code: "MSY",
        aliases: &["NOLA"],
        name: "New Orleans (MSY)",
        lat: 29.9928,
        lon: -90.2508,
        icao: "KMSY",
        cli_product: "CLIMSY",
        standard_utc_offset_hours: -6,
        high_series: &["KXHIGHTNOLA"],
        low_series: &["KXLOWTNOLA"],
    },
    CitySpec {
        // Louisville observes Eastern time (America/Kentucky/Louisville).
        kalshi_code: "SDF",
        aliases: &[],
        name: "Louisville (SDF)",
        lat: 38.1741,
        lon: -85.7365,
        icao: "KSDF",
        cli_product: "CLISDF",
        standard_utc_offset_hours: -5,
        high_series: &["KXHIGHTSDF"],
        low_series: &["KXLOWTSDF"],
    },
    CitySpec {
        kalshi_code: "DEN",
        aliases: &[],
        name: "Denver (DEN)",
        lat: 39.8466,
        lon: -104.6562,
        icao: "KDEN",
        cli_product: "CLIDEN",
        standard_utc_offset_hours: -7, // MST
        high_series: &["KXHIGHDEN"],
        low_series: &["KXLOWTDEN", "KXLOWDEN"],
    },
    CitySpec {
        kalshi_code: "SAN",
        aliases: &[],
        name: "San Diego (SAN)",
        lat: 32.7336,
        lon: -117.1831,
        icao: "KSAN",
        cli_product: "CLISAN",
        standard_utc_offset_hours: -8,
        high_series: &["KXHIGHTSAN"],
        low_series: &["KXLOWTSAN"],
    },
    CitySpec {
        // Arizona does not observe DST; standard time is local time all year.
        kalshi_code: "PHX",
        aliases: &[],
        name: "Phoenix (PHX)",
        lat: 33.4278,
        lon: -112.0035,
        icao: "KPHX",
        cli_product: "CLIPHX",
        standard_utc_offset_hours: -7,
        high_series: &["KXHIGHTPHX"],
        low_series: &["KXLOWTPHX"],
    },
    CitySpec {
        kalshi_code: "DCA",
        aliases: &["DC"],
        name: "Washington (Reagan)",
        lat: 38.8483,
        lon: -77.0342,
        icao: "KDCA",
        cli_product: "CLIDCA",
        standard_utc_offset_hours: -5,
        high_series: &["KXHIGHTDC"],
        low_series: &["KXLOWTDC"],
    },
    CitySpec {
        kalshi_code: "SAT",
        aliases: &["SATX"],
        name: "San Antonio (SAT)",
        lat: 29.5328,
        lon: -98.4636,
        icao: "KSAT",
        cli_product: "CLISAT",
        standard_utc_offset_hours: -6,
        high_series: &["KXHIGHTSATX"],
        low_series: &["KXLOWTSATX"],
    },
    CitySpec {
        // Hobby (KHOU / CLIHOU), not Intercontinental.
        kalshi_code: "HOU",
        aliases: &[],
        name: "Houston (Hobby)",
        lat: 29.6375,
        lon: -95.2825,
        icao: "KHOU",
        cli_product: "CLIHOU",
        standard_utc_offset_hours: -6,
        high_series: &["KXHIGHTHOU"],
        low_series: &["KXLOWTHOU"],
    },
    CitySpec {
        kalshi_code: "SEA",
        aliases: &[],
        name: "Seattle (SEA)",
        lat: 47.4447,
        lon: -122.3136,
        icao: "KSEA",
        cli_product: "CLISEA",
        standard_utc_offset_hours: -8,
        high_series: &["KXHIGHTSEA"],
        low_series: &["KXLOWTSEA"],
    },
    CitySpec {
        kalshi_code: "OKC",
        aliases: &[],
        name: "Oklahoma City (OKC)",
        lat: 35.3886,
        lon: -97.6003,
        icao: "KOKC",
        cli_product: "CLIOKC",
        standard_utc_offset_hours: -6,
        high_series: &["KXHIGHTOKC"],
        low_series: &["KXLOWTOKC"],
    },
    CitySpec {
        kalshi_code: "DFW",
        aliases: &["DAL"],
        name: "Dallas (DFW)",
        lat: 32.8974,
        lon: -97.0220,
        icao: "KDFW",
        cli_product: "CLIDFW",
        standard_utc_offset_hours: -6,
        high_series: &["KXHIGHTDAL"],
        low_series: &["KXLOWTDAL"],
    },
    CitySpec {
        kalshi_code: "SFO",
        aliases: &[],
        name: "San Francisco (SFO)",
        lat: 37.6196,
        lon: -122.3656,
        icao: "KSFO",
        cli_product: "CLISFO",
        standard_utc_offset_hours: -8,
        high_series: &["KXHIGHTSFO"],
        low_series: &["KXLOWTSFO"],
    },
    CitySpec {
        kalshi_code: "EWR",
        aliases: &[],
        name: "Newark (EWR)",
        lat: 40.6825,
        lon: -74.1694,
        icao: "KEWR",
        cli_product: "CLIEWR",
        standard_utc_offset_hours: -5,
        high_series: &["KXHIGHTEWR"],
        low_series: &["KXLOWTEWR"],
    },
    CitySpec {
        kalshi_code: "LAS",
        aliases: &["LV"],
        name: "Las Vegas (LAS)",
        lat: 36.0719,
        lon: -115.1634,
        icao: "KLAS",
        cli_product: "CLILAS",
        standard_utc_offset_hours: -8,
        high_series: &["KXHIGHTLV"],
        low_series: &["KXLOWTLV"],
    },
    CitySpec {
        kalshi_code: "ATL",
        aliases: &[],
        name: "Atlanta (ATL)",
        lat: 33.6403,
        lon: -84.4269,
        icao: "KATL",
        cli_product: "CLIATL",
        standard_utc_offset_hours: -5,
        high_series: &["KXHIGHTATL"],
        low_series: &["KXLOWTATL"],
    },
    CitySpec {
        kalshi_code: "TTN",
        aliases: &[],
        name: "Trenton (TTN)",
        lat: 40.2764,
        lon: -74.8164,
        icao: "KTTN",
        cli_product: "CLITTN",
        standard_utc_offset_hours: -5,
        high_series: &["KXHIGHTTTN"],
        low_series: &["KXLOWTTTN"],
    },
    CitySpec {
        kalshi_code: "PHL",
        aliases: &["PHIL"],
        name: "Philadelphia (PHL)",
        lat: 39.8733,
        lon: -75.2268,
        icao: "KPHL",
        cli_product: "CLIPHL",
        standard_utc_offset_hours: -5,
        high_series: &["KXHIGHPHIL"],
        low_series: &["KXLOWTPHIL", "KXLOWPHIL"],
    },
    CitySpec {
        kalshi_code: "MSP",
        aliases: &["MIN"],
        name: "Minneapolis (MSP)",
        lat: 44.8831,
        lon: -93.2289,
        icao: "KMSP",
        cli_product: "CLIMSP",
        standard_utc_offset_hours: -6,
        high_series: &["KXHIGHTMIN"],
        low_series: &["KXLOWTMIN"],
    },
];

/// Every mapped city, in table order.
pub fn cities() -> &'static [CitySpec] {
    CITIES
}

/// Look up a city by Kalshi code or alias (`"NY"` / `"NYC"`). Returns `None`
/// when we have no station — callers must refuse to trade unmapped cities.
pub fn lookup_city(kalshi_code: &str) -> Option<&'static CitySpec> {
    CITIES
        .iter()
        .find(|c| c.kalshi_code == kalshi_code || c.aliases.contains(&kalshi_code))
}

/// Look up the city whose CLI product id is `product` (`"CLINYC"` or `"NYC"`).
pub fn lookup_cli_product(product: &str) -> Option<&'static CitySpec> {
    let trimmed = product.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    CITIES.iter().find(|c| {
        c.cli_product.eq_ignore_ascii_case(&upper)
            || c.cli_product
                .strip_prefix("CLI")
                .is_some_and(|rest| rest.eq_ignore_ascii_case(trimmed))
            || upper.strip_prefix("CLI").is_some_and(|rest| {
                c.cli_product
                    .strip_prefix("CLI")
                    .is_some_and(|mine| mine.eq_ignore_ascii_case(rest))
            })
    })
}

/// Resolve a series ticker (`KXHIGHNY`, `KXLOWTCHI`, legacy `KXLOWNY`) to
/// the station it settles on and whether the contract is a daily high or low.
pub fn lookup_series(series_ticker: &str) -> Option<(&'static CitySpec, crate::TempStat)> {
    for city in CITIES {
        if city.high_series.contains(&series_ticker) {
            return Some((city, crate::TempStat::DailyHigh));
        }
        if city.low_series.contains(&series_ticker) {
            return Some((city, crate::TempStat::DailyLow));
        }
    }
    None
}

/// Every series ticker in the station table (live and legacy). Used as the
/// scanner fallback when Kalshi series discovery fails, and as the default
/// reconcile set.
pub fn all_mapped_series() -> Vec<&'static str> {
    let mut out = Vec::new();
    for city in CITIES {
        out.extend(city.series_tickers());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_cities_resolve() {
        assert_eq!(lookup_city("NY").unwrap().icao, "KNYC");
        assert_eq!(lookup_city("CHI").unwrap().icao, "KMDW");
        assert_eq!(lookup_city("LAX").unwrap().icao, "KLAX");
        assert_eq!(lookup_city("MIA").unwrap().icao, "KMIA");
        assert_eq!(lookup_city("AUS").unwrap().icao, "KAUS");
    }

    #[test]
    fn aliases_resolve_to_the_canonical_station() {
        assert_eq!(lookup_city("NYC").unwrap().kalshi_code, "NY");
        assert_eq!(lookup_city("NYC").unwrap().icao, "KNYC");
        assert_eq!(lookup_city("DAL").unwrap().icao, "KDFW");
        assert_eq!(lookup_city("NOLA").unwrap().icao, "KMSY");
        assert_eq!(lookup_city("DC").unwrap().icao, "KDCA");
        assert_eq!(lookup_city("PHIL").unwrap().icao, "KPHL");
        assert_eq!(lookup_city("MIN").unwrap().icao, "KMSP");
        assert_eq!(lookup_city("LV").unwrap().icao, "KLAS");
        assert_eq!(lookup_city("SATX").unwrap().icao, "KSAT");
    }

    #[test]
    fn unknown_city_returns_none() {
        assert!(lookup_city("ZZZ").is_none());
        assert!(lookup_city("").is_none());
    }

    #[test]
    fn live_low_series_map_onto_the_original_five() {
        // The old KXLOWNY-style series have no open markets. Live lows are
        // KXLOWT*, and NYC's suffix is NYC rather than NY.
        let (ny, stat) = lookup_series("KXLOWTNYC").unwrap();
        assert_eq!(ny.kalshi_code, "NY");
        assert_eq!(ny.icao, "KNYC");
        assert_eq!(ny.cli_product, "CLINYC");
        assert_eq!(stat, crate::TempStat::DailyLow);

        assert_eq!(lookup_series("KXLOWTCHI").unwrap().0.icao, "KMDW");
        assert_eq!(lookup_series("KXLOWTLAX").unwrap().0.icao, "KLAX");
        assert_eq!(lookup_series("KXLOWTMIA").unwrap().0.icao, "KMIA");
        assert_eq!(lookup_series("KXLOWTAUS").unwrap().0.icao, "KAUS");
        // Legacy tickers still resolve so historical reconcile keeps working.
        assert_eq!(lookup_series("KXLOWNY").unwrap().0.kalshi_code, "NY");
        assert_eq!(
            lookup_series("KXHIGHNY").unwrap().1,
            crate::TempStat::DailyHigh
        );
    }

    #[test]
    fn expanded_cities_carry_station_and_standard_offset() {
        let cases = [
            ("KXHIGHTBOS", "KBOS", "CLIBOS", -5),
            ("KXLOWTBOS", "KBOS", "CLIBOS", -5),
            ("KXHIGHTNOLA", "KMSY", "CLIMSY", -6),
            ("KXHIGHTSDF", "KSDF", "CLISDF", -5),
            ("KXHIGHDEN", "KDEN", "CLIDEN", -7),
            ("KXHIGHTPHX", "KPHX", "CLIPHX", -7),
            ("KXHIGHTHOU", "KHOU", "CLIHOU", -6),
            ("KXHIGHTDAL", "KDFW", "CLIDFW", -6),
            ("KXHIGHTLV", "KLAS", "CLILAS", -8),
            ("KXHIGHTDC", "KDCA", "CLIDCA", -5),
            ("KXHIGHPHIL", "KPHL", "CLIPHL", -5),
            ("KXHIGHTMIN", "KMSP", "CLIMSP", -6),
            ("KXHIGHTSFO", "KSFO", "CLISFO", -8),
            ("KXHIGHTEWR", "KEWR", "CLIEWR", -5),
            ("KXHIGHTATL", "KATL", "CLIATL", -5),
            ("KXHIGHTTTN", "KTTN", "CLITTN", -5),
            ("KXHIGHTSEA", "KSEA", "CLISEA", -8),
            ("KXHIGHTOKC", "KOKC", "CLIOKC", -6),
            ("KXHIGHTSATX", "KSAT", "CLISAT", -6),
            ("KXHIGHTSAN", "KSAN", "CLISAN", -8),
        ];
        for (series, icao, cli, offset) in cases {
            let (city, _) = lookup_series(series).unwrap_or_else(|| panic!("missing {series}"));
            assert_eq!(city.icao, icao, "{series}");
            assert_eq!(city.cli_product, cli, "{series}");
            assert_eq!(city.standard_utc_offset_hours, offset, "{series}");
            assert_eq!(lookup_cli_product(cli).unwrap().icao, icao);
        }
    }

    #[test]
    fn cli_product_accepts_bare_suffix() {
        assert_eq!(lookup_cli_product("NYC").unwrap().icao, "KNYC");
        assert_eq!(lookup_cli_product("clinyc").unwrap().icao, "KNYC");
        assert!(lookup_cli_product("").is_none());
        assert!(lookup_cli_product("NOPE").is_none());
    }

    #[test]
    fn standard_offsets_are_negative_for_us_cities() {
        for c in CITIES {
            assert!(c.standard_utc_offset_hours <= 0, "{} offset", c.name);
            assert!(c.standard_utc_offset_hours >= -8, "{} offset", c.name);
        }
    }

    #[test]
    fn every_city_has_a_high_and_a_low_series() {
        assert!(
            CITIES.len() >= 24,
            "expected the live US set, got {}",
            CITIES.len()
        );
        for c in CITIES {
            assert!(!c.high_series.is_empty(), "{}", c.name);
            assert!(!c.low_series.is_empty(), "{}", c.name);
            assert!(c.cli_product.starts_with("CLI"), "{}", c.cli_product);
            assert!(c.icao.starts_with('K'), "{}", c.icao);
        }
    }
}
