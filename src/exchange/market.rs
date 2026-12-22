//! Pair orientation and the derived per-pair series / market list over GGG's
//! hourly digest. Pure functions: no HTTP, no database.

use crate::exchange::names;
use crate::exchange::serve::{CHANGE_SLACK, DAY, HOURLY_SPAN, median, round_price, round6};
use crate::exchange::store::MarketHour;
use crate::exchange::{CHAOS, DIVINE, EXALT, Realm};
use std::collections::HashMap;

/// The quote currency of a stored market when the caller names none: the
/// first of chaos, exalt and divine present in the pair, else `b`.
pub fn default_quote<'a>(a: &'a str, b: &'a str) -> &'a str {
    for q in [CHAOS, EXALT, DIVINE] {
        if a == q || b == q {
            return q;
        }
    }
    b
}

/// One hour of a pair, oriented so `price` is quote per base.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PairHour {
    pub hour: i64,
    /// `volume_quote / volume`; `null` without trades.
    pub price: Option<f64>,
    pub low: Option<f64>,
    pub high: Option<f64>,
    pub volume: i64,
    pub volume_quote: i64,
    /// `[lo, hi]` in base units.
    pub stock: [i64; 2],
    /// `[lo, hi]` in quote units.
    pub stock_quote: [i64; 2],
    /// Value waiting to buy the base over value for sale, in quote terms.
    /// Above 1 means more value waiting to buy than to sell.
    pub imbalance: Option<f64>,
}

fn ratio_price(base_ratio: i64, quote_ratio: i64) -> Option<f64> {
    if base_ratio <= 0 || quote_ratio <= 0 {
        return None;
    }
    let p = quote_ratio as f64 / base_ratio as f64;
    p.is_finite().then_some(p)
}

fn mean(lo_hi: [i64; 2]) -> f64 {
    (lo_hi[0] as f64 + lo_hi[1] as f64) / 2.0
}

/// One stored hour as a `quote`-per-base point. `quote` is one of the pair's
/// sides; anything else is treated as `b`.
pub fn orient(row: &MarketHour, quote: &str) -> PairHour {
    let (iq, ib) = if row.a == quote { (0, 1) } else { (1, 0) };
    let price = ratio_price(row.vol[ib], row.vol[iq]).map(round_price);
    let (low, high) = match (
        ratio_price(row.ratio_lo[ib], row.ratio_lo[iq]),
        ratio_price(row.ratio_hi[ib], row.ratio_hi[iq]),
    ) {
        (Some(p_lo), Some(p_hi)) => {
            let (lo, _, hi) = crate::exchange::store::chaos_band(p_lo, p_hi);
            (Some(round_price(lo)), Some(round_price(hi)))
        }
        _ => (None, None),
    };
    let stock = [row.stock_lo[ib], row.stock_hi[ib]];
    let stock_quote = [row.stock_lo[iq], row.stock_hi[iq]];
    let imbalance = match price {
        Some(p) => {
            let (s, sq) = (mean(stock), mean(stock_quote));
            (s > 0.0 && sq > 0.0 && p > 0.0).then(|| round_price(sq / (s * p)))
        }
        None => None,
    };
    PairHour {
        hour: row.hour,
        price,
        low,
        high,
        volume: row.vol[ib],
        volume_quote: row.vol[iq],
        stock,
        stock_quote,
        imbalance,
    }
}

/// Oriented points (oldest first, as `market_hours` returns its rows) and the
/// bucket they span: hourly until the series is longer than `HOURLY_SPAN`,
/// then one point per UTC day.
pub fn series(rows: Vec<MarketHour>, quote: &str) -> (&'static str, Vec<PairHour>) {
    let points: Vec<PairHour> = rows.iter().map(|r| orient(r, quote)).collect();
    let span = match (points.first(), points.last()) {
        (Some(first), Some(last)) => last.hour - first.hour,
        _ => 0,
    };
    if span <= HOURLY_SPAN {
        return ("hour", points);
    }
    let mut days: Vec<(i64, Vec<PairHour>)> = Vec::new();
    for p in points {
        let day = p.hour - p.hour.rem_euclid(DAY);
        match days.last_mut() {
            Some((d, list)) if *d == day => list.push(p),
            _ => days.push((day, vec![p])),
        }
    }
    let out = days
        .into_iter()
        .map(|(day, ps)| daily_point(day, &ps))
        .collect();
    ("day", out)
}

