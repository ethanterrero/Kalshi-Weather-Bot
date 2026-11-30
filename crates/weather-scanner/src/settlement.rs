//! What Kalshi says a market settles on.
//!
//! Daily temperature series now list The Weather Company
//! (`https://weather.com/kalshi`) in `settlement_sources`, and the market
//! `rules_primary` text says the extreme is "according to The Weather
//! Company" at a named CLI station (`CLINYC`, `CLIMDW`, ...). A few legacy
//! series still name the National Weather Service. Backtests that join NWS
//! CLI data are only as good as the agreement between those two numbers;
//! see `weather_backtest::backtest_trust`.

use serde::Deserialize;

/// Settlement authority named by a market's rules or a series'
/// `settlement_sources` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatedSettlementSource {
    /// `weather.com/kalshi` / "The Weather Company".
    WeatherCompany,
    /// NWS climatological report or "National Weather Service".
    NationalWeatherService,
    /// A named source we don't have a client for.
    Other(String),
    /// Rules text and series metadata were both empty.
    Unstated,
}

impl StatedSettlementSource {
    pub fn as_label(&self) -> &str {
        match self {
            Self::WeatherCompany => "The Weather Company",
            Self::NationalWeatherService => "National Weather Service",
            Self::Other(name) => name.as_str(),
            Self::Unstated => "unstated",
        }
    }

    pub fn is_weather_company(&self) -> bool {
        matches!(self, Self::WeatherCompany)
    }

    pub fn is_nws(&self) -> bool {
        matches!(self, Self::NationalWeatherService)
    }
}

impl std::fmt::Display for StatedSettlementSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_label())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SettlementSourceRef {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
}

/// Read the authority out of a market's `rules_primary` paragraph.
///
/// Weather Company is checked first: some rules mention both a station's
/// NWS-style CLI id (`CLINYC`) and "according to The Weather Company". The
/// phrase that names the publisher wins.
pub fn stated_settlement_source(rules_primary: &str) -> StatedSettlementSource {
    let lower = rules_primary.to_ascii_lowercase();
    if lower.contains("weather company") || lower.contains("weather.com/kalshi") {
        return StatedSettlementSource::WeatherCompany;
    }
    if lower.contains("national weather service")
        || lower.contains("climatological report")
        || lower.contains("nws")
    {
        return StatedSettlementSource::NationalWeatherService;
    }
    if let Some(name) = according_to(rules_primary) {
        return classify_name(&name);
    }
    if rules_primary.trim().is_empty() {
        StatedSettlementSource::Unstated
    } else {
        StatedSettlementSource::Other(rules_primary.trim().to_string())
    }
}

/// Collapse a series-level `settlement_sources` list to one authority.
/// Weather Company wins if it appears alongside anything else, matching
/// the rules-text priority above. An empty list is [`StatedSettlementSource::Unstated`].
pub fn stated_source_from_refs(sources: &[SettlementSourceRef]) -> StatedSettlementSource {
    if sources.is_empty() {
        return StatedSettlementSource::Unstated;
    }
    let classified: Vec<StatedSettlementSource> = sources
        .iter()
        .map(|s| classify_name_and_url(&s.name, &s.url))
        .collect();
    if classified
        .iter()
        .any(StatedSettlementSource::is_weather_company)
    {
        return StatedSettlementSource::WeatherCompany;
    }
    if classified.iter().any(StatedSettlementSource::is_nws) {
        return StatedSettlementSource::NationalWeatherService;
    }
    classified
        .into_iter()
        .next()
        .unwrap_or(StatedSettlementSource::Unstated)
}

/// `true` when the rules text and the series metadata name different
/// authorities. `Unstated` on either side is not a disagreement — the
/// market payload sometimes omits one of the two fields.
pub fn sources_disagree(rules: &StatedSettlementSource, series: &StatedSettlementSource) -> bool {
    !matches!(rules, StatedSettlementSource::Unstated)
        && !matches!(series, StatedSettlementSource::Unstated)
        && std::mem::discriminant(rules) != std::mem::discriminant(series)
}

/// Pull the parenthesised CLI product id out of rules text.
/// `"... at New York City (CLINYC) for ..."` → `"CLINYC"`.
pub fn cli_product_from_rules(rules_primary: &str) -> Option<String> {
    let bytes = rules_primary.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if bytes[i] == b'(' {
            if let Some(end) = rules_primary[i + 1..].find(')') {
                let inner = &rules_primary[i + 1..i + 1 + end];
                let token = inner.trim();
                if token.len() >= 5
                    && token.len() <= 8
                    && token.to_ascii_uppercase().starts_with("CLI")
                    && token.chars().all(|c| c.is_ascii_alphanumeric())
                {
                    return Some(token.to_ascii_uppercase());
                }
            }
        }
        i += 1;
    }
    None
}

