//! Trade listings that have sat at their current price for too long.
//!
//! The listings come from the save file the old_oil browser extension writes
//! (`old_oil/lib/export.js` is the other half of this format). Nothing here
//! talks to the network.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const SCHEMA: u32 = 1;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveFile {
    pub schema: u32,
    pub saved_at: i64,
    pub account: String,
    pub captures: Vec<Capture>,
}

/// The listings of one game and league.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capture {
    /// `poe1` or `poe2`.
    pub game: String,
    pub league: String,
    pub updated_at: i64,
    /// How many listings the trade search found; more than `listings` holds
    /// when not every result was scrolled into view.
    pub total: u64,
    pub listings: Vec<Listing>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub id: String,
    pub name: String,
    pub type_line: String,
    pub icon: String,
    pub price_amount: Option<f64>,
    pub price_currency: Option<String>,
    pub price_type: Option<String>,
    pub stash_name: String,
    pub stash_x: Option<i64>,
    pub stash_y: Option<i64>,
    pub w: Option<i64>,
    pub h: Option<i64>,
    pub listed_at: String,
    pub listed_ms: i64,
    pub price_since_ms: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    pub listing: &'a Listing,
    /// Time at the current price.
    pub age_secs: i64,
}

pub fn default_path() -> Result<PathBuf> {
    dirs::download_dir()
        .map(|d| d.join("old_oil-listings.json"))
        .context("cannot determine the downloads directory; pass --file <old_oil-listings.json>")
}

pub fn load(path: &Path) -> Result<SaveFile> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading old_oil save {}", path.display()))?;
    parse(&bytes).with_context(|| format!("parsing {}", path.display()))
}

fn parse(bytes: &[u8]) -> Result<SaveFile> {
    // Check the version first: another schema may not fit these structs.
    #[derive(Deserialize)]
    struct Version {
        schema: u32,
    }
    let Version { schema } = serde_json::from_slice(bytes)?;
    if schema != SCHEMA {
        bail!("unsupported old_oil save schema {schema}; expected {SCHEMA}");
    }
    Ok(serde_json::from_slice(bytes)?)
}

/// The capture to work on. A game or league may be left out when the file
/// holds only one.
pub fn pick<'a>(
    file: &'a SaveFile,
    game: Option<&str>,
    league: Option<&str>,
) -> Result<&'a Capture> {
    let games: BTreeSet<&str> = file.captures.iter().map(|c| c.game.as_str()).collect();
    if games.is_empty() {
        bail!("the old_oil save has no listings; capture a trade search and save again");
    }
    let available = games.iter().copied().collect::<Vec<_>>().join(", ");
    let game = match game {
        Some(game @ ("poe1" | "poe2")) => game,
        Some(other) => bail!("unknown game {other}; use poe1 or poe2"),
        None if games.len() == 1 => &available,
        None => bail!("the old_oil save has several games; pass --game (available: {available})"),
    };
    let captures: Vec<&Capture> = file.captures.iter().filter(|c| c.game == game).collect();
    if captures.is_empty() {
        bail!("the old_oil save has no {game} listings (available: {available})");
    }

    let leagues = captures
        .iter()
        .map(|c| c.league.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    match league {
        Some(league) => captures
            .into_iter()
            .find(|c| c.league == league)
            .with_context(|| format!("no {game} listings in {league} (available: {leagues})")),
        None if captures.len() == 1 => Ok(captures[0]),
        None => bail!("{game} has several leagues; pass --league (available: {leagues})"),
    }
}