fn daily_point(day: i64, ps: &[PairHour]) -> PairHour {
    let volume: i64 = ps.iter().map(|p| p.volume).sum();
    let volume_quote: i64 = ps.iter().map(|p| p.volume_quote).sum();
    let price =
        (volume > 0 && volume_quote > 0).then(|| round_price(volume_quote as f64 / volume as f64));
    let med = |get: fn(&PairHour) -> Option<f64>| {
        median(ps.iter().filter_map(get).collect()).map(round_price)
    };
    let med_i = |get: fn(&PairHour) -> i64| {
        median(ps.iter().map(|p| get(p) as f64).collect())
            .map(|m| m.round() as i64)
            .unwrap_or(0)
    };
    PairHour {
        hour: day,
        price,
        low: med(|p| p.low),
        high: med(|p| p.high),
        volume,
        volume_quote,
        stock: [med_i(|p| p.stock[0]), med_i(|p| p.stock[1])],
        stock_quote: [med_i(|p| p.stock_quote[0]), med_i(|p| p.stock_quote[1])],
        imbalance: med(|p| p.imbalance),
    }
}

/// One row of the market list.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MarketRow {
    /// The stored canonical key (`a|b`), used to look up captured books.
    #[serde(skip)]
    pub market_id: String,
    pub base: String,
    pub quote: String,
    pub base_name: Option<&'static str>,
    pub quote_name: Option<&'static str>,
    pub base_short: Option<&'static str>,
    pub quote_short: Option<&'static str>,
    /// Newest hour with trades; `0` when the pair never traded in the window.
    pub hour: i64,
    pub price: Option<f64>,
    pub change_24h: Option<f64>,
    pub volume_24h: i64,
    pub volume_quote_24h: i64,
    /// 24 h quote volume expressed in chaos; `null` for other quote currencies.
    pub value_24h: Option<f64>,
    pub stock: [i64; 2],
    pub stock_quote: [i64; 2],
    pub imbalance: Option<f64>,
}

/// The 24 h chaos rate of `quote`, from its own chaos market in `rows`:
/// summed chaos traded over summed units traded. `None` when that market did
/// not trade.
fn chaos_rate(rows: &[MarketHour], newest: i64, quote: &str) -> Option<f64> {
    let mut chaos = 0i64;
    let mut units = 0i64;
    for row in rows.iter().filter(|r| r.hour > newest - DAY) {
        let (ci, ui) = if row.a == CHAOS {
            (0, 1)
        } else if row.b == CHAOS {
            (1, 0)
        } else {
            continue;
        };
        if (if ui == 0 { &row.a } else { &row.b }) != quote {
            continue;
        }
        chaos += row.vol[ci];
        units += row.vol[ui];
    }
    (units > 0 && chaos > 0).then(|| chaos as f64 / units as f64)
}

