//! Three names for every currency-exchange item: its internal metadata id
//! (the table key; the internal name is the id's last segment, e.g.
//! `CurrencyModValues`), its nice name (`Divine Orb`), and its short name
//! (`divine`, GGG's trade-site item id, as used by poe2scout and the official
//! trade static data).
//!
//! GGG's feed and little_oil's captured books carry only metadata ids, so the
//! nice names come from RePoE's `base_items.min.json`, filtered to the items
//! the exchange has traded; the short names come from the trade static data
//! where an item is listed, else a slug of the nice name. Both tables are
//! embedded JSON maps of metadata id to `{"internal", "name", "short"}`.
//! Refresh these tables with scripts/refresh-item-tables.py.

use crate::exchange::Realm;
use std::collections::HashMap;
use std::sync::LazyLock;

const NAMES_POE2: &str = include_str!("names_poe2.json");
const NAMES_POE1: &str = include_str!("names_poe1.json");

#[derive(serde::Deserialize, Debug)]
struct Entry {
    name: String,
    short: String,
}

static NAMES_POE2_MAP: LazyLock<HashMap<String, Entry>> = LazyLock::new(|| {
    serde_json::from_str(NAMES_POE2).expect("names_poe2.json is a map of item id to name and short")
});

static NAMES_POE1_MAP: LazyLock<HashMap<String, Entry>> = LazyLock::new(|| {
    serde_json::from_str(NAMES_POE1).expect("names_poe1.json is a map of item id to name and short")
});

fn table(realm: Realm) -> &'static HashMap<String, Entry> {
    match realm {
        Realm::Poe1 => &NAMES_POE1_MAP,
        Realm::Poe2 => &NAMES_POE2_MAP,
    }
}

/// The nice display name of `item` on `realm`, when known.
pub fn name_of(realm: Realm, item: &str) -> Option<&'static str> {
    table(realm).get(item).map(|e| e.name.as_str())
}

/// The short name of `item` on `realm` (the trade-site id, e.g. `divine`).
pub fn short_of(realm: Realm, item: &str) -> Option<&'static str> {
    table(realm).get(item).map(|e| e.short.as_str())
}

static IDS_POE2: LazyLock<HashMap<String, Vec<String>>> =
    LazyLock::new(|| ids_by_name(&NAMES_POE2_MAP));
static IDS_POE1: LazyLock<HashMap<String, Vec<String>>> =
    LazyLock::new(|| ids_by_name(&NAMES_POE1_MAP));

fn ids_by_name(names: &HashMap<String, Entry>) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (id, entry) in names.iter() {
        map.entry(entry.name.clone()).or_default().push(id.clone());
    }
    for ids in map.values_mut() {
        ids.sort();
    }
    map
}

/// Every item id known under nice `name` on `realm`, sorted; empty when
/// unknown. A few nice names (the Ancient, Faded and Weathered Crisis
/// Fragments) belong to two ids each, so this returns every id.
pub fn ids_of(realm: Realm, name: &str) -> &'static [String] {
    let map = match realm {
        Realm::Poe1 => &IDS_POE1,
        Realm::Poe2 => &IDS_POE2,
    };
    map.get(name).map(Vec::as_slice).unwrap_or(&[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::{CHAOS, DIVINE, EXALT};

    #[test]
    fn base_orbs_have_nice_and_short_names_on_both_realms() {
        for realm in [Realm::Poe1, Realm::Poe2] {
            assert_eq!(name_of(realm, CHAOS), Some("Chaos Orb"));
            assert_eq!(name_of(realm, DIVINE), Some("Divine Orb"));
            assert_eq!(name_of(realm, EXALT), Some("Exalted Orb"));
            assert_eq!(short_of(realm, CHAOS), Some("chaos"));
            assert_eq!(short_of(realm, DIVINE), Some("divine"));
            assert_eq!(short_of(realm, EXALT), Some("exalted"));
        }
        assert_eq!(name_of(Realm::Poe2, "Metadata/Items/Nope"), None);
        assert_eq!(short_of(Realm::Poe1, "Metadata/Items/Nope"), None);
    }

    #[test]
    fn ids_round_trip_and_ambiguous_names_keep_every_id() {
        assert_eq!(ids_of(Realm::Poe2, "Chaos Orb"), [CHAOS.to_string()]);
        let fragment = ids_of(Realm::Poe2, "Weathered Crisis Fragment");
        assert_eq!(fragment.len(), 2);
        for id in fragment {
            assert_eq!(name_of(Realm::Poe2, id), Some("Weathered Crisis Fragment"));
        }
        assert!(ids_of(Realm::Poe2, "Not An Item").is_empty());
        assert_eq!(ids_of(Realm::Poe1, "Chaos Orb"), [CHAOS.to_string()]);
    }

    #[test]
    fn both_tables_have_three_names_for_every_item() {
        for (raw, map) in [
            (NAMES_POE2, &*NAMES_POE2_MAP),
            (NAMES_POE1, &*NAMES_POE1_MAP),
        ] {
            let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
            assert!(map.len() > 700);
            for (id, entry) in map {
                let internal = id.rsplit('/').next().unwrap();
                let value = &parsed[id];
                assert_eq!(value["internal"], internal, "{id}");
                assert_eq!(value["name"], entry.name, "{id}");
                assert_eq!(value["short"], entry.short, "{id}");
                assert!(!entry.name.is_empty(), "{id}");
                assert!(!entry.short.is_empty(), "{id}");
            }
        }
    }
}