fn according_to(rules: &str) -> Option<String> {
    let lower = rules.to_ascii_lowercase();
    let idx = lower.find("according to ")?;
    let rest = rules[idx + "according to ".len()..].trim();
    let end = rest.find([',', '.', ';']).unwrap_or(rest.len());
    let name = rest[..end].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn classify_name(name: &str) -> StatedSettlementSource {
    classify_name_and_url(name, "")
}

fn classify_name_and_url(name: &str, url: &str) -> StatedSettlementSource {
    let blob = format!("{} {}", name, url).to_ascii_lowercase();
    if blob.contains("weather company") || blob.contains("weather.com/kalshi") {
        StatedSettlementSource::WeatherCompany
    } else if blob.contains("national weather service")
        || blob.contains("weather.gov")
        || blob.contains("climatological")
        || blob.contains("nws")
    {
        StatedSettlementSource::NationalWeatherService
    } else if name.trim().is_empty() {
        StatedSettlementSource::Unstated
    } else {
        StatedSettlementSource::Other(name.trim().to_string())
    }
}

/// Daily city high/low temperature series. Excludes the national
/// `KXHIGHUS` contract and anything that is not `frequency = daily`
/// (hourly directionals, monthly rain, annual extremes).
pub fn is_city_daily_temperature_series(ticker: &str, frequency: &str) -> bool {
    if !frequency.eq_ignore_ascii_case("daily") {
        return false;
    }
    if ticker.eq_ignore_ascii_case("KXHIGHUS") {
        return false;
    }
    ticker.starts_with("KXHIGH") || ticker.starts_with("KXLOW")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWC_RULES: &str = "If the maximum temperature recorded at New York City (CLINYC) \
        for Dec 1, 2026, is greater than 51° fahrenheit according to The Weather Company, \
        then the market resolves to Yes.";

    const NWS_RULES: &str = "If the highest temperature recorded at Chicago Midway, IL \
        is greater than 80° according to the National Weather Service's Climatological \
        Report (Daily), then the market resolves to Yes.";

    #[test]
    fn rules_name_the_weather_company_and_the_cli_station() {
        assert_eq!(
            stated_settlement_source(TWC_RULES),
            StatedSettlementSource::WeatherCompany
        );
        assert_eq!(cli_product_from_rules(TWC_RULES).as_deref(), Some("CLINYC"));
    }

    #[test]
    fn rules_name_nws_when_that_is_the_publisher() {
        assert_eq!(
            stated_settlement_source(NWS_RULES),
            StatedSettlementSource::NationalWeatherService
        );
        // No parenthesised CLI id in this older phrasing.
        assert!(cli_product_from_rules(NWS_RULES).is_none());
    }

    #[test]
    fn empty_rules_are_unstated_not_a_guess() {
        assert_eq!(
            stated_settlement_source("  "),
            StatedSettlementSource::Unstated
        );
        assert!(cli_product_from_rules("").is_none());
    }

    #[test]
    fn weather_com_url_counts_even_without_the_company_name() {
        assert_eq!(
            stated_settlement_source("Settles per https://weather.com/kalshi for the day."),
            StatedSettlementSource::WeatherCompany
        );
    }

    #[test]
    fn series_metadata_prefers_weather_company_when_listed() {
        let refs = vec![
            SettlementSourceRef {
                name: "National Weather Service".into(),
                url: "https://www.weather.gov".into(),
            },
            SettlementSourceRef {
                name: "The Weather Company".into(),
                url: "https://weather.com/kalshi".into(),
            },
        ];
        assert_eq!(
            stated_source_from_refs(&refs),
            StatedSettlementSource::WeatherCompany
        );
        assert!(sources_disagree(
            &StatedSettlementSource::NationalWeatherService,
            &StatedSettlementSource::WeatherCompany
        ));
        assert!(!sources_disagree(
            &StatedSettlementSource::Unstated,
            &StatedSettlementSource::WeatherCompany
        ));
    }

    #[test]
    fn nws_only_series_metadata_stays_nws() {
        let refs = vec![SettlementSourceRef {
            name: "NWS Climatological Report Houston".into(),
            url: "https://forecast.weather.gov/product.php?site=HGX&product=CLI&issuedby=HOU"
                .into(),
        }];
        assert_eq!(
            stated_source_from_refs(&refs),
            StatedSettlementSource::NationalWeatherService
        );
    }

    #[test]
    fn daily_city_temperature_filter() {
        assert!(is_city_daily_temperature_series("KXHIGHNY", "daily"));
        assert!(is_city_daily_temperature_series("KXLOWTNYC", "daily"));
        assert!(is_city_daily_temperature_series("KXHIGHTDAL", "daily"));
        // National high is not a city station.
        assert!(!is_city_daily_temperature_series("KXHIGHUS", "daily"));
        // Hourly directional NYC is a different contract.
        assert!(!is_city_daily_temperature_series("KXHIGHNYD", "hourly"));
        assert!(!is_city_daily_temperature_series("KXRAINNYCM", "monthly"));
        assert!(!is_city_daily_temperature_series("KXBTC", "daily"));
    }

    #[test]
    fn cli_product_ignores_unrelated_parentheses() {
        let rules = "Recorded at Miami (CLIMIA) for the climate day (local standard time).";
        assert_eq!(cli_product_from_rules(rules).as_deref(), Some("CLIMIA"));
    }
}
