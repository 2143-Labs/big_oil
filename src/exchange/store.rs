//! The exchange database: its own file, its own schema version, its own
//! connection. Nothing here is shared with the item store, so the two files can
//! be split apart later without touching either.

use crate::exchange::CHAOS;
use crate::exchange::page::Page;
use crate::exchange::price;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;

pub const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
-- One row per stored hour: this is the ledger, and its presence is the claim
-- "every market of this hour is in exchange_market".
CREATE TABLE IF NOT EXISTS exchange_hour (
    hour           INTEGER PRIMARY KEY,
    next_change_id INTEGER NOT NULL,
    fetched_at     INTEGER NOT NULL,
    bytes          INTEGER NOT NULL,
    sha256         TEXT NOT NULL,
    markets        INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS exchange_league (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS exchange_pair (
    id        INTEGER PRIMARY KEY,
    market_id TEXT NOT NULL UNIQUE,
    a         TEXT NOT NULL,
    b         TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS exchange_market (
    -- Deferred to COMMIT on purpose: record_hour writes the markets before the
    -- ledger row, so that a ledger row can never outlive its markets. An
    -- immediate constraint would forbid that order.
    hour       INTEGER NOT NULL REFERENCES exchange_hour(hour) DEFERRABLE INITIALLY DEFERRED,
    league_id  INTEGER NOT NULL REFERENCES exchange_league(id),
    pair_id    INTEGER NOT NULL REFERENCES exchange_pair(id),
    vol_a      INTEGER NOT NULL,
    vol_b      INTEGER NOT NULL,
    stock_lo_a INTEGER NOT NULL,
    stock_hi_a INTEGER NOT NULL,
    stock_lo_b INTEGER NOT NULL,
    stock_hi_b INTEGER NOT NULL,
    ratio_lo_a INTEGER NOT NULL,
    ratio_hi_a INTEGER NOT NULL,
    ratio_lo_b INTEGER NOT NULL,
    ratio_hi_b INTEGER NOT NULL,
    PRIMARY KEY (hour, league_id, pair_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS exchange_market_pair ON exchange_market(league_id, pair_id, hour);
"#;

/// One stored hour, as the ledger sees it.
#[derive(Debug, Clone)]
pub struct LedgerRow {
    pub hour: i64,
    pub next_change_id: i64,
    pub fetched_at: i64,
    pub bytes: i64,
    pub sha256: String,
    pub markets: i64,
}

/// A chaos price for one item in one league in one hour.
#[derive(Debug, Clone)]
pub struct PriceRow {
    pub league: String,
    pub item: String,
    pub chaos_mid: f64,
    pub volume: i64,
}

/// One stored market hour, sides in the stored (a < b) order.
#[derive(Debug, Clone)]
pub struct MarketHour {
    pub hour: i64,
    pub a: String,
    pub b: String,
    /// `[a, b]`
    pub vol: [i64; 2],
    pub stock_lo: [i64; 2],
    pub stock_hi: [i64; 2],
    pub ratio_lo: [i64; 2],
    pub ratio_hi: [i64; 2],
}

/// One (hour, item) point of a league's price series. The `chaos_*` prices
/// are in whatever currency the series was quoted in: chaos unless the
/// caller asked `prices_range` for another quote.
#[derive(Debug, Clone)]
pub struct SeriesRow {
    pub hour: i64,
    pub item: String,
    pub chaos_mid: f64,
    pub chaos_low: f64,
    pub chaos_high: f64,
    pub volume: i64,
    /// Quote units traded per item unit traded: the hour's volume-weighted
    /// rate. `None` when either side reports no volume.
    pub vwap: Option<f64>,
}

pub struct ExchangeStore {
    conn: Connection,
}

impl ExchangeStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating database directory {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        Self::from_conn(conn)
    }

    pub fn open_memory() -> Result<Self> {
        Self::from_conn(Connection::open_in_memory()?)
    }

    /// A connection that never writes, for the HTTP side. It runs no schema and
    /// no meta upsert, so it must be opened after [`ExchangeStore::open`] has
    /// created the file (and, in WAL mode, its `-wal`/`-shm` companions).
    pub fn open_readonly(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening database {} read-only", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        conn.pragma_update(None, "query_only", true)?;
        Ok(Self { conn })
    }

    fn from_conn(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        // WAL is unavailable on an in-memory database; the item store treats it
        // the same way.
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        let mut store = Self { conn };
        store.set_meta("schema_version", &SCHEMA_VERSION.to_string())?;
        Ok(store)
    }

    pub fn set_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn newest_hour(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT MAX(hour) FROM exchange_hour", [], |r| r.get(0))
            .optional()?
            .flatten())
    }

    pub fn has_hour(&self, hour: i64) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM exchange_hour WHERE hour = ?1",
                params![hour],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .is_some())
    }

    pub fn hour_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM exchange_hour", [], |r| r.get(0))?)
    }

    /// When the newest ledger row was written: the liveness signal that a
    /// backfill is still making progress.
    pub fn newest_fetch_at(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT MAX(fetched_at) FROM exchange_hour", [], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .optional()?
            .flatten())
    }

    pub fn count_for_hour(&self, hour: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM exchange_market WHERE hour = ?1",
            params![hour],
            |r| r.get(0),
        )?)
    }

    pub fn ledger(&self) -> Result<Vec<LedgerRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT hour, next_change_id, fetched_at, bytes, sha256, markets
             FROM exchange_hour ORDER BY hour",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(LedgerRow {
                hour: r.get(0)?,
                next_change_id: r.get(1)?,
                fetched_at: r.get(2)?,
                bytes: r.get(3)?,
                sha256: r.get(4)?,
                markets: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Markets in one hour with a direct chaos side, one row per item.
    pub fn markets_at(&self, hour: i64) -> Result<Vec<PriceRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT l.name, p.a, p.b, m.ratio_lo_a, m.ratio_hi_a, m.ratio_lo_b,
                    m.ratio_hi_b, m.vol_a, m.vol_b
             FROM exchange_market m
             JOIN exchange_league l ON l.id = m.league_id
             JOIN exchange_pair p ON p.id = m.pair_id
             WHERE m.hour = ?1 AND (p.a = ?2 OR p.b = ?2)
             ORDER BY l.name, p.a, p.b",
        )?;
        let mut rows = stmt.query(params![hour, CHAOS])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let league: String = r.get(0)?;
            let Some(MarketPrice {
                item, mid, volume, ..
            }) = band_row(
                CHAOS,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            )
            else {
                continue;
            };
            out.push(PriceRow {
                chaos_mid: mid,
                league,
                item,
                volume,
            });
        }
        Ok(out)
    }

    /// One league's items quoted in `quote` (normally chaos) across an
    /// inclusive hour range, newest hour first. `item` narrows it to that
    /// item's market against `quote`.
    ///
    /// The league and pair ids are resolved in subqueries on purpose: as a
    /// plain join, SQLite walks every market the league ever had through
    /// `exchange_market_pair` and filters the hours afterwards, so the cost grew
    /// with the stored history (15 s per request after a month of PoE1). With
    /// both ids fixed, each quoted pair is one seek on
    /// `(league_id, pair_id, hour)` bounded by the hour range.
    pub fn prices_range(
        &self,
        league: &str,
        from: i64,
        to: i64,
        item: Option<&str>,
        quote: &str,
    ) -> Result<Vec<SeriesRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.hour, p.a, p.b, m.ratio_lo_a, m.ratio_hi_a, m.ratio_lo_b,
                    m.ratio_hi_b, m.vol_a, m.vol_b
             FROM exchange_market m
             JOIN exchange_pair p ON p.id = m.pair_id
             WHERE m.league_id = (SELECT id FROM exchange_league WHERE name = ?4)
               AND m.pair_id IN (
                   SELECT id FROM exchange_pair
                   WHERE (a = ?3 AND (?5 IS NULL OR b = ?5))
                      OR (b = ?3 AND (?5 IS NULL OR a = ?5)))
               AND m.hour BETWEEN ?1 AND ?2
             ORDER BY m.hour DESC, p.a, p.b",
        )?;
        let mut rows = stmt.query(params![from, to, quote, league, item])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let hour: i64 = r.get(0)?;
            let Some(MarketPrice {
                item,
                low,
                mid,
                high,
                volume,
                vwap,
            }) = band_row(
                quote,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            )
            else {
                continue;
            };
            out.push(SeriesRow {
                hour,
                item,
                chaos_mid: mid,
                chaos_low: low,
                chaos_high: high,
                volume,
                vwap,
            });
        }
        Ok(out)
    }

    /// Every market of `league` in the inclusive hour range, newest hour
    /// first. Sides stay in the stored (a < b) order.
    ///
    /// The unary `+` on `m.league_id` is load-bearing: without it SQLite picks
    /// `exchange_market_pair (league_id=?)` and walks every market the league
    /// ever had for the hour filter; with it the hour range is a primary-key
    /// seek on `(hour, league_id, pair_id)` and only that range's rows are
    /// tested against the league.
    pub fn markets_between(&self, league: &str, from: i64, to: i64) -> Result<Vec<MarketHour>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.hour, p.a, p.b, m.vol_a, m.vol_b, m.stock_lo_a, m.stock_hi_a,
                    m.stock_lo_b, m.stock_hi_b, m.ratio_lo_a, m.ratio_hi_a,
                    m.ratio_lo_b, m.ratio_hi_b
             FROM exchange_market m
             JOIN exchange_pair p ON p.id = m.pair_id
             WHERE m.hour BETWEEN ?1 AND ?2 AND +m.league_id = (SELECT id FROM exchange_league WHERE name = ?3)
             ORDER BY m.hour DESC, p.a, p.b",
        )?;
        let rows = stmt.query_map(params![from, to, league], market_hour_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// One pair's hours in `league`, oldest first. League and pair ids are
    /// resolved in subqueries, as in `prices_range`.
    pub fn market_hours(
        &self,
        league: &str,
        market_id: &str,
        from: i64,
        to: i64,
    ) -> Result<Vec<MarketHour>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.hour, p.a, p.b, m.vol_a, m.vol_b, m.stock_lo_a, m.stock_hi_a,
                    m.stock_lo_b, m.stock_hi_b, m.ratio_lo_a, m.ratio_hi_a,
                    m.ratio_lo_b, m.ratio_hi_b
             FROM exchange_market m
             JOIN exchange_pair p ON p.id = m.pair_id
             WHERE m.league_id = (SELECT id FROM exchange_league WHERE name = ?3)
               AND m.pair_id = (SELECT id FROM exchange_pair WHERE market_id = ?4)
               AND m.hour BETWEEN ?1 AND ?2
             ORDER BY m.hour",
        )?;
        let rows = stmt.query_map(params![from, to, league, market_id], market_hour_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Whether `item` has a stored market in `league` at or after `since`.
    pub fn item_traded(&self, league: &str, item: &str, since: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM exchange_pair p
                 JOIN exchange_market m
                   ON m.pair_id = p.id
                  AND m.league_id = (SELECT id FROM exchange_league WHERE name = ?1)
                  AND m.hour >= ?2
                 WHERE p.a = ?3 OR p.b = ?3
             )",
            params![league, since, item],
            |r| r.get::<_, i64>(0),
        )? != 0)
    }

    pub fn leagues_at(&self, hour: i64) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT l.name, COUNT(*) FROM exchange_market m
             JOIN exchange_league l ON l.id = m.league_id
             WHERE m.hour = ?1 GROUP BY l.name ORDER BY 2 DESC, 1",
        )?;
        let rows = stmt.query_map(params![hour], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Replace every row of `hour` in one transaction and record the ledger
    /// entry **last**, so a crash can never leave a ledger row claiming hours of
    /// markets that are not there. Returns the number of market rows written —
    /// what the ledger records, so `verify` catches a market table that drifted
    /// away from it.
    pub fn record_hour(
        &mut self,
        hour: i64,
        page: &Page,
        bytes: i64,
        sha256: &str,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut leagues: HashMap<&str, i64> = HashMap::new();
        let mut pairs: HashMap<String, i64> = HashMap::new();
        let mut stored = 0usize;
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO exchange_market
                 (hour, league_id, pair_id, vol_a, vol_b, stock_lo_a, stock_hi_a,
                  stock_lo_b, stock_hi_b, ratio_lo_a, ratio_hi_a, ratio_lo_b, ratio_hi_b)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;
            for market in &page.markets {
                let Some(sides) = market.sides() else {
                    continue;
                };
                let league_id = match leagues.get(market.league.as_str()) {
                    Some(id) => *id,
                    None => {
                        tx.execute(
                            "INSERT INTO exchange_league (name) VALUES (?1)
                             ON CONFLICT(name) DO NOTHING",
                            params![market.league],
                        )?;
                        let id = tx.query_row(
                            "SELECT id FROM exchange_league WHERE name = ?1",
                            params![market.league],
                            |r| r.get(0),
                        )?;
                        leagues.insert(market.league.as_str(), id);
                        id
                    }
                };
                let key = sides.market_id();
                let pair_id = match pairs.get(&key) {
                    Some(id) => *id,
                    None => {
                        tx.execute(
                            "INSERT INTO exchange_pair (market_id, a, b) VALUES (?1, ?2, ?3)
                             ON CONFLICT(market_id) DO NOTHING",
                            params![key, sides.a, sides.b],
                        )?;
                        let id = tx.query_row(
                            "SELECT id FROM exchange_pair WHERE market_id = ?1",
                            params![key],
                            |r| r.get(0),
                        )?;
                        pairs.insert(key, id);
                        id
                    }
                };
                insert.execute(params![
                    hour,
                    league_id,
                    pair_id,
                    sides.vol_a,
                    sides.vol_b,
                    sides.stock_lo_a,
                    sides.stock_hi_a,
                    sides.stock_lo_b,
                    sides.stock_hi_b,
                    sides.ratio_lo_a,
                    sides.ratio_hi_a,
                    sides.ratio_lo_b,
                    sides.ratio_hi_b,
                ])?;
                stored += 1;
            }
        }
        tx.execute(
            "INSERT INTO exchange_hour
             (hour, next_change_id, fetched_at, bytes, sha256, markets)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(hour) DO UPDATE SET
                 next_change_id = excluded.next_change_id,
                 fetched_at     = excluded.fetched_at,
                 bytes          = excluded.bytes,
                 sha256         = excluded.sha256,
                 markets        = excluded.markets",
            params![
                hour,
                page.next_change_id,
                crate::store::unix_now(),
                bytes,
                sha256,
                stored as i64
            ],
        )?;
        tx.commit()?;
        Ok(stored)
    }
}

