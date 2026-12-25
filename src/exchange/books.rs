//! Captured in-game order books. They live in their own SQLite file, so a book
//! write never touches the hourly collector's write lock.
//!
//! Every book is stored in one canonical orientation: `a < b`, price =
//! `ratio_b / ratio_a`. Asks are orders selling `a` (stock in `a`); bids are
//! orders buying `a` (stock in `b`). [`view`] flips that for display when the
//! caller's quote is `a`.

use crate::exchange::Realm;
use crate::exchange::names;
use crate::exchange::serve::{DAY, round_price};
use crate::exchange::store::ExchangeStore;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

pub const SCHEMA_VERSION: i64 = 1;

/// PoE2 history starts at 2024-12-06 00:00 UTC; nothing earlier is a real book.
const BOOK_EPOCH_MS: i64 = 1_733_515_200_000;

/// A captured clock may be a little ahead of the server's; more is bad time.
const FUTURE_SLACK_MS: i64 = 5 * 60 * 1000;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS book_league (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS book_pair (
    id        INTEGER PRIMARY KEY,
    market_id TEXT NOT NULL UNIQUE,
    a         TEXT NOT NULL,
    b         TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS book_snapshot (
    id              INTEGER PRIMARY KEY,
    league_id       INTEGER NOT NULL REFERENCES book_league(id),
    pair_id         INTEGER NOT NULL REFERENCES book_pair(id),
    client_id       TEXT NOT NULL UNIQUE,
    client_version  TEXT NOT NULL,
    captured_at_ms  INTEGER NOT NULL,
    received_at_ms  INTEGER NOT NULL,
    flipped         INTEGER NOT NULL CHECK (flipped IN (0, 1)),
    unparsed_rows   INTEGER NOT NULL,
    best_bid        REAL,
    best_ask        REAL,
    levels          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS book_snapshot_pair_time
    ON book_snapshot(league_id, pair_id, captured_at_ms);
"#;

// ---- raw little_oil line -------------------------------------------------

#[derive(serde::Deserialize)]
struct RawLine {
    id: String,
    version: String,
    ts_ms: i64,
    market: RawMarket,
    book: RawBook,
}

#[derive(serde::Deserialize)]
struct RawMarket {
    want: Option<String>,
    have: Option<String>,
}

#[derive(serde::Deserialize)]
struct RawBook {
    #[serde(default)]
    available: Vec<RawLevel>,
    #[serde(default)]
    competing: Vec<RawLevel>,
    unparsed_rows: i64,
    /// The game said there are no available trades; an empty list without this
    /// is a table that was not read.
    #[serde(default)]
    available_empty: bool,
    #[serde(default)]
    competing_empty: bool,
}

#[derive(serde::Deserialize)]
struct RawLevel {
    ratio: [f64; 2],
    stock: i64,
    row: Option<i64>,
    #[serde(default)]
    beyond: bool,
}

fn parse_line(line: &serde_json::Value) -> Result<RawLine, &'static str> {
    let raw: RawLine = serde_json::from_value(line.clone()).map_err(|_| "malformed")?;
    if raw.id.is_empty() || raw.id.len() > 64 {
        return Err("malformed");
    }
    Ok(raw)
}

/// The market names a raw line asks for, with `malformed` when the line does
/// not deserialise. A null name comes back as `None`, so [`canonical`] can
/// reject the line as `unreadable_market`.
pub fn market_names(
    line: &serde_json::Value,
) -> Result<(Option<String>, Option<String>), &'static str> {
    let raw = parse_line(line)?;
    Ok((raw.market.want, raw.market.have))
}

// ---- canonical snapshot --------------------------------------------------

#[derive(Debug, Clone)]
pub struct Level {
    /// Rounded to two decimals; the price is `ratio_b / ratio_a`.
    pub ratio_a: f64,
    pub ratio_b: f64,
    pub stock: i64,
    pub row: i64,
    pub beyond: bool,
}

impl Level {
    pub fn price(&self) -> f64 {
        round_price(self.ratio_b / self.ratio_a)
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    /// The client's book id; unique across uploads.
    pub id: String,
    pub version: String,
    pub captured_at_ms: i64,
    pub a: String,
    pub b: String,
    /// 0 when the captured market was `want = a`; 1 when `want = b` and the
    /// levels were swapped.
    pub flipped: bool,
    pub unparsed_rows: i64,
    pub best_bid: Option<f64>,
    pub best_ask: Option<f64>,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    /// The game said there are no such orders, as opposed to a side that was
    /// not read.
    pub bids_empty: bool,
    pub asks_empty: bool,
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn map_levels(raw: &[RawLevel], swap: bool) -> Result<Vec<Level>, &'static str> {
    if raw.len() > 6 {
        return Err("bad_levels");
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut prev_row: Option<i64> = None;
    for level in raw {
        let row = level.row.ok_or("bad_levels")?;
        if !(0..=5).contains(&row) {
            return Err("bad_levels");
        }
        if prev_row.is_some_and(|p| row <= p) {
            return Err("bad_levels");
        }
        prev_row = Some(row);
        if level.stock <= 0 {
            return Err("bad_levels");
        }
        if level.ratio.iter().any(|r| !r.is_finite() || *r < 0.01) {
            return Err("bad_levels");
        }
        let (l, r) = (round2(level.ratio[0]), round2(level.ratio[1]));
        let (ratio_a, ratio_b) = if swap { (r, l) } else { (l, r) };
        if ratio_a <= 0.0 || ratio_b <= 0.0 || !(ratio_b / ratio_a).is_finite() {
            return Err("bad_levels");
        }
        out.push(Level {
            ratio_a,
            ratio_b,
            stock: level.stock,
            row,
            beyond: level.beyond,
        });
    }
    Ok(out)
}

/// Prices in a side's row order: asks must not fall, bids must not rise.
fn ordered(levels: &[Level], asks: bool) -> bool {
    levels.windows(2).all(|w| {
        let (a, b) = (w[0].price(), w[1].price());
        if asks { b >= a } else { b <= a }
    })
}

/// Validate a raw line and store it in canonical orientation.
///
/// `want_id` and `have_id` are the item ids the line's market names resolved
/// to; `None` means the name was unknown (or the caller had no id for it).
pub fn canonical(
    line: &serde_json::Value,
    want_id: Option<&str>,
    have_id: Option<&str>,
) -> Result<Snapshot, &'static str> {
    let raw = parse_line(line)?;
    if raw.market.want.is_none() || raw.market.have.is_none() {
        return Err("unreadable_market");
    }
    let want_id = want_id.ok_or("unknown_item")?;
    let have_id = have_id.ok_or("unknown_item")?;
    if want_id == have_id {
        return Err("same_item");
    }
    let now_ms = crate::store::unix_now() * 1000;
    if raw.ts_ms < BOOK_EPOCH_MS || raw.ts_ms > now_ms + FUTURE_SLACK_MS {
        return Err("bad_time");
    }
    if raw.book.unparsed_rows < 0 {
        return Err("bad_levels");
    }
    let flipped = want_id > have_id;
    let (a, b) = if flipped {
        (have_id, want_id)
    } else {
        (want_id, have_id)
    };
    let (asks_raw, bids_raw) = if flipped {
        (&raw.book.competing, &raw.book.available)
    } else {
        (&raw.book.available, &raw.book.competing)
    };
    let (asks_empty, bids_empty) = if flipped {
        (raw.book.competing_empty, raw.book.available_empty)
    } else {
        (raw.book.available_empty, raw.book.competing_empty)
    };
    if (asks_empty && !asks_raw.is_empty()) || (bids_empty && !bids_raw.is_empty()) {
        return Err("bad_levels");
    }
    if asks_raw.is_empty() && bids_raw.is_empty() && !(asks_empty && bids_empty) {
        return Err("bad_levels");
    }
    let asks = map_levels(asks_raw, flipped)?;
    let bids = map_levels(bids_raw, flipped)?;
    if !ordered(&asks, true) || !ordered(&bids, false) {
        return Err("bad_levels");
    }
    let best_of = |levels: &[Level]| levels.iter().find(|l| l.row == 0).map(Level::price);
    let best_ask = best_of(&asks);
    let best_bid = best_of(&bids);
    if let (Some(bid), Some(ask)) = (best_bid, best_ask)
        && bid > ask * 1.10
    {
        return Err("crossed");
    }
    Ok(Snapshot {
        id: raw.id,
        version: raw.version,
        captured_at_ms: raw.ts_ms,
        a: a.to_string(),
        b: b.to_string(),
        flipped,
        unparsed_rows: raw.book.unparsed_rows,
        best_bid,
        best_ask,
        bids,
        asks,
        bids_empty,
        asks_empty,
    })
}

/// Resolve a market name to one item id in `league`. A name with one id wins
/// directly; with several (the Crisis Fragments), the one that traded in the
/// last 7 days wins. Inner rejections: `unknown_item`, `ambiguous_item`.
pub fn resolve_item(
    exchange: &ExchangeStore,
    realm: Realm,
    league: &str,
    name: &str,
    newest: i64,
) -> Result<Result<String, &'static str>> {
    let ids = names::ids_of(realm, name);
    if ids.is_empty() {
        return Ok(Err("unknown_item"));
    }
    if ids.len() == 1 {
        return Ok(Ok(ids[0].clone()));
    }
    let mut traded = Vec::new();
    for id in ids {
        if exchange.item_traded(league, id, newest - 7 * DAY)? {
            traded.push(id);
        }
    }
    Ok(match traded.as_slice() {
        [one] => Ok((*one).clone()),
        _ => Err("ambiguous_item"),
    })
}

// ---- storage -------------------------------------------------------------

#[derive(Debug)]
pub struct BookStore {
    conn: Connection,
}

/// The three fields a stored top needs, in canonical orientation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BookTop {
    pub captured_at_ms: i64,
    pub best_bid: Option<f64>,
    pub best_ask: Option<f64>,
}

