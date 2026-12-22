//! GGG's hourly Currency Exchange digests: fetch, store, verify, expose.
//!
//! The endpoint is documented (`#currencyexchange`) and unauthenticated: one
//! request per hour returns every market in every league for that hour. The
//! SQLite file is the record — the metric layer is derived and may be dropped
//! without losing data.

pub mod books;
pub mod client;
pub mod market;
pub mod metrics;
pub mod names;
pub mod page;
pub mod post;
pub mod report;
pub mod serve;
pub mod store;
pub mod walk;

/// Chaos Orb: the unit of account for every chaos-denominated price here.
pub const CHAOS: &str = "Metadata/Items/Currency/CurrencyRerollRare";

/// Divine Orb.
pub const DIVINE: &str = "Metadata/Items/Currency/CurrencyModValues";

/// Exalted Orb.
pub const EXALT: &str = "Metadata/Items/Currency/CurrencyAddModToRare";

pub const DEFAULT_BASE_URL: &str = "https://web.poecdn.com/api/currency-exchange";

/// The API's granularity. Hour ids are unix timestamps aligned to this.
pub const HOUR: i64 = 3600;

/// Which game's exchange a database records. Each realm gets its own database:
/// the schema has no realm column, and both games use league names such as
/// `Standard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Realm {
    #[value(name = "poe1")]
    Poe1,
    #[value(name = "poe2")]
    Poe2,
}

impl Realm {
    pub fn label(self) -> &'static str {
        match self {
            Realm::Poe1 => "poe1",
            Realm::Poe2 => "poe2",
        }
    }

    /// The league `/prices` answers for when the request names none.
    pub fn default_league(self) -> &'static str {
        match self {
            Realm::Poe1 => "Covens",
            Realm::Poe2 => "Conquerors of Wraeclast",
        }
    }

    /// Where a first run's `--since` should point.
    pub fn since_hint(self) -> &'static str {
        match self {
            Realm::Poe1 => "the Covens league started at 1794600000",
            Realm::Poe2 => "PoE2 history starts at 1733515200 (2024-12-06)",
        }
    }
}

/// The endpoint root for a realm; an explicit override is used verbatim
/// (trailing slash trimmed), so tests can point at a mock.
pub fn endpoint_base(realm: Realm, override_url: Option<&str>) -> String {
    match override_url {
        Some(base) => base.trim_end_matches('/').to_string(),
        None => match realm {
            Realm::Poe1 => DEFAULT_BASE_URL.to_string(),
            Realm::Poe2 => format!("{DEFAULT_BASE_URL}/poe2"),
        },
    }
}

/// Raw archive directory beside a database: `<db stem>-raw` in the db's
/// directory. `/data/exchange.db` -> `/data/exchange-raw` (unchanged for
/// PoE1); `/tmp/poe2.db` -> `/tmp/poe2-raw`. Never a configured path, so a
/// database copied to another machine takes its archive with it.
pub fn raw_dir(db: &std::path::Path) -> std::path::PathBuf {
    let stem = db
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("exchange");
    db.with_file_name(format!("{stem}-raw"))
}

/// Price of one `base` unit expressed in `quote` units, from a market's two
/// ratio counters.
///
/// Ratios are per-side quantities, so the price of X in Y is
/// `ratio(Y) / ratio(X)`: the chaos/divine market carries
/// `{chaos: 850, divine: 1}` and a Divine was worth 850 chaos.
pub fn price(base_ratio: i64, quote_ratio: i64) -> Option<f64> {
    if base_ratio <= 0 || quote_ratio <= 0 {
        return None;
    }
    let p = quote_ratio as f64 / base_ratio as f64;
    p.is_finite().then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_is_quote_over_base() {
        assert_eq!(price(850, 1), Some(1.0 / 850.0));
        assert_eq!(price(1, 850), Some(850.0));
    }

    #[test]
    fn poe2_appends_its_path_unless_overridden() {
        assert_eq!(endpoint_base(Realm::Poe1, None), DEFAULT_BASE_URL);
        assert_eq!(
            endpoint_base(Realm::Poe2, None),
            "https://web.poecdn.com/api/currency-exchange/poe2"
        );
        assert_eq!(
            endpoint_base(Realm::Poe2, Some("http://127.0.0.1:9/x/")),
            "http://127.0.0.1:9/x"
        );
    }

    #[test]
    fn raw_dir_follows_the_database_stem() {
        use std::path::Path;
        assert_eq!(
            raw_dir(Path::new("/data/exchange.db")),
            Path::new("/data/exchange-raw")
        );
        assert_eq!(
            raw_dir(Path::new("/tmp/poe2.db")),
            Path::new("/tmp/poe2-raw")
        );
    }

    #[test]
    fn price_rejects_unusable_ratios() {
        assert_eq!(price(0, 1), None);
        assert_eq!(price(1, 0), None);
        assert_eq!(price(-5, 1), None);
    }
}