fn market_hour_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MarketHour> {
    Ok(MarketHour {
        hour: r.get(0)?,
        a: r.get(1)?,
        b: r.get(2)?,
        vol: [r.get(3)?, r.get(4)?],
        stock_lo: [r.get(5)?, r.get(7)?],
        stock_hi: [r.get(6)?, r.get(8)?],
        ratio_lo: [r.get(9)?, r.get(11)?],
        ratio_hi: [r.get(10)?, r.get(12)?],
    })
}

/// One market row read from the side of its non-quote item.
struct MarketPrice {
    item: String,
    low: f64,
    mid: f64,
    high: f64,
    volume: i64,
    vwap: Option<f64>,
}

/// The item, its `(low, mid, high)` price in `quote`, its volume and its
/// volume-weighted price for one market row, whichever side the quote is on.
/// `None` when either end has an unusable ratio.
///
/// The band comes from whole-number ratios, so for an item worth a few quote
/// units its ends sit a whole unit apart (an Exalted Orb's chaos band is 1:16
/// to 1:9, a midpoint 25% above what traded); the volume-weighted price has no
/// such step.
#[allow(clippy::too_many_arguments)]
fn band_row(
    quote: &str,
    a: String,
    b: String,
    lo_a: i64,
    hi_a: i64,
    lo_b: i64,
    hi_b: i64,
    vol_a: i64,
    vol_b: i64,
) -> Option<MarketPrice> {
    let (item, base_lo, base_hi, chaos_lo, chaos_hi, volume, quote_volume) = if a == quote {
        (b, lo_b, hi_b, lo_a, hi_a, vol_b, vol_a)
    } else {
        (a, lo_a, hi_a, lo_b, hi_b, vol_a, vol_b)
    };
    let p_lo = price(base_lo, chaos_lo)?;
    let p_hi = price(base_hi, chaos_hi)?;
    let (low, mid, high) = chaos_band(p_lo, p_hi);
    Some(MarketPrice {
        item,
        low,
        mid,
        high,
        volume,
        vwap: price(volume, quote_volume),
    })
}