/// The market list for a league: one row per pair whose base traded in the
/// 24 hours ending at `newest`, busiest by chaos value first (`null` last).
/// `rows` comes from `markets_between(league, newest - 30 * HOUR, newest)`.
pub fn list(rows: &[MarketHour], newest: i64, realm: Realm) -> Vec<MarketRow> {
    let mut groups: Vec<Vec<&MarketHour>> = Vec::new();
    let mut index: HashMap<(&str, &str), usize> = HashMap::new();
    for row in rows {
        let key = (row.a.as_str(), row.b.as_str());
        match index.get(&key) {
            Some(&i) => groups[i].push(row),
            None => {
                index.insert(key, groups.len());
                groups.push(vec![row]);
            }
        }
    }
    let mut out = Vec::new();
    for group in groups {
        // Newest first, as markets_between returns them.
        let first = group[0];
        let (a, b) = (first.a.as_str(), first.b.as_str());
        let quote = default_quote(a, b).to_string();
        let base = if quote == a { b } else { a }.to_string();
        let points: Vec<PairHour> = group.iter().map(|r| orient(r, &quote)).collect();
        let volume_24h: i64 = points
            .iter()
            .filter(|p| p.hour > newest - DAY)
            .map(|p| p.volume)
            .sum();
        if volume_24h <= 0 {
            continue;
        }
        let volume_quote_24h: i64 = points
            .iter()
            .filter(|p| p.hour > newest - DAY)
            .map(|p| p.volume_quote)
            .sum();
        let latest = points.iter().find(|p| p.volume > 0 || p.price.is_some());
        let (hour, price) = match latest {
            Some(p) => (p.hour, p.price),
            None => (0, None),
        };
        let traded: Vec<&PairHour> = points.iter().filter(|p| p.price.is_some()).collect();
        let change_24h = change(&traded);
        let value_24h = if volume_quote_24h <= 0 {
            None
        } else if quote == CHAOS {
            Some(volume_quote_24h as f64)
        } else if quote == DIVINE || quote == EXALT {
            chaos_rate(rows, newest, &quote).map(|rate| round_price(volume_quote_24h as f64 * rate))
        } else {
            None
        };
        let newest_row = &points[0];
        out.push(MarketRow {
            market_id: format!("{a}|{b}"),
            base_name: names::name_of(realm, &base),
            quote_name: names::name_of(realm, &quote),
            base_short: names::short_of(realm, &base),
            quote_short: names::short_of(realm, &quote),
            base,
            quote,
            hour,
            price,
            change_24h,
            volume_24h,
            volume_quote_24h,
            value_24h,
            stock: newest_row.stock,
            stock_quote: newest_row.stock_quote,
            imbalance: newest_row.imbalance,
        });
    }
    out.sort_by(|x, y| match (x.value_24h, y.value_24h) {
        (Some(a), Some(b)) => b.total_cmp(&a),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    out
}

/// The newest traded price against the one at or before the day before it, at
/// most `CHANGE_SLACK` older (the rule of `serve::change`). `traded` is newest
/// first and every point has a price.
fn change(traded: &[&PairHour]) -> Option<f64> {
    let latest = traded.first()?;
    let price = latest.price?;
    let target = latest.hour - DAY;
    let reference = traded.iter().find(|p| p.hour <= target)?;
    let ref_price = reference.price?;
    if target - reference.hour > CHANGE_SLACK || ref_price <= 0.0 {
        return None;
    }
    Some(round6(price / ref_price - 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::HOUR;

    const CHAOS: &str = crate::exchange::CHAOS;
    const DIVINE: &str = crate::exchange::DIVINE;
    const EXALT: &str = crate::exchange::EXALT;

    fn hour(h: i64, a: &str, b: &str, lo: [i64; 4], hi: [i64; 4], vol: [i64; 2]) -> MarketHour {
        // lo/hi: ratio_lo_a, ratio_lo_b, ratio_hi_a, ratio_hi_b? keep simple:
        // pass [ratio_lo_a, ratio_lo_b, ratio_hi_a, ratio_hi_b] in ratio_lo/hi
        MarketHour {
            hour: h,
            a: a.to_string(),
            b: b.to_string(),
            vol,
            stock_lo: [lo[0], lo[1]],
            stock_hi: [lo[2], lo[3]],
            ratio_lo: [hi[0], hi[1]],
            ratio_hi: [hi[2], hi[3]],
        }
    }

    #[test]
    fn default_quote_prefers_chaos_then_exalt_then_divine_else_b() {
        assert_eq!(default_quote(DIVINE, CHAOS), CHAOS);
        assert_eq!(default_quote(CHAOS, EXALT), CHAOS);
        assert_eq!(default_quote(EXALT, DIVINE), EXALT);
        assert_eq!(
            default_quote("Metadata/Items/X", "Metadata/Items/Y"),
            "Metadata/Items/Y"
        );
    }

    #[test]
    fn orient_reports_quote_per_base() {
        // a = Divine, b = Chaos: 2 divines for 200 chaos, 10 divines traded.
        let row = hour(
            0,
            DIVINE,
            CHAOS,
            [5, 100, 8, 160],
            [1, 100, 1, 100],
            [10, 2000],
        );
        let p = orient(&row, CHAOS);
        assert_eq!(p.volume, 10);
        assert_eq!(p.volume_quote, 2000);
        assert_eq!(p.price, Some(200.0));
        assert_eq!(p.stock, [5, 8]);
        assert_eq!(p.stock_quote, [100, 160]);
        // ratio_lo: chaos/divine = 100/1 = 100; ratio_hi: 100/1 = 100.
        assert_eq!(p.low, Some(100.0));
        assert_eq!(p.high, Some(100.0));
        // mean quote 130 / (mean base 6.5 * 200) = 0.1.
        assert_eq!(p.imbalance, Some(0.1));

        // The same row read with base and quote swapped.
        let p = orient(&row, DIVINE);
        assert_eq!(p.price, Some(0.005));
        assert_eq!(p.volume, 2000);
        assert_eq!(p.volume_quote, 10);
    }

    #[test]
    fn orient_has_no_price_without_trades() {
        let row = hour(0, DIVINE, CHAOS, [5, 100, 8, 160], [1, 100, 1, 100], [0, 0]);
        let p = orient(&row, CHAOS);
        assert_eq!(p.price, None);
        assert_eq!(p.imbalance, None);
        assert_eq!(p.low, Some(100.0));
    }

    #[test]
    fn series_stays_hourly_until_past_a_month_then_sums_days() {
        let rows: Vec<MarketHour> = (0..3)
            .map(|h| {
                hour(
                    h * HOUR,
                    DIVINE,
                    CHAOS,
                    [1, 100, 1, 100],
                    [1, 100, 1, 100],
                    [10 + h, (10 + h) * 100],
                )
            })
            .collect();
        let (bucket, points) = series(rows, CHAOS);
        assert_eq!(bucket, "hour");
        assert_eq!(points.len(), 3);
        assert_eq!(points[0].hour, 0);
        assert_eq!(points[2].price, Some(100.0));

        // Two hours in one UTC day and one 31 days later, so the series spans
        // more than a month.
        let day = 31 * DAY;
        let rows = vec![
            hour(
                day,
                DIVINE,
                CHAOS,
                [1, 100, 1, 100],
                [1, 100, 1, 100],
                [1, 100],
            ),
            hour(
                day + HOUR,
                DIVINE,
                CHAOS,
                [1, 100, 1, 100],
                [1, 100, 1, 100],
                [3, 500],
            ),
            hour(
                day + 31 * DAY,
                DIVINE,
                CHAOS,
                [1, 100, 1, 100],
                [1, 100, 1, 100],
                [2, 500],
            ),
        ];
        let (bucket, points) = series(rows, CHAOS);
        assert_eq!(bucket, "day");
        assert_eq!(points.len(), 2);
        // 600 chaos over 4 divines.
        assert_eq!(points[0].price, Some(150.0));
        assert_eq!(points[0].volume, 4);
        assert_eq!(points[0].volume_quote, 600);
        assert_eq!(points[1].price, Some(250.0));
    }

    #[test]
    fn list_summarises_pairs_and_values_them_in_chaos() {
        let newest = 100 * HOUR;
        let rows = vec![
            // Newest first: DIVINE/CHAOS at newest and 25h earlier.
            hour(
                newest,
                DIVINE,
                CHAOS,
                [10, 100, 10, 100],
                [1, 110, 1, 110],
                [10, 1100],
            ),
            hour(
                newest - 25 * HOUR,
                DIVINE,
                CHAOS,
                [10, 100, 10, 100],
                [1, 100, 1, 100],
                [5, 500],
            ),
            // An exalt pair: 10 exalts for 120 chaos, 24 h volume 100 exalts.
            hour(
                newest,
                EXALT,
                CHAOS,
                [10, 100, 10, 100],
                [10, 120, 10, 120],
                [100, 1200],
            ),
            // An obscure quote (b, since neither side is chaos/exalt/divine):
            // no chaos rate, so no value.
            hour(
                newest,
                "Metadata/Items/Aaa",
                "Metadata/Items/Bbb",
                [0, 0, 0, 0],
                [1, 2, 1, 2],
                [3, 6],
            ),
        ];
        let out = list(&rows, newest, Realm::Poe2);
        let by = |base: &str, quote: &str| {
            out.iter()
                .find(|r| r.base == base && r.quote == quote)
                .unwrap()
        };
        let divine = by(DIVINE, CHAOS);
        assert_eq!(divine.price, Some(110.0));
        assert_eq!(divine.volume_24h, 10);
        assert_eq!(divine.volume_quote_24h, 1100);
        assert_eq!(divine.value_24h, Some(1100.0));
        // Reference 25h back at 100: 110 / 100 - 1 within the slack.
        assert_eq!(divine.change_24h, Some(0.1));
        assert_eq!(divine.base_name, Some("Divine Orb"));
        assert_eq!(divine.quote_name, Some("Chaos Orb"));
        assert_eq!(divine.base_short, Some("divine"));
        assert_eq!(divine.quote_short, Some("chaos"));

        let exalt = by(EXALT, CHAOS);
        assert_eq!(exalt.price, Some(12.0));
        assert_eq!(exalt.value_24h, Some(1200.0));

        let obscure = by("Metadata/Items/Aaa", "Metadata/Items/Bbb");
        assert_eq!(obscure.value_24h, None);

        // Busiest first by chaos value; the null value last.
        let vals: Vec<Option<f64>> = out.iter().map(|r| r.value_24h).collect();
        assert_eq!(vals.last(), Some(&None));
        assert!(vals[0].unwrap() >= vals[1].unwrap());
    }

    #[test]
    fn list_values_divine_and_exalt_quotes_through_their_chaos_market() {
        let newest = 100 * HOUR;
        let rows = vec![
            // Divine's own chaos market: 10 divines for 1000 chaos -> 100 c/div.
            hour(
                newest,
                DIVINE,
                CHAOS,
                [1, 10, 1, 10],
                [1, 100, 1, 100],
                [10, 1000],
            ),
            // Exalt's own chaos market: 100 exalts for 1200 chaos -> 12 c/ex.
            hour(
                newest,
                EXALT,
                CHAOS,
                [1, 12, 1, 12],
                [1, 12, 1, 12],
                [100, 1200],
            ),
            // Exalt/Divine: 5 divines for 50 exalts.
            hour(newest, EXALT, DIVINE, [1, 1, 1, 1], [10, 1, 10, 1], [50, 5]),
        ];
        let out = list(&rows, newest, Realm::Poe2);
        // EXALT is preferred over DIVINE, so the row is DIVINE base, EXALT quote.
        let pair = out
            .iter()
            .find(|r| r.base == DIVINE && r.quote == EXALT)
            .expect("exalt is the preferred quote");
        assert_eq!(pair.volume_24h, 5);
        assert_eq!(pair.volume_quote_24h, 50);
        // 50 exalts at 12 chaos each = 600 chaos.
        assert_eq!(pair.value_24h, Some(600.0));
    }

    #[test]
    fn change_is_null_past_the_slack() {
        let newest = 100 * HOUR;
        let rows = vec![
            hour(
                newest,
                DIVINE,
                CHAOS,
                [0, 0, 0, 0],
                [1, 100, 1, 100],
                [1, 100],
            ),
            hour(
                newest - 31 * HOUR,
                DIVINE,
                CHAOS,
                [0, 0, 0, 0],
                [1, 90, 1, 90],
                [1, 90],
            ),
        ];
        let out = list(&rows, newest, Realm::Poe2);
        let divine = out.iter().find(|r| r.base == DIVINE).unwrap();
        assert_eq!(divine.change_24h, None);
    }

    #[test]
    fn pairs_without_base_volume_are_left_out() {
        let newest = 100 * HOUR;
        let rows = vec![hour(
            newest - 2 * DAY,
            DIVINE,
            CHAOS,
            [1, 1, 1, 1],
            [1, 100, 1, 100],
            [1, 100],
        )];
        assert!(list(&rows, newest, Realm::Poe1).is_empty());
    }
}
