#!/usr/bin/env python3
"""Regenerate big_oil's item-name and PoE2 gold-fee tables from upstream.

Run after a game patch adds or renames items, from any directory, with network:

    python3 scripts/refresh-item-tables.py

Ids already in a table are kept; ids traded in the last FEED_HOURS hours of
GGG's currency-exchange feed are added. Names come from RePoE's base items,
trade-site short ids from the official trade static data (else a slug of the
name), and PoE2 gold fees from poe2db's Currency Exchange page. The files are
written only when their text changes, so a second run reports no changes.
"""

import html
import json
import re
import sys
import time
import unicodedata
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
SRC = REPO / "src" / "exchange"

USER_AGENT = "Mozilla/5.0 (X11; Linux x86_64) big_oil-item-refresh (contact: john@2143.me)"
FEED_HOURS = 168
PAUSE_SECS = 0.5
MIN_PAGE_FEES = 500

REPOE = {
    "poe1": "https://repoe-fork.github.io/base_items.min.json",
    "poe2": "https://repoe-fork.github.io/poe2/base_items.min.json",
}
FEED = {
    "poe1": "https://web.poecdn.com/api/currency-exchange",
    "poe2": "https://web.poecdn.com/api/currency-exchange/poe2",
}
TRADE_STATIC = {
    "poe1": "https://www.pathofexile.com/api/trade/data/static",
    "poe2": "https://www.pathofexile.com/api/trade2/data/static",
}
POE2DB_EXCHANGE = "https://poe2db.tw/us/Currency_Exchange"


def get(url: str) -> bytes:
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            return response.read()
    except Exception:
        time.sleep(2)
        with urllib.request.urlopen(request, timeout=60) as response:
            return response.read()


def get_json(url: str):
    return json.loads(get(url))


def slug(name: str) -> str:
    s = name.lower().replace("'", "").replace("\u2019", "")
    s = re.sub(r"\(level (\d+)\)", r"\1", s)
    s = unicodedata.normalize("NFKD", s)
    s = "".join(c for c in s if not unicodedata.combining(c))
    return re.sub(r"[^a-z0-9]+", "-", s).strip("-")


def feed_ids(realm: str) -> set[str]:
    end = int(time.time()) // 3600 * 3600 - 7200
    ids: set[str] = set()
    missing = 0
    for i in range(FEED_HOURS):
        url = f"{FEED[realm]}/{end - i * 3600}"
        try:
            payload = get_json(url)
        except Exception as exc:
            missing += 1
            print(f"warning: {url}: {exc}", file=sys.stderr)
            continue
        for market in payload.get("markets", []):
            ids.update(market.get("market_pair", []))
        time.sleep(PAUSE_SECS)
    print(
        f"{realm}: {FEED_HOURS - missing}/{FEED_HOURS} feed hours read, {len(ids)} ids",
        file=sys.stderr,
    )
    return ids


def text_to_ids(realm: str) -> dict[str, list[str]]:
    payload = get_json(TRADE_STATIC[realm])
    mapping: dict[str, list[str]] = {}
    for group in payload.get("result", []):
        for entry in group.get("entries", []):
            mapping.setdefault(entry["text"], []).append(entry["id"])
    return mapping


def load_json(path: Path) -> dict:
    with path.open(encoding="utf-8") as f:
        return json.load(f)


def poe2db_fees() -> dict[str, int]:
    page = get(POE2DB_EXCHANGE).decode("utf-8", errors="replace")
    pairs = re.findall(
        r'<a class="[^"]*"[^>]*>([^<]+)</a><span>(\d+)</span>', page
    )
    if len(pairs) < MIN_PAGE_FEES:
        raise SystemExit(
            f"poe2db page: only {len(pairs)} fees parsed (expected at least "
            f"{MIN_PAGE_FEES}); the page markup changed?"
        )
    fees: dict[str, int] = {}
    for raw_name, raw_fee in pairs:
        name = html.unescape(raw_name).strip()
        if name in fees:
            print(f"warning: duplicate poe2db fee for {name!r}; keeping the last", file=sys.stderr)
        fees[name] = int(raw_fee)
    return fees


def build_names(
    realm: str,
    existing_ids: set[str],
    extra_ids: set[str],
    repo_items: dict,
    mapping: dict[str, list[str]],
) -> dict[str, dict[str, str]]:
    out: dict[str, dict[str, str]] = {}
    for item_id in sorted(existing_ids | extra_ids):
        name = (repo_items.get(item_id) or {}).get("name")
        if not name:
            print(f"warning: {realm}: no RePoE name for {item_id}; skipped", file=sys.stderr)
            continue
        candidates = mapping.get(name, [])
        short = candidates[0] if len(candidates) == 1 else slug(name)
        out[item_id] = {
            "internal": item_id.rsplit("/", 1)[-1],
            "name": name,
            "short": short,
        }
    return out


def report(label: str, old: dict, new: dict, fmt) -> None:
    added = sorted(set(new) - set(old))
    removed = sorted(set(old) - set(new))
    changed = [i for i in sorted(set(old) & set(new)) if old[i] != new[i]]
    print(f"{label}: {len(new)} entries ({len(added)} added, {len(removed)} removed, {len(changed)} changed)")
    for item_id in added:
        print(f"  + {item_id}  {fmt(new[item_id])}")
    for item_id in removed:
        print(f"  - {item_id}")
    for item_id in changed:
        print(f"  ~ {item_id}  {fmt(old[item_id])} -> {fmt(new[item_id])}")


def write_if_changed(path: Path, text: str) -> bool:
    if path.read_text(encoding="utf-8") == text:
        return False
    path.write_text(text, encoding="utf-8")
    return True


def main() -> int:
    names_paths = {"poe1": SRC / "names_poe1.json", "poe2": SRC / "names_poe2.json"}
    fees_path = SRC / "gold_fees_poe2.json"

    old_names = {realm: load_json(path) for realm, path in names_paths.items()}
    old_fees = load_json(fees_path)

    repo = {realm: get_json(REPOE[realm]) for realm in names_paths}
    mapping = {realm: text_to_ids(realm) for realm in names_paths}
    traded = {realm: feed_ids(realm) for realm in names_paths}
    page_fees = poe2db_fees()

    new_names = {
        "poe1": build_names(
            "poe1", set(old_names["poe1"]), traded["poe1"], repo["poe1"], mapping["poe1"]
        ),
        "poe2": build_names(
            "poe2",
            set(old_names["poe2"]),
            traded["poe2"] | set(old_fees),
            repo["poe2"],
            mapping["poe2"],
        ),
    }
    new_fees = {
        item_id: page_fees[entry["name"]]
        for item_id, entry in sorted(new_names["poe2"].items())
        if entry["name"] in page_fees
    }

    changed = False
    for realm, path in names_paths.items():
        text = json.dumps(new_names[realm], indent=0, ensure_ascii=False) + "\n"
        report(
            path.name,
            old_names[realm],
            new_names[realm],
            lambda e: f"{e['name']} | {e['short']}",
        )
        changed |= write_if_changed(path, text)

    report(fees_path.name, old_fees, new_fees, str)
    changed |= write_if_changed(
        fees_path, json.dumps(new_fees, indent=2, ensure_ascii=False) + "\n"
    )

    print("written" if changed else "no changes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