/// A chaos price band `(low, mid, high)` from the two reported rates, without
/// trusting which end is which.
///
/// The API reports a `lowest` and a `highest` ratio per side, and which of the
/// two produces the higher chaos price depends on the server's pair order: in
/// 44% of the sampled markets the "lowest"-derived price is the higher one. So
/// they are ordered first, and the midpoint needs no direction at all.
///
/// When the two still disagree by more than 10x, one of them is a trade at
/// parity, which cannot be this item's market price: a Divine quoted at one
/// chaos (the observed low against a high of 158) or a Fusing whose best offer
/// is one chaos for one fusing while the other end says 1:40. Parity is the end
/// to drop, and the band collapses onto the other end. Rates that disagree
/// without parity keep the midpoint: there is no evidence which end is wrong.
///
/// Only the derived price is affected; the stored ratios keep both ends.
pub(super) fn chaos_band(p_lo: f64, p_hi: f64) -> (f64, f64, f64) {
    let (lo, hi) = if p_lo <= p_hi {
        (p_lo, p_hi)
    } else {
        (p_hi, p_lo)
    };
    if hi > lo * 10.0 {
        if (lo - 1.0).abs() < 1e-9 {
            return (hi, hi, hi);
        }
        if (hi - 1.0).abs() < 1e-9 {
            return (lo, lo, lo);
        }
    }
    (lo, (lo + hi) / 2.0, hi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CHAOS: &str = "Metadata/Items/Currency/CurrencyRerollRare";
    const DIVINE: &str = "Metadata/Items/Currency/CurrencyModValues";

    fn page_with(chaos_lo: i64, chaos_hi: i64) -> Page {
        serde_json::from_value(json!({
            "next_change_id": 1,
            "markets": [{
                "league": "Covens",
                "market_id": format!("{CHAOS}|{DIVINE}"),
                "market_pair": [CHAOS, DIVINE],
                "volume_traded": {CHAOS: 10, DIVINE: 1},
                "lowest_ratio": {CHAOS: chaos_lo, DIVINE: 1},
                "highest_ratio": {CHAOS: chaos_hi, DIVINE: 1},
            }]
        }))
        .unwrap()
    }

    #[test]
    fn a_normal_spread_uses_the_midpoint() {
        let mut store = ExchangeStore::open_memory().unwrap();
        store.record_hour(0, &page_with(130, 150), 1, "h").unwrap();
        let prices = store.markets_at(0).unwrap();
        assert_eq!(prices.len(), 1);
        assert!((prices[0].chaos_mid - 140.0).abs() < 1e-9);
    }

    #[test]
    fn a_stray_low_does_not_drag_the_price_down() {
        let mut store = ExchangeStore::open_memory().unwrap();
        store.record_hour(0, &page_with(1, 158), 1, "h").unwrap();
        let prices = store.markets_at(0).unwrap();
        assert!((prices[0].chaos_mid - 158.0).abs() < 1e-9);
    }

    #[test]
    fn refetching_an_hour_is_idempotent() {
        let mut store = ExchangeStore::open_memory().unwrap();
        store.record_hour(0, &page_with(130, 150), 1, "h1").unwrap();
        store.record_hour(0, &page_with(130, 150), 2, "h2").unwrap();
        assert_eq!(store.hour_count().unwrap(), 1);
        assert_eq!(store.count_for_hour(0).unwrap(), 1);
        assert_eq!(store.ledger().unwrap()[0].sha256, "h2");
    }

    #[test]
    fn the_midpoint_does_not_depend_on_which_end_is_reported_first() {
        assert!((chaos_band(130.0, 150.0).1 - 140.0).abs() < 1e-9);
        assert!((chaos_band(150.0, 130.0).1 - 140.0).abs() < 1e-9);
    }

    #[test]
    fn a_parity_offer_is_dropped_from_either_end() {
        // Divine: one chaos against a high of 158.
        assert_eq!(chaos_band(1.0, 158.0), (158.0, 158.0, 158.0));
        // Fusing: a one-for-one offer against 40 fusing per chaos.
        assert_eq!(chaos_band(0.025, 1.0), (0.025, 0.025, 0.025));
    }

    #[test]
    fn a_wide_spread_without_parity_keeps_the_midpoint() {
        assert_eq!(chaos_band(2.0, 40.0), (2.0, 21.0, 40.0));
    }

    #[test]
    fn markets_between_seeks_the_hour_primary_key() {
        let store = ExchangeStore::open_memory().unwrap();
        let mut stmt = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT m.hour, p.a, p.b, m.vol_a, m.vol_b
                 FROM exchange_market m
                 JOIN exchange_pair p ON p.id = m.pair_id
                 WHERE m.hour BETWEEN ?1 AND ?2 AND +m.league_id = (SELECT id FROM exchange_league WHERE name = ?3)
                 ORDER BY m.hour DESC, p.a, p.b",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params![0, 10, "Covens"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().any(|d| d.contains("USING PRIMARY KEY (hour>?")),
            "{plan:?}"
        );
    }

    #[test]
    fn market_queries_return_both_orders_and_item_traded() {
        use crate::exchange::HOUR;
        let mut store = ExchangeStore::open_memory().unwrap();
        store.record_hour(0, &page_with(130, 150), 1, "h").unwrap();
        store
            .record_hour(HOUR, &page_with(140, 160), 1, "h")
            .unwrap();
        let rows = store.markets_between("Covens", 0, HOUR).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].hour, HOUR);
        assert!(rows[0].a < rows[0].b);
        let pair = format!("{}|{}", rows[0].a, rows[0].b);
        let hours = store.market_hours("Covens", &pair, 0, HOUR).unwrap();
        assert_eq!(
            hours.iter().map(|r| r.hour).collect::<Vec<_>>(),
            vec![0, HOUR]
        );
        assert_eq!(hours[1].ratio_lo, [1, 140]);
        assert!(store.item_traded("Covens", CHAOS, 0).unwrap());
        assert!(store.item_traded("Covens", DIVINE, HOUR).unwrap());
        assert!(!store.item_traded("Covens", DIVINE, HOUR + 1).unwrap());
        assert!(
            !store
                .item_traded("Covens", "Metadata/Items/Nope", 0)
                .unwrap()
        );
        assert!(store.markets_between("Other", 0, HOUR).unwrap().is_empty());
    }

    #[test]
    fn a_cheap_item_is_not_priced_at_parity() {
        // The real fusing market of 2026-11-16 05:00 UTC in Standard: chaos
        // 1/1, fusing 40/1. The parity end is a stray one-for-one trade; the
        // other end is ~0.025 chaos per fusing.
        const FUSING: &str = "Metadata/Items/Currency/CurrencyRerollSocketLinks";
        let mut store = ExchangeStore::open_memory().unwrap();
        let page: Page = serde_json::from_value(json!({
            "next_change_id": 1,
            "markets": [{
                "league": "Standard",
                "market_id": format!("{CHAOS}|{FUSING}"),
                "market_pair": [CHAOS, FUSING],
                "volume_traded": {CHAOS: 22, FUSING: 500},
                "lowest_ratio": {CHAOS: 1, FUSING: 40},
                "highest_ratio": {CHAOS: 1, FUSING: 1},
            }]
        }))
        .unwrap();
        store.record_hour(0, &page, 1, "h").unwrap();
        let prices = store.markets_at(0).unwrap();
        assert_eq!(prices.len(), 1);
        assert!(
            (prices[0].chaos_mid - 0.025).abs() < 1e-9,
            "{:?}",
            prices[0]
        );
    }
}
