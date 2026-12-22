//! Display names for currency-exchange items.
//!
//! GGG's feed and little_oil's captured books carry only metadata ids; the
//! names come from RePoE's `base_items.min.json`, filtered to the items the
//! PoE2 exchange has traded. A few names (the Ancient, Faded and Weathered
//! Crisis Fragments) belong to two ids each, so [`ids_of`] returns every id.

use crate::exchange::Realm;
use std::collections::HashMap;
use std::sync::LazyLock;

const NAMES_POE2: &str = include_str!("names_poe2.json");

static NAMES: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(NAMES_POE2).expect("names_poe2.json is a map of item id to name")
});

static IDS: LazyLock<HashMap<String, Vec<String>>> = LazyLock::new(|| {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (id, name) in NAMES.iter() {
        map.entry(name.clone()).or_default().push(id.clone());
    }
    for ids in map.values_mut() {
        ids.sort();
    }
    map
});

/// The display name of `item` on `realm`, when known. PoE1 has none.
pub fn name_of(realm: Realm, item: &str) -> Option<&'static str> {
    match realm {
        Realm::Poe1 => None,
        Realm::Poe2 => NAMES.get(item).map(String::as_str),
    }
}

/// Every item id known under `name` on `realm`, sorted; empty when unknown.
pub fn ids_of(realm: Realm, name: &str) -> &'static [String] {
    match realm {
        Realm::Poe1 => &[],
        Realm::Poe2 => IDS.get(name).map(Vec::as_slice).unwrap_or(&[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::{CHAOS, DIVINE, EXALT};

    #[test]
    fn poe2_base_orbs_have_names() {
        assert_eq!(name_of(Realm::Poe2, CHAOS), Some("Chaos Orb"));
        assert_eq!(name_of(Realm::Poe2, DIVINE), Some("Divine Orb"));
        assert_eq!(name_of(Realm::Poe2, EXALT), Some("Exalted Orb"));
        assert_eq!(name_of(Realm::Poe1, CHAOS), None);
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
        assert!(ids_of(Realm::Poe1, "Chaos Orb").is_empty());
    }

    #[test]
    fn the_table_covers_the_whole_exchange() {
        assert!(NAMES.len() > 700);
        assert!(NAMES.values().all(|n| !n.is_empty()));
    }
}