/// Listings at their current price for at least `min_age_secs`, oldest first.
pub fn stale_rows(capture: &Capture, now_ms: i64, min_age_secs: i64) -> Vec<Row<'_>> {
    let mut rows: Vec<Row> = capture
        .listings
        .iter()
        .map(|listing| Row {
            listing,
            age_secs: ((now_ms - listing.price_since_ms) / 1000).max(0),
        })
        .filter(|row| row.age_secs >= min_age_secs)
        .collect();
    rows.sort_by(|a, b| {
        (a.listing.price_since_ms, &a.listing.id).cmp(&(b.listing.price_since_ms, &b.listing.id))
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const NOW: i64 = 1_767_225_600_000;
    const HOUR: i64 = 3_600_000;

    fn listing(id: &str, price_since_ms: i64) -> Value {
        json!({
            "id": id, "name": "Headhunter", "typeLine": "Leather Belt", "icon": "",
            "priceAmount": 5, "priceCurrency": "divine", "priceType": "~price",
            "stashName": "14", "stashX": 3, "stashY": 4, "w": 2, "h": 1,
            "listedAt": "2027-01-01T00:00:00Z", "listedMs": price_since_ms,
            "priceSinceMs": price_since_ms,
        })
    }

    fn save(captures: &[(&str, &str, Vec<Value>)]) -> SaveFile {
        let captures: Vec<Value> = captures
            .iter()
            .map(|(game, league, listings)| {
                json!({ "game": game, "league": league, "updatedAt": NOW, "total": 12, "listings": listings })
            })
            .collect();
        let file =
            json!({ "schema": 1, "savedAt": NOW, "account": "Name#1234", "captures": captures });
        parse(file.to_string().as_bytes()).unwrap()
    }

    fn message<T: std::fmt::Debug>(result: Result<T>) -> String {
        format!("{:#}", result.unwrap_err())
    }

    #[test]
    fn reads_both_games_and_missing_values() {
        let mut unpriced = listing("b", NOW);
        for key in [
            "priceAmount",
            "priceCurrency",
            "priceType",
            "stashX",
            "stashY",
            "w",
            "h",
        ] {
            unpriced[key] = Value::Null;
        }
        let file = save(&[
            ("poe1", "Standard", vec![listing("a", NOW)]),
            ("poe2", "Standard", vec![unpriced]),
        ]);
        let first = &file.captures[0].listings[0];
        assert_eq!(first.type_line, "Leather Belt");
        assert_eq!(first.price_amount, Some(5.0));
        assert_eq!((first.stash_x, first.stash_y), (Some(3), Some(4)));
        assert_eq!(first.price_since_ms, NOW);
        let second = &file.captures[1].listings[0];
        assert_eq!(second.price_amount, None);
        assert_eq!(second.stash_x, None);
    }

    #[test]
    fn rejects_another_schema_even_when_its_shape_differs() {
        assert!(
            message(parse(br#"{"schema": 2, "items": []}"#))
                .contains("unsupported old_oil save schema 2; expected 1")
        );
        assert!(parse(b"not json").is_err());
        assert!(load(Path::new("/nonexistent/old_oil.json")).is_err());
    }

    #[test]
    fn picks_by_game_and_league() {
        let file = save(&[
            ("poe1", "Covens", vec![]),
            ("poe1", "Standard", vec![]),
            ("poe2", "Standard", vec![]),
        ]);
        assert!(message(pick(&file, None, None)).contains("available: poe1, poe2"));
        assert!(message(pick(&file, Some("poe1"), None)).contains("available: Covens, Standard"));
        assert!(message(pick(&file, Some("poe1"), Some("covens"))).contains("Covens, Standard"));
        assert!(message(pick(&file, Some("poe3"), None)).contains("unknown game"));

        let picked = pick(&file, Some("poe1"), Some("Standard")).unwrap();
        assert_eq!(
            (picked.game.as_str(), picked.league.as_str()),
            ("poe1", "Standard")
        );
        assert_eq!(pick(&file, Some("poe2"), None).unwrap().game, "poe2");
    }

    #[test]
    fn a_single_capture_needs_no_arguments() {
        let file = save(&[("poe2", "Standard", vec![])]);
        assert_eq!(pick(&file, None, None).unwrap().game, "poe2");
        assert!(message(pick(&file, Some("poe1"), None)).contains("available: poe2"));
        assert!(message(pick(&save(&[]), None, None)).contains("no listings"));
    }

    #[test]
    fn keeps_rows_past_the_threshold_oldest_first() {
        let file = save(&[(
            "poe1",
            "Standard",
            vec![
                listing("fresh", NOW - 4 * HOUR + 1000),
                listing("b", NOW - 4 * HOUR),
                listing("a", NOW - 4 * HOUR),
                listing("oldest", NOW - 9 * HOUR),
                listing("future", NOW + HOUR),
            ],
        )]);
        let ids = |min_age| {
            stale_rows(&file.captures[0], NOW, min_age)
                .iter()
                .map(|r| r.listing.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(4 * 3600), ["oldest", "a", "b"]);
        assert_eq!(ids(0), ["oldest", "a", "b", "fresh", "future"]);
        let rows = stale_rows(&file.captures[0], NOW, 0);
        assert_eq!(rows[0].age_secs, 9 * 3600);
        assert_eq!(rows[4].age_secs, 0);
    }
}