impl BookStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating database directory {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening books database {}", path.display()))?;
        Self::from_conn(conn, &path.display().to_string())
    }

    pub fn open_memory() -> Result<Self> {
        Self::from_conn(Connection::open_in_memory()?, ":memory:")
    }

    fn from_conn(conn: Connection, label: &str) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        let found: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match found {
            None => {
                conn.execute(
                    "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
                    params![SCHEMA_VERSION.to_string()],
                )?;
            }
            Some(v) if v.trim().parse::<i64>().ok() != Some(SCHEMA_VERSION) => {
                bail!("books database {label} has schema {v}, this build expects {SCHEMA_VERSION}");
            }
            Some(_) => {}
        }
        Ok(Self { conn })
    }

    /// Insert one canonical snapshot; `false` when a snapshot with the same
    /// client id already exists (nothing is written).
    pub fn insert(
        &mut self,
        league: &str,
        snapshot: &Snapshot,
        received_at_ms: i64,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO book_league (name) VALUES (?1) ON CONFLICT(name) DO NOTHING",
            params![league],
        )?;
        let league_id: i64 = tx.query_row(
            "SELECT id FROM book_league WHERE name = ?1",
            params![league],
            |r| r.get(0),
        )?;
        let market_id = format!("{}|{}", snapshot.a, snapshot.b);
        tx.execute(
            "INSERT INTO book_pair (market_id, a, b) VALUES (?1, ?2, ?3)
             ON CONFLICT(market_id) DO NOTHING",
            params![market_id, snapshot.a, snapshot.b],
        )?;
        let pair_id: i64 = tx.query_row(
            "SELECT id FROM book_pair WHERE market_id = ?1",
            params![market_id],
            |r| r.get(0),
        )?;
        let array = |l: &Level| {
            [
                l.ratio_a,
                l.ratio_b,
                l.stock as f64,
                l.row as f64,
                if l.beyond { 1.0 } else { 0.0 },
            ]
        };
        let levels = serde_json::to_string(&serde_json::json!({
            "bids": snapshot.bids.iter().map(array).collect::<Vec<_>>(),
            "asks": snapshot.asks.iter().map(array).collect::<Vec<_>>(),
            "bids_empty": snapshot.bids_empty,
            "asks_empty": snapshot.asks_empty,
        }))?;
        let inserted = tx.execute(
            "INSERT INTO book_snapshot
             (league_id, pair_id, client_id, client_version, captured_at_ms,
              received_at_ms, flipped, unparsed_rows, best_bid, best_ask, levels)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(client_id) DO NOTHING",
            params![
                league_id,
                pair_id,
                snapshot.id,
                snapshot.version,
                snapshot.captured_at_ms,
                received_at_ms,
                i64::from(snapshot.flipped),
                snapshot.unparsed_rows,
                snapshot.best_bid,
                snapshot.best_ask,
                levels,
            ],
        )?;
        tx.commit()?;
        Ok(inserted == 1)
    }

    /// The newest snapshot of one pair no later than `cutoff_ms`, in canonical
    /// orientation.
    pub fn latest(
        &self,
        league: &str,
        market_id: &str,
        cutoff_ms: i64,
    ) -> Result<Option<Snapshot>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT s.client_id, s.client_version, s.captured_at_ms, s.flipped,
                    s.unparsed_rows, s.best_bid, s.best_ask, s.levels, p.a, p.b
             FROM book_snapshot s
             JOIN book_pair p ON p.id = s.pair_id
             WHERE s.league_id = (SELECT id FROM book_league WHERE name = ?1)
               AND s.pair_id = (SELECT id FROM book_pair WHERE market_id = ?2)
               AND s.captured_at_ms <= ?3
             ORDER BY s.captured_at_ms DESC
             LIMIT 1",
        )?;
        let row = stmt
            .query_row(params![league, market_id, cutoff_ms], raw_snapshot)
            .optional()?;
        row.map(SnapshotRow::into_snapshot).transpose()
    }

    /// The newest snapshot for each pair of a league no later than `cutoff_ms`,
    /// keyed by canonical `market_id`. One index seek per pair.
    pub fn latest_all(&self, league: &str, cutoff_ms: i64) -> Result<HashMap<String, BookTop>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.market_id, s.captured_at_ms, s.best_bid, s.best_ask
             FROM book_pair p
             JOIN book_snapshot s ON s.id = (
                 SELECT id FROM book_snapshot
                 WHERE league_id = (SELECT id FROM book_league WHERE name = ?1)
                   AND pair_id = p.id
                   AND captured_at_ms <= ?2
                 ORDER BY captured_at_ms DESC
                 LIMIT 1
             )",
        )?;
        let rows = stmt.query_map(params![league, cutoff_ms], |r| {
            Ok((
                r.get::<_, String>(0)?,
                BookTop {
                    captured_at_ms: r.get(1)?,
                    best_bid: r.get(2)?,
                    best_ask: r.get(3)?,
                },
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (market_id, top) = row?;
            out.insert(market_id, top);
        }
        Ok(out)
    }

    /// Every pair's top between `from_ms` and `cutoff_ms`, oldest first,
    /// capped at 5000 points.
    pub fn tops(
        &self,
        league: &str,
        market_id: &str,
        from_ms: i64,
        cutoff_ms: i64,
    ) -> Result<Vec<BookTop>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT s.captured_at_ms, s.best_bid, s.best_ask
             FROM book_snapshot s
             WHERE s.league_id = (SELECT id FROM book_league WHERE name = ?1)
               AND s.pair_id = (SELECT id FROM book_pair WHERE market_id = ?2)
               AND s.captured_at_ms BETWEEN ?3 AND ?4
             ORDER BY s.captured_at_ms ASC
             LIMIT 5000",
        )?;
        let rows = stmt.query_map(params![league, market_id, from_ms, cutoff_ms], |r| {
            Ok(BookTop {
                captured_at_ms: r.get(0)?,
                best_bid: r.get(1)?,
                best_ask: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// `(max snapshot id, max captured_at_ms)`; zeros when empty.
    pub fn newest(&self) -> Result<(i64, i64)> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(id), 0), COALESCE(MAX(captured_at_ms), 0) FROM book_snapshot",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }
}

/// Raw columns of a snapshot row, converted outside rusqlite's error type.
struct SnapshotRow {
    id: String,
    version: String,
    captured_at_ms: i64,
    flipped: bool,
    unparsed_rows: i64,
    best_bid: Option<f64>,
    best_ask: Option<f64>,
    levels: String,
    a: String,
    b: String,
}

fn raw_snapshot(r: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRow> {
    Ok(SnapshotRow {
        id: r.get(0)?,
        version: r.get(1)?,
        captured_at_ms: r.get(2)?,
        flipped: r.get::<_, i64>(3)? != 0,
        unparsed_rows: r.get(4)?,
        best_bid: r.get(5)?,
        best_ask: r.get(6)?,
        levels: r.get(7)?,
        a: r.get(8)?,
        b: r.get(9)?,
    })
}

#[derive(serde::Deserialize)]
struct StoredLevels {
    bids: Vec<(f64, f64, f64, f64, f64)>,
    asks: Vec<(f64, f64, f64, f64, f64)>,
    #[serde(default)]
    bids_empty: bool,
    #[serde(default)]
    asks_empty: bool,
}

fn decode_levels(v: &[(f64, f64, f64, f64, f64)]) -> Vec<Level> {
    v.iter()
        .map(|&(ratio_a, ratio_b, stock, row, beyond)| Level {
            ratio_a,
            ratio_b,
            stock: stock as i64,
            row: row as i64,
            beyond: beyond != 0.0,
        })
        .collect()
}

impl SnapshotRow {
    fn into_snapshot(self) -> Result<Snapshot> {
        let parsed: StoredLevels = serde_json::from_str(&self.levels)
            .with_context(|| format!("decoding levels of book {}", self.id))?;
        Ok(Snapshot {
            id: self.id,
            version: self.version,
            captured_at_ms: self.captured_at_ms,
            a: self.a,
            b: self.b,
            flipped: self.flipped,
            unparsed_rows: self.unparsed_rows,
            best_bid: self.best_bid,
            best_ask: self.best_ask,
            bids: decode_levels(&parsed.bids),
            asks: decode_levels(&parsed.asks),
            bids_empty: parsed.bids_empty,
            asks_empty: parsed.asks_empty,
        })
    }
}

// ---- display -------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
pub struct LevelView {
    pub price: f64,
    /// `[base, quote]`
    pub ratio: [f64; 2],
    pub stock: i64,
    pub row: i64,
    pub beyond: bool,
}

/// A snapshot as one pair page displays it: prices in quote per base, asks'
/// stock always in the base and bids' stock always in the quote.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BookView {
    pub captured_at_ms: i64,
    pub unparsed_rows: i64,
    pub best_bid: Option<f64>,
    pub best_ask: Option<f64>,
    pub bids_complete: bool,
    pub asks_complete: bool,
    /// The game said this side has no orders.
    pub bids_empty: bool,
    pub asks_empty: bool,
    pub bids: Vec<LevelView>,
    pub asks: Vec<LevelView>,
}

fn complete(levels: &[LevelView], unparsed_rows: i64) -> bool {
    unparsed_rows == 0
        && !levels.is_empty()
        && levels.iter().enumerate().all(|(i, l)| l.row == i as i64)
}

/// View a canonical snapshot with `quote` as the quote currency. When `quote`
/// is `a`, bids and asks swap, prices invert and the ratio pair swaps; row
/// order stays best-first.
pub fn view(snapshot: &Snapshot, quote: &str) -> BookView {
    let flip = snapshot.a == quote;
    let (asks_src, bids_src) = if flip {
        (&snapshot.bids, &snapshot.asks)
    } else {
        (&snapshot.asks, &snapshot.bids)
    };
    let (asks_empty, bids_empty) = if flip {
        (snapshot.bids_empty, snapshot.asks_empty)
    } else {
        (snapshot.asks_empty, snapshot.bids_empty)
    };
    let convert = |levels: &[Level]| -> Vec<LevelView> {
        levels
            .iter()
            .map(|l| {
                let (price, ratio) = if flip {
                    (round_price(l.ratio_a / l.ratio_b), [l.ratio_b, l.ratio_a])
                } else {
                    (round_price(l.ratio_b / l.ratio_a), [l.ratio_a, l.ratio_b])
                };
                LevelView {
                    price,
                    ratio,
                    stock: l.stock,
                    row: l.row,
                    beyond: l.beyond,
                }
            })
            .collect()
    };
    let asks = convert(asks_src);
    let bids = convert(bids_src);
    let best_of = |levels: &[LevelView]| levels.iter().find(|l| l.row == 0).map(|l| l.price);
    let best_ask = best_of(&asks);
    let best_bid = best_of(&bids);
    BookView {
        captured_at_ms: snapshot.captured_at_ms,
        unparsed_rows: snapshot.unparsed_rows,
        best_bid,
        best_ask,
        bids_complete: complete(&bids, snapshot.unparsed_rows),
        asks_complete: complete(&asks, snapshot.unparsed_rows),
        bids_empty,
        asks_empty,
        bids,
        asks,
    }
}

/// The stored top read with `quote` as the quote currency.
pub fn top(snapshot: &Snapshot, quote: &str) -> BookTop {
    flip_top_if(
        BookTop {
            captured_at_ms: snapshot.captured_at_ms,
            best_bid: snapshot.best_bid,
            best_ask: snapshot.best_ask,
        },
        snapshot.a == quote,
    )
}

/// Flip a canonical top read to the opposite quote: bid and ask swap and
/// invert.
pub fn flip_top_if(top: BookTop, flip: bool) -> BookTop {
    if !flip {
        return top;
    }
    let invert =
        |p: Option<f64>| -> Option<f64> { p.filter(|x| *x > 0.0).map(|x| round_price(1.0 / x)) };
    BookTop {
        captured_at_ms: top.captured_at_ms,
        best_bid: invert(top.best_ask),
        best_ask: invert(top.best_bid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DIVINE: &str = crate::exchange::DIVINE;
    const CHAOS: &str = crate::exchange::CHAOS;

    fn level(ratio: [f64; 2], stock: i64, row: i64, beyond: bool) -> serde_json::Value {
        json!({"ratio": ratio, "stock": stock, "row": row, "beyond": beyond})
    }

    /// Book D of the verification notes: want Divine, have Chaos; best ask
    /// 27.40 with 50 Divines, best bid 27.38 with 1,533 chaos.
    fn book_d() -> serde_json::Value {
        let ts = crate::store::unix_now() * 1000 - 60_000;
        json!({
            "id": "book-d",
            "version": "0.1.0",
            "ts_ms": ts,
            "market": {"want": "Divine Orb", "have": "Chaos Orb"},
            "book": {
                "market_ratio": null,
                "unparsed_rows": 0,
                "available": [level([1.0, 27.40], 50, 0, false)],
                "competing": [level([1.0, 27.38], 1533, 0, false)],
            },
            "reads": 1,
            "frame": null,
        })
    }

    fn book_d_mirror() -> serde_json::Value {
        let ts = crate::store::unix_now() * 1000 - 60_000;
        json!({
            "id": "book-d-mirror",
            "version": "0.1.0",
            "ts_ms": ts,
            "market": {"want": "Chaos Orb", "have": "Divine Orb"},
            "book": {
                "unparsed_rows": 0,
                "available": [level([27.38, 1.0], 1533, 0, false)],
                "competing": [level([27.40, 1.0], 50, 0, false)],
            },
        })
    }

    fn line_with(
        available: Vec<serde_json::Value>,
        competing: Vec<serde_json::Value>,
    ) -> serde_json::Value {
        let ts = crate::store::unix_now() * 1000 - 60_000;
        json!({
            "id": "x",
            "version": "0.1.0",
            "ts_ms": ts,
            "market": {"want": "Divine Orb", "have": "Chaos Orb"},
            "book": {"unparsed_rows": 0, "available": available, "competing": competing},
        })
    }

    // a = Divine, b = Chaos here (Divine < Chaos by id).
    #[test]
    fn book_d_canonicalises_to_asks_and_bids_in_chaos_per_divine() {
        let s = canonical(&book_d(), Some(DIVINE), Some(CHAOS)).unwrap();
        assert!(!s.flipped);
        assert_eq!(s.a, DIVINE);
        assert_eq!(s.b, CHAOS);
        assert_eq!(s.best_ask, Some(27.4));
        assert_eq!(s.best_bid, Some(27.38));
        assert_eq!(s.asks[0].stock, 50);
        assert!(s.asks[0].ratio_a == 1.0 && s.asks[0].ratio_b == 27.4);
        assert_eq!(s.bids[0].stock, 1533);

        let v = view(&s, CHAOS);
        assert_eq!(v.best_ask, Some(27.4));
        assert_eq!(v.best_bid, Some(27.38));
        assert_eq!(v.asks[0].ratio, [1.0, 27.4]);
        assert_eq!(v.asks[0].stock, 50);
        assert_eq!(v.bids[0].stock, 1533);

        // Viewed in divines (quote = a), the bids and asks swap and invert.
        let v = view(&s, DIVINE);
        assert_eq!(v.best_bid, Some(round_price(1.0 / 27.4)));
        assert_eq!(v.best_ask, Some(round_price(1.0 / 27.38)));
        assert_eq!(v.asks[0].stock, 1533);
        assert_eq!(v.bids[0].stock, 50);
        assert_eq!(v.asks[0].ratio, [27.38, 1.0]);
    }

    #[test]
    fn the_mirror_capture_gives_the_same_book() {
        let a = canonical(&book_d(), Some(DIVINE), Some(CHAOS)).unwrap();
        // Mirror: the capture wants Chaos and has Divine.
        let b = canonical(&book_d_mirror(), Some(CHAOS), Some(DIVINE)).unwrap();
        assert!(b.flipped);
        assert_eq!(a.best_bid, b.best_bid);
        assert_eq!(a.best_ask, b.best_ask);
        assert_eq!(a.asks[0].ratio_b, b.asks[0].ratio_b);
        assert_eq!(a.asks[0].stock, b.asks[0].stock);
        assert_eq!(a.bids[0].stock, b.bids[0].stock);
        let va = view(&a, CHAOS);
        let vb = view(&b, CHAOS);
        assert_eq!(va.best_bid, vb.best_bid);
        assert_eq!(va.best_ask, vb.best_ask);
    }

    #[test]
    fn a_missing_row_zero_has_a_null_best_price_even_when_row_one_exists() {
        let line = line_with(vec![level([1.0, 28.0], 5, 1, false)], vec![]);
        let s = canonical(&line, Some(DIVINE), Some(CHAOS)).unwrap();
        assert_eq!(s.best_ask, None);
        assert_eq!(s.best_bid, None);
        let v = view(&s, CHAOS);
        assert_eq!(v.best_ask, None);
        assert!(!v.asks_complete);
        assert!(!v.bids_complete);
    }

    #[test]
    fn an_empty_side_is_stored_but_incomplete() {
        let line = line_with(vec![level([1.0, 28.0], 5, 0, false)], vec![]);
        let s = canonical(&line, Some(DIVINE), Some(CHAOS)).unwrap();
        assert_eq!(s.best_bid, None);
        let v = view(&s, CHAOS);
        assert!(v.asks_complete);
        assert!(!v.bids_complete);
        assert!(v.bids.is_empty());
    }

    /// `line` with its empty-side flags set.
    fn flagged(mut line: serde_json::Value, available: bool, competing: bool) -> serde_json::Value {
        line["book"]["available_empty"] = json!(available);
        line["book"]["competing_empty"] = json!(competing);
        line
    }

    #[test]
    fn a_side_known_to_be_empty_follows_the_orientation_and_the_view() {
        let ask = vec![level([1.0, 28.0], 5, 0, false)];
        let line = flagged(line_with(ask, vec![]), false, true);
        let s = canonical(&line, Some(DIVINE), Some(CHAOS)).unwrap();
        assert_eq!((s.bids_empty, s.asks_empty), (true, false));
        let v = view(&s, CHAOS);
        assert_eq!((v.bids_empty, v.asks_empty), (true, false));
        let v = view(&s, DIVINE);
        assert_eq!((v.bids_empty, v.asks_empty), (false, true));

        // The same orders captured from the other side.
        let mut mirror = line_with(vec![], vec![level([28.0, 1.0], 5, 0, false)]);
        mirror["market"] = json!({"want": "Chaos Orb", "have": "Divine Orb"});
        let s = canonical(&flagged(mirror, true, false), Some(CHAOS), Some(DIVINE)).unwrap();
        assert!(s.flipped);
        assert_eq!((s.bids_empty, s.asks_empty), (true, false));
        assert_eq!(s.best_ask, Some(28.0));
    }

    #[test]
    fn a_book_without_any_orders_is_stored_only_when_the_game_said_so() {
        let read = |available, competing| {
            let line = flagged(line_with(vec![], vec![]), available, competing);
            canonical(&line, Some(DIVINE), Some(CHAOS))
        };
        for (available, competing) in [(false, false), (true, false), (false, true)] {
            assert_eq!(read(available, competing).unwrap_err(), "bad_levels");
        }
        let s = read(true, true).unwrap();
        assert!(s.bids_empty && s.asks_empty);
        assert_eq!((s.best_bid, s.best_ask), (None, None));
    }

    #[test]
    fn a_side_with_orders_cannot_be_flagged_empty() {
        for (available, competing) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                canonical(
                    &flagged(book_d(), available, competing),
                    Some(DIVINE),
                    Some(CHAOS)
                )
                .unwrap_err(),
                "bad_levels"
            );
        }
    }

    #[test]
    fn empty_sides_survive_storage_and_older_rows_have_none() {
        let mut db = BookStore::open_memory().unwrap();
        let ask = vec![level([1.0, 28.0], 5, 0, false)];
        let line = flagged(line_with(ask, vec![]), false, true);
        let s = canonical(&line, Some(DIVINE), Some(CHAOS)).unwrap();
        db.insert("Covens", &s, 1000).unwrap();
        let latest = |db: &BookStore| {
            db.latest("Covens", &format!("{DIVINE}|{CHAOS}"), s.captured_at_ms)
                .unwrap()
                .unwrap()
        };
        let stored = latest(&db);
        assert_eq!((stored.bids_empty, stored.asks_empty), (true, false));

        // As written before the flags existed.
        db.conn
            .execute(
                "UPDATE book_snapshot SET levels = '{\"bids\":[],\"asks\":[[1,28,5,0,0]]}'",
                [],
            )
            .unwrap();
        let stored = latest(&db);
        assert_eq!((stored.bids_empty, stored.asks_empty), (false, false));
        assert_eq!(stored.asks.len(), 1);
    }

    #[test]
    fn each_rejection_reason_fires() {
        // malformed: not an object, bad id.
        assert_eq!(
            canonical(&json!("nope"), Some(DIVINE), Some(CHAOS)).unwrap_err(),
            "malformed"
        );
        let mut bad = book_d();
        bad["id"] = json!("");
        assert_eq!(
            canonical(&bad, Some(DIVINE), Some(CHAOS)).unwrap_err(),
            "malformed"
        );
        let mut long = book_d();
        long["id"] = json!("x".repeat(65));
        assert_eq!(
            canonical(&long, Some(DIVINE), Some(CHAOS)).unwrap_err(),
            "malformed"
        );
        assert_eq!(market_names(&json!({"id": ""})).unwrap_err(), "malformed");

        // unreadable_market
        let mut null_have = book_d();
        null_have["market"]["have"] = serde_json::Value::Null;
        assert_eq!(
            canonical(&null_have, Some(DIVINE), Some(CHAOS)).unwrap_err(),
            "unreadable_market"
        );
        assert_eq!(
            market_names(&null_have).unwrap(),
            (Some("Divine Orb".into()), None)
        );

        // unknown_item
        assert_eq!(
            canonical(&book_d(), None, Some(CHAOS)).unwrap_err(),
            "unknown_item"
        );
        assert_eq!(
            canonical(&book_d(), Some(DIVINE), None).unwrap_err(),
            "unknown_item"
        );

        // same_item
        assert_eq!(
            canonical(&book_d(), Some(DIVINE), Some(DIVINE)).unwrap_err(),
            "same_item"
        );

        // bad_time: before the PoE2 epoch and further ahead than the slack.
        let mut old = book_d();
        old["ts_ms"] = json!(BOOK_EPOCH_MS - 1);
        assert_eq!(
            canonical(&old, Some(DIVINE), Some(CHAOS)).unwrap_err(),
            "bad_time"
        );
        let mut future = book_d();
        future["ts_ms"] = json!(crate::store::unix_now() * 1000 + FUTURE_SLACK_MS + 60_000);
        assert_eq!(
            canonical(&future, Some(DIVINE), Some(CHAOS)).unwrap_err(),
            "bad_time"
        );

        // bad_levels
        for line in [
            line_with(vec![], vec![]),
            line_with(
                (0..7)
                    .map(|r| level([1.0, 28.0 + r as f64], 1, r, false))
                    .collect(),
                vec![],
            ),
            line_with(
                vec![
                    level([1.0, 28.0], 1, 0, false),
                    level([1.0, 29.0], 1, 0, false),
                ],
                vec![],
            ),
            line_with(vec![level([1.0, 28.0], 1, 6, false)], vec![]),
            line_with(
                vec![json!({"ratio": [1.0, 28.0], "stock": 1, "row": null})],
                vec![],
            ),
            line_with(vec![level([1.0, 28.0], 0, 0, false)], vec![]),
            line_with(vec![level([1.0, 0.001], 1, 0, false)], vec![]),
            // asks falling with row
            line_with(
                vec![
                    level([1.0, 28.0], 1, 0, false),
                    level([1.0, 27.0], 1, 1, false),
                ],
                vec![],
            ),
            // bids rising with row
            line_with(
                vec![],
                vec![
                    level([1.0, 27.0], 1, 0, false),
                    level([1.0, 28.0], 1, 1, false),
                ],
            ),
        ] {
            assert_eq!(
                canonical(&line, Some(DIVINE), Some(CHAOS)).unwrap_err(),
                "bad_levels",
                "{line}"
            );
        }

        // crossed: best bid over best ask by more than 10%.
        let crossed = line_with(
            vec![level([1.0, 28.0], 1, 0, false)],
            vec![level([1.0, 31.0], 1, 0, false)],
        );
        assert_eq!(
            canonical(&crossed, Some(DIVINE), Some(CHAOS)).unwrap_err(),
            "crossed"
        );
    }

    #[test]
    fn equal_bid_and_ask_and_a_small_cross_are_stored() {
        let equal = line_with(
            vec![level([1.0, 28.0], 1, 0, false)],
            vec![level([1.0, 28.0], 1, 0, false)],
        );
        let s = canonical(&equal, Some(DIVINE), Some(CHAOS)).unwrap();
        assert_eq!(s.best_bid, Some(28.0));
        assert_eq!(s.best_ask, Some(28.0));

        // 31 vs 28 * 1.1 = 30.8 is crossed; 30.5 is under the threshold.
        let small = line_with(
            vec![level([1.0, 28.0], 1, 0, false)],
            vec![level([1.0, 30.5], 1, 0, false)],
        );
        assert!(canonical(&small, Some(DIVINE), Some(CHAOS)).is_ok());
    }

    #[test]
    fn insert_dedupes_by_client_id_and_latest_honours_the_cutoff() {
        let mut db = BookStore::open_memory().unwrap();
        let s = canonical(&book_d(), Some(DIVINE), Some(CHAOS)).unwrap();
        assert!(db.insert("Covens", &s, 1000).unwrap());
        assert!(!db.insert("Covens", &s, 2000).unwrap());
        assert_eq!(db.newest().unwrap().0, 1);

        let market_id = format!("{DIVINE}|{CHAOS}");
        let cutoff = s.captured_at_ms;
        assert!(db.latest("Covens", &market_id, cutoff).unwrap().is_some());
        assert!(
            db.latest("Covens", &market_id, cutoff - 1)
                .unwrap()
                .is_none()
        );
        let all = db.latest_all("Covens", cutoff).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[&market_id].best_bid, Some(27.38));
        assert!(db.latest_all("Other", cutoff).unwrap().is_empty());
        let tops = db.tops("Covens", &market_id, 0, cutoff).unwrap();
        assert_eq!(tops.len(), 1);
    }

    #[test]
    fn opening_a_newer_schema_refuses_to_run() {
        let path =
            std::env::temp_dir().join(format!("books-schema-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let db = BookStore::open(&path).unwrap();
            drop(db);
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE meta SET value = '2' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        }
        let err = BookStore::open(&path).unwrap_err().to_string();
        assert!(err.contains("has schema 2, this build expects 1"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_books_db_without_a_version_gets_one() {
        let path =
            std::env::temp_dir().join(format!("books-version-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
        }
        let db = BookStore::open(&path).unwrap();
        let v: String = db
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, "1");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn flip_top_swaps_and_inverts() {
        let t = BookTop {
            captured_at_ms: 5,
            best_bid: Some(27.38),
            best_ask: Some(27.4),
        };
        let f = flip_top_if(t.clone(), true);
        assert_eq!(f.best_bid, Some(round_price(1.0 / 27.4)));
        assert_eq!(f.best_ask, Some(round_price(1.0 / 27.38)));
        assert_eq!(flip_top_if(t, false).best_bid, Some(27.38));
        let none = flip_top_if(
            BookTop {
                captured_at_ms: 5,
                best_bid: None,
                best_ask: Some(2.0),
            },
            true,
        );
        assert_eq!(none.best_bid, Some(0.5));
        assert_eq!(none.best_ask, None);
    }
}
