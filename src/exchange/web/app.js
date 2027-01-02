"use strict";
// The page. Everything it shows comes from the same-origin API: /leagues for
// the league picker, /overview for the item table, /history for one item's
// chart, /markets and /market for the market list and pair pages, and /book
// for captured order books. Item names are the raw game paths; display names
// sit beneath them.
(() => {
  const DIVINE = "Metadata/Items/Currency/CurrencyModValues";
  const EXALT = "Metadata/Items/Currency/CurrencyAddModToRare";
  const CHAOS = "Metadata/Items/Currency/CurrencyRerollRare";
  // Display currencies. `item` is the currency's own item, whose chaos price
  // converts chaos into it; chaos has none.
  const UNITS = {
    chaos: { label: "Chaos", orb: "Chaos Orb", suffix: " c", short: "chaos", item: null },
    divine: { label: "Divine", orb: "Divine Orb", suffix: " div", short: "divine", item: DIVINE },
    exalt: { label: "Exalt", orb: "Exalted Orb", suffix: " ex", short: "exalted", item: EXALT },
  };
  // Exalts are a quote currency only in PoE2: PoE1 has a couple of exalt markets an hour.
  const REALMS = [
    { id: "poe2", label: "PoE2", api: "/v1/poe2", units: ["chaos", "divine", "exalt"] },
    { id: "poe1", label: "PoE1", api: "/v1", units: ["chaos", "divine"] },
  ];
  // Overlay colours for each market an item trades in, by quote currency.
  const MARKET_COLOURS = { chaos: "#e0b040", divine: "#6fa8ff", exalt: "#c58af9" };
  const PREFIX = "Metadata/Items/";
  const RANGES = ["24h", "7d", "30d", "all"];
  const OVERVIEW_TTL_MS = 5 * 60 * 1000;
  const MARKETS_TTL_MS = 60 * 1000;
  // Rows of the markets table built at once; "Show more" adds another batch.
  const MARKET_PAGE = 300;
  const MARKET_FILTERS = [
    { id: "All", label: "All" },
    { id: "Chaos", label: "Chaos", quote: CHAOS },
    { id: "Divine", label: "Divine", quote: DIVINE },
    { id: "Exalt", label: "Exalt", quote: EXALT },
    { id: "Book", label: "With a book" },
  ];
  const MARKET_COLUMNS = [
    { key: "name", label: "Pair" },
    { key: "price", label: "Price" },
    { key: "change_24h", label: "24h" },
    { key: "volume_24h", label: "Volume 24h (base)" },
    { key: "value_24h", label: "Value 24h (chaos)" },
    {
      key: "stockMean",
      label: "Stock for sale",
      title: "Newest hour's mean of lowest and highest stock, in base units",
    },
    {
      key: "stockQuoteMean",
      label: "Waiting to buy",
      title: "Newest hour's mean of lowest and highest stock, in quote units",
    },
    {
      key: "imbalance",
      label: "Imbalance",
      title: "Value waiting to buy the base over value for sale; above 1:1 means more buyers' value than sellers'",
    },
    { key: "bookAge", label: "Book", title: "Best bid / best ask of the last captured book, and its age" },
  ];
  const SVGNS = "http://www.w3.org/2000/svg";
  const $ = (id) => document.getElementById(id);

  const state = {
    realm: REALMS[0],
    league: null,
    category: "All",
    item: null,
    query: "",
    unit: UNITS[localStorage.getItem("unit")] ? localStorage.getItem("unit") : "chaos",
    range: RANGES.includes(localStorage.getItem("range")) ? localStorage.getItem("range") : "7d",
    log: localStorage.getItem("log") === "1",
    compare: localStorage.getItem("compare") === "1",
    sort: { key: "traded", dir: -1 },
    // Routing: "items" (list or category), "item", "markets", "pair".
    page: "items",
    markets: null,
    marketFilter: "All",
    marketSort: { key: "value_24h", dir: -1 },
    marketLimit: MARKET_PAGE,
    marketKey: "",
    pair: null,
    pairChart: "price",
  };
  const leaguesByRealm = {};
  const overviews = new Map(); // "realm|league" -> { at, body }
  const marketLists = new Map(); // "realm|league" -> { at, body }
  let overview = null;
  let chart = null;
  let seq = 0;
  let pairData = null;
  let pairTimer = null;

  // ---- helpers -------------------------------------------------------------

  function el(tag, attrs, ...children) {
    const e = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v == null || v === false) continue;
      if (k === "class") e.className = v;
      else if (k === "text") e.textContent = v;
      else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
      else e.setAttribute(k, v);
    }
    for (const c of children) if (c != null) e.append(c);
    return e;
  }

  async function api(realm, path, params) {
    const url = new URL(realm.api + path, location.origin);
    for (const [k, v] of Object.entries(params || {})) {
      if (v != null) url.searchParams.set(k, v);
    }
    const res = await fetch(url);
    const body = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(body.error || `${res.status} ${res.statusText}`);
    return body;
  }

  function href(realm, league, kind, value, value2) {
    let h = "#/" + realm.id;
    if (league) {
      h += "/" + encodeURIComponent(league);
      if (kind) {
        h += "/" + kind;
        if (value != null) h += "/" + encodeURIComponent(value);
        if (value2 != null) h += "/" + encodeURIComponent(value2);
      }
    }
    return h;
  }

  function parseHash() {
    const parts = location.hash.replace(/^#\/?/, "").split("/").map((p) => {
      try { return decodeURIComponent(p); } catch { return p; }
    });
    return {
      realm: REALMS.find((r) => r.id === parts[0]) || REALMS[0],
      league: parts[1] || null,
      kind: parts[2] || null,
      value: parts[3] || null,
      value2: parts[4] || null,
    };
  }

  // An item has three names: its internal metadata id (the item itself), its
  // nice name ("Divine Orb"), and its short name ("divine"). The API carries
  // the nice and short names; the internal name is the last path segment.
  const nameOf = (item) => item.split("/").pop();
  const niceName = (item, name) => name || nameOf(item);
  const shortName = (item, short) => short || nameOf(item);
  function categoryOf(item) {
    if (!item.startsWith(PREFIX)) return "Other";
    return item.slice(PREFIX.length).split("/")[0] || "Other";
  }
  /// `SoulCores` -> `Soul Cores`; the category key stays internal.
  const categoryLabel = (c) => c.replace(/([a-z0-9])([A-Z])/g, "$1 $2");

  function fmtPrice(x) {
    if (x == null || !isFinite(x)) return "—";
    const a = Math.abs(x);
    if (a >= 1000) return x.toLocaleString(undefined, { maximumFractionDigits: 0 });
    if (a >= 100) return x.toFixed(1);
    if (a >= 1) return x.toFixed(2);
    if (a === 0) return "0";
    return x.toPrecision(3);
  }
  /// A price as "items : currency" with the smaller side 1, so 0.000111 div reads 9,009 : 1 div.
  function fmtRatio(x, suffix = unitSuffix()) {
    if (x == null || !isFinite(x) || x <= 0) return "—";
    return x < 1 ? `${fmtPrice(1 / x)} : 1${suffix}` : `1 : ${fmtPrice(x)}${suffix}`;
  }
  const fmtInt = (n) => (n == null ? "—" : Math.round(n).toLocaleString());
  /// The exchange's gold fee per unit bought, and per 1 display unit of value bought.
  const fmtGold = (fee) => (fee == null ? "—" : `${fmtInt(fee)} g`);
  function fmtGoldPerValue(fee, price) {
    if (fee == null || price == null || !(price > 0)) return null;
    return `${fmtPrice(fee / price)} g per 1${unitSuffix()}`;
  }
  function fmtPct(x) {
    if (x == null) return "—";
    return (x > 0 ? "+" : "") + (x * 100).toFixed(1) + "%";
  }
  const fmtImbalance = (x) => (x == null || !isFinite(x) ? "—" : x.toFixed(1) + " : 1");
  const trend = (x) => (x == null || Math.abs(x) < 0.005 ? "flat" : x > 0 ? "up" : "down");
  /// The display currency: the saved choice when this realm offers it, else chaos.
  const curUnit = () => (state.realm.units.includes(state.unit) ? state.unit : "chaos");
  const unitSuffix = () => UNITS[curUnit()].suffix;
  /// The short name of the chosen unit, from the overview when it carries it.
  function unitShort(unit = curUnit()) {
    const item = unit === "chaos" ? CHAOS : UNITS[unit].item;
    const known = item && overview && overview.items.find((i) => i.item === item);
    return (known && known.short) || UNITS[unit].short;
  }
  const utc = (t) => new Date(t * 1000).toISOString().slice(0, 16).replace("T", " ") + " UTC";
  const stat = (k, v, cls) =>
    el("div", {}, el("span", { class: "k", text: k }), el("span", { class: "v " + (cls || ""), text: v }));
  const invert = (x) => (x != null && x > 0 ? 1 / x : null);
  const meanOf = (pair) => (pair && pair.length === 2 ? (pair[0] + pair[1]) / 2 : null);

  function fmtAge(ms) {
    if (ms == null) return "";
    const s = Math.max(0, Math.round(ms / 1000));
    if (s < 60) return s + "s";
    const m = Math.floor(s / 60);
    if (m < 60) return m + "m";
    const h = Math.floor(m / 60);
    if (h < 48) return h + "h";
    return Math.floor(h / 24) + "d";
  }
  function fmtAgo(ms) {
    const min = Math.floor(ms / 60000);
    if (min < 1) return "under a minute ago";
    if (min < 120) return min + " min ago";
    const h = Math.floor(min / 60);
    if (h < 48) return h + " h ago";
    return Math.floor(h / 24) + " d ago";
  }

  /// A point's exchange rate: what actually traded (volume-weighted), else the
  /// band midpoint. The midpoint of whole-number ratios is off by a whole step
  /// for cheap currencies: an Exalted Orb's chaos band 1:16 to 1:9 has a
  /// midpoint 25% above what traded.
  const rateOf = (p) => (p.vwap != null ? p.vwap : p.chaos);

  /// The display currency's chaos price in the current overview, or null.
  function unitChaos() {
    const target = UNITS[curUnit()].item;
    const d = target && overview && overview.items.find((i) => i.item === target);
    return d ? rateOf(d) : null;
  }
  /// An overview item's price in the display currency; the currency itself is 1.
  function priceOf(it) {
    return it.item === UNITS[curUnit()].item ? 1 : inUnit(it.chaos);
  }
  function inUnit(chaos) {
    if (chaos == null) return null;
    if (curUnit() === "chaos") return chaos;
    const d = unitChaos();
    return d ? chaos / d : null;
  }

  // ---- data ----------------------------------------------------------------

  async function getOverview(realm, league) {
    const key = realm.id + "|" + (league || "");
    const hit = overviews.get(key);
    if (hit && Date.now() - hit.at < OVERVIEW_TTL_MS) return hit.body;
    const body = await api(realm, "/overview", { league });
    const entry = { at: Date.now(), body };
    overviews.set(key, entry);
    overviews.set(realm.id + "|" + body.league, entry);
    return body;
  }

  async function getMarkets(realm, league) {
    const key = realm.id + "|" + (league || "");
    const hit = marketLists.get(key);
    if (hit && Date.now() - hit.at < MARKETS_TTL_MS) return hit.body;
    const body = await api(realm, "/markets", { league });
    const entry = { at: Date.now(), body };
    marketLists.set(key, entry);
    marketLists.set(realm.id + "|" + body.league, entry);
    return body;
  }

  // ---- routing -------------------------------------------------------------

  function clearPairTimer() {
    if (pairTimer) {
      clearInterval(pairTimer);
      pairTimer = null;
    }
  }

  async function route() {
    const mine = ++seq;
    clearPairTimer();
    const h = parseHash();
    state.realm = h.realm;
    state.page =
      h.kind === "m" ? "markets" : h.kind === "p" ? "pair" : h.kind === "i" ? "item" : "items";
    renderUnits();
    $("units").hidden = state.page === "markets" || state.page === "pair";
    try {
      if (!leaguesByRealm[h.realm.id]) {
        leaguesByRealm[h.realm.id] = await api(h.realm, "/leagues");
      }
      if (state.page === "markets" || state.page === "pair") {
        const ml = await getMarkets(h.realm, h.league);
        if (mine !== seq) return;
        state.markets = ml;
        state.league = ml.league;
        state.pair =
          state.page === "pair" && h.value && h.value2 && h.value !== h.value2
            ? { base: h.value, quote: h.value2 }
            : null;
        if (!h.league) {
          history.replaceState(null, "", href(h.realm, ml.league, "m"));
        }
        renderRealms();
        renderLeagues();
        renderTabs();
        $("asof").textContent = "Newest hour: " + utc(ml.newest_hour);
        $("apihint").textContent = `${h.realm.api}/markets?league=${encodeURIComponent(ml.league)}`;
        state.marketFilter =
          state.page === "markets" && h.value && MARKET_FILTERS.some((f) => f.id === h.value)
            ? h.value
            : "All";
        renderMarketFilters();
        if (state.page === "markets") {
          showMarkets();
        } else {
          await showPair(mine, h.realm, ml.league, h.value, h.value2);
        }
        return;
      }
      const ov = await getOverview(h.realm, h.league);
      if (mine !== seq) return;
      overview = ov;
      state.league = ov.league;
      state.pair = null;
      if (!h.league) history.replaceState(null, "", href(h.realm, ov.league));
      state.item = h.kind === "i" ? h.value : null;
      state.category = h.kind === "c" && h.value ? h.value : state.item ? categoryOf(state.item) : "All";
      renderRealms();
      renderLeagues();
      renderTabs();
      renderCategories();
      $("asof").textContent = "Newest hour: " + utc(ov.newest_hour);
      $("apihint").textContent = `${h.realm.api}/overview?league=${encodeURIComponent(ov.league)}`;
      if (state.item) await showItem(mine);
      else showList();
    } catch (e) {
      if (mine !== seq) return;
      showError(e);
    }
  }

  function showError(e) {
    destroyChart();
    pairData = null;
    $("main").replaceChildren(
      el("p", { class: "status error", text: "Could not load: " + e.message }),
      el("p", {}, el("a", { href: href(state.realm), text: "Back to " + state.realm.label })),
    );
  }

  // ---- header and sidebar --------------------------------------------------

  function renderRealms() {
    const marketTab = state.page === "markets" || state.page === "pair";
    $("realms").replaceChildren(...REALMS.map((r) => {
      const league = r === state.realm ? state.league : null;
      const h = marketTab ? href(r, league, "m") : href(r, league);
      return el("a", { href: h, class: r === state.realm ? "on" : null, text: r.label });
    }));
  }

  function renderTabs() {
    const marketTab = state.page === "markets" || state.page === "pair";
    $("tabs").replaceChildren(
      el("a", { href: href(state.realm, state.league), class: marketTab ? null : "on", text: "Items" }),
      el("a", { href: href(state.realm, state.league, "m"), class: marketTab ? "on" : null, text: "Markets" }),
    );
  }

  function renderUnits() {
    $("units").replaceChildren(...state.realm.units.map((u) =>
      el("button", {
        type: "button",
        class: curUnit() === u ? "on" : null,
        text: UNITS[u].label,
        onclick: () => {
          state.unit = u;
          localStorage.setItem("unit", u);
          route();
        },
      })));
  }

  function renderLeagues() {
    const sel = $("league");
    const list = (leaguesByRealm[state.realm.id] || { leagues: [] }).leagues.map((l) => l.league);
    if (!list.includes(state.league)) list.unshift(state.league);
    sel.replaceChildren(...list.map((l) =>
      el("option", { value: l, selected: l === state.league ? "" : null, text: l })));
    sel.onchange = () => {
      const v = sel.value;
      if (state.page === "pair" && state.pair) {
        location.hash = href(state.realm, v, "p", state.pair.base, state.pair.quote);
      } else if (state.page === "markets") {
        location.hash = href(state.realm, v, "m", state.marketFilter === "All" ? null : state.marketFilter);
      } else {
        location.hash = href(state.realm, v);
      }
    };
  }

  function renderCategories() {
    const counts = new Map();
    for (const it of overview.items) {
      const c = categoryOf(it.item);
      counts.set(c, (counts.get(c) || 0) + 1);
    }
    const cats = [["All", overview.items.length], ...[...counts].sort((a, b) => b[1] - a[1])];
    $("categories").replaceChildren(...cats.map(([c, n]) =>
      el("li", {}, el("a", {
        href: href(state.realm, state.league, "c", c),
        class: c === state.category ? "on" : null,
      }, el("span", { text: categoryLabel(c) }), el("span", { class: "n", text: String(n) })))));
  }

  function renderMarketFilters() {
    const rows = state.markets.markets;
    const count = (f) => {
      if (f.id === "All") return rows.length;
      if (f.id === "Book") return rows.filter((r) => r.book != null).length;
      return rows.filter((r) => r.quote === f.quote).length;
    };
    const activeQuote = state.pair ? state.pair.quote : null;
    $("categories").replaceChildren(...MARKET_FILTERS.map((f) => {
      const onPair = state.page === "pair" && f.quote && f.quote === activeQuote;
      return el("li", {}, el("a", {
        href: href(state.realm, state.league, "m", f.id === "All" ? null : f.id),
        class: state.page === "markets" && f.id === state.marketFilter ? "on" : onPair ? "on" : null,
      }, el("span", { text: f.label }), el("span", { class: "n", text: String(count(f)) })));
    }));
  }

  // ---- item table ----------------------------------------------------------

  const COLUMNS = [
    { key: "name", label: "Item" },
    { key: "price", label: "Price" },
    { key: "change_24h", label: "24h" },
    { key: "change_7d", label: "7d" },
    { key: null, label: "Last 7 days", cls: "hide-sm" },
    { key: "volume_24h", label: "Volume 24h", cls: "hide-sm" },
    {
      key: "gold_fee",
      label: "Gold fee",
      cls: "hide-sm",
      fees: true,
      title: "Gold the exchange charges per unit you buy (poe2db's table; GGG's feed does not carry it). Below: the gold per 1 unit of value bought.",
    },
    { key: "traded", label: "Traded 24h", title: "Volume × price: what the default order sorts by" },
  ];

  function showList() {
    destroyChart();
    pairData = null;
    const q = state.query;
    const rows = overview.items
      .filter((it) => state.category === "All" || categoryOf(it.item) === state.category)
      .filter((it) => !q || [it.item, it.name, it.short].filter(Boolean).some((s) => s.toLowerCase().includes(q)))
      .map((it) => ({
        ...it,
        name: niceName(it.item, it.name),
        price: priceOf(it),
        traded: priceOf(it) == null ? null : priceOf(it) * it.volume_24h,
      }));
    // Only PoE2's fees are known; PoE1 hides the column.
    const hasFees = overview.items.some((it) => it.gold_fee != null);
    const columns = COLUMNS.filter((c) => hasFees || !c.fees);
    const { key, dir } = state.sort;
    rows.sort((a, b) => {
      const x = a[key], y = b[key];
      if (x == null && y == null) return 0;
      if (x == null) return 1;
      if (y == null) return -1;
      return (typeof x === "string" ? x.localeCompare(y) : x - y) * dir;
    });

    const head = el("tr", {}, ...columns.map((c) => el("th", {
      class: [c.cls, c.key && c.key === key ? "sorted" : null].filter(Boolean).join(" ") || null,
      title: c.title || null,
      text: c.label + (c.key === key ? (dir > 0 ? " ▲" : " ▼") : ""),
      onclick: c.key ? () => {
        state.sort = { key: c.key, dir: state.sort.key === c.key ? -state.sort.dir : c.key === "name" ? 1 : -1 };
        showList();
      } : null,
    })));

    const body = el("tbody");
    for (const r of rows) {
      const stale = r.hour < overview.newest_hour
        ? el("span", { class: "stale", text: `${Math.round((overview.newest_hour - r.hour) / 3600)}h old` })
        : null;
      const tr = el("tr", { onclick: () => { location.hash = href(state.realm, state.league, "i", r.item); } },
        el("td", {},
          el("a", { class: "name", href: href(state.realm, state.league, "i", r.item), text: r.name }), stale,
          el("span", { class: "path", text: r.item })),
        el("td", {}, fmtPrice(r.price) + unitSuffix(),
          el("span", { class: "ratio", title: "items : currency", text: fmtRatio(r.price) })),
        el("td", { class: trend(r.change_24h), text: fmtPct(r.change_24h) }),
        el("td", { class: trend(r.change_7d), text: fmtPct(r.change_7d) }),
        el("td", { class: "hide-sm" }, spark(r.spark, trend(r.change_7d))),
        el("td", { class: "hide-sm", text: fmtInt(r.volume_24h) }),
        hasFees
          ? el("td", { class: "hide-sm" }, fmtGold(r.gold_fee),
            el("span", { class: "ratio", text: fmtGoldPerValue(r.gold_fee, r.price) }))
          : null,
        el("td", { text: fmtPrice(r.traded) + unitSuffix() }),
      );
      body.append(tr);
    }

    const note = curUnit() !== "chaos" && unitChaos() == null
      ? el("p", { class: "status error", text: `No ${UNITS[curUnit()].orb} price in this league, so prices cannot be shown in it.` })
      : null;
    $("main").replaceChildren(...[
      note,
      el("p", { class: "status", text: `${rows.length} items in ${state.league} · ${categoryLabel(state.category)}` }),
      el("table", { class: "items" }, el("thead", {}, head), body),
    ].filter(Boolean));
  }

  function spark(values, cls) {
    const svg = document.createElementNS(SVGNS, "svg");
    svg.setAttribute("viewBox", "0 0 120 28");
    svg.setAttribute("preserveAspectRatio", "none");
    svg.setAttribute("class", "spark " + cls);
    const nums = values.filter((v) => v != null);
    if (nums.length < 2) return svg;
    const lo = Math.min(...nums);
    const span = Math.max(...nums) - lo || 1;
    const step = 120 / (values.length - 1);
    let pts = [];
    const flush = () => {
      if (pts.length > 1) {
        const line = document.createElementNS(SVGNS, "polyline");
        line.setAttribute("points", pts.join(" "));
        svg.append(line);
      }
      pts = [];
    };
    values.forEach((v, i) => {
      if (v == null) return flush();
      pts.push(`${(i * step).toFixed(1)},${(26 - ((v - lo) / span) * 24).toFixed(1)}`);
    });
    flush();
    return svg;
  }

  // ---- item page -----------------------------------------------------------

  function marketLinks(item) {
    const links = state.realm.units
      .map((u) => ({ u, id: u === "chaos" ? CHAOS : UNITS[u].item }))
      .filter((x) => x.id !== item);
    if (!links.length) return null;
    return el("div", { class: "marketlinks" },
      "Markets: ",
      ...links.flatMap((x, i) => [
        i ? " · " : null,
        el("a", { href: href(state.realm, state.league, "p", item, x.id), text: `vs ${UNITS[x.u].orb}` }),
      ]).filter(Boolean));
  }

  async function showItem(mine) {
    destroyChart();
    pairData = null;
    const item = state.item;
    const it = overview.items.find((x) => x.item === item);
    const title = el("h1", { class: "item", text: niceName(item, it && it.name) });
    const chartBox = el("div", { class: "chart" }, el("p", { class: "status", text: "Loading chart…" }));
    const ranges = el("div", { class: "ranges" }, ...RANGES.map((r) => el("button", {
      type: "button",
      class: r === state.range ? "on" : null,
      text: r,
      onclick: () => { state.range = r; localStorage.setItem("range", r); route(); },
    })));
    const logBox = el("input", { type: "checkbox", checked: state.log ? "" : null });
    logBox.addEventListener("change", () => {
      state.log = logBox.checked;
      localStorage.setItem("log", state.log ? "1" : "0");
      route();
    });
    const compareBox = el("input", { type: "checkbox", checked: state.compare ? "" : null });
    compareBox.addEventListener("change", () => {
      state.compare = compareBox.checked;
      localStorage.setItem("compare", state.compare ? "1" : "0");
      route();
    });
    const note = el("p", { class: "note" });

    $("main").replaceChildren(
      el("div", { class: "crumbs" },
        el("a", { href: href(state.realm, state.league), text: `${state.realm.label} · ${state.league}` }),
        " / ",
        el("a", { href: href(state.realm, state.league, "c", categoryOf(item)), text: categoryLabel(categoryOf(item)) })),
      title,
      el("div", { class: "fullpath" }, el("code", { text: item })),
      marketLinks(item),
      el("div", { class: "stats" },
        stat("Price", it ? fmtPrice(priceOf(it)) + unitSuffix() : "—"),
        stat("Ratio (item : currency)", it ? fmtRatio(priceOf(it)) : "—"),
        stat("Low – high", it ? `${fmtPrice(inUnit(it.low))} – ${fmtPrice(inUnit(it.high))}` : "—"),
        stat("24h", fmtPct(it && it.change_24h), trend(it && it.change_24h)),
        stat("7d", fmtPct(it && it.change_7d), trend(it && it.change_7d)),
        stat("Volume 24h", fmtInt(it && it.volume_24h)),
        it && it.gold_fee != null
          ? stat("Gold fee to buy", [fmtGold(it.gold_fee) + " each", fmtGoldPerValue(it.gold_fee, priceOf(it))].filter(Boolean).join(" · "))
          : null,
        stat("Last traded", it ? utc(it.hour) : "not in the last 7 days")),
      el("div", { class: "controls" }, ranges,
        el("label", { class: "field" }, logBox, "Log scale"),
        el("label", { class: "field", title: "Overlay the item's price in each market it trades in, converted with each hour's rates" }, compareBox, "Compare markets")),
      chartBox,
      note,
    );

    const unit = curUnit();
    const markets = state.compare
      ? state.realm.units.filter((q) => q !== "chaos" && UNITS[q].item !== item)
      : [];
    // The server joins every series hour by hour: each converted price uses
    // the rates of the hour it traded in, and an hour missing one is dropped.
    const params = { league: state.league, item, range: state.range };
    if (unit !== "chaos") params.unit = UNITS[unit].item;
    if (markets.length) params.markets = markets.map((q) => UNITS[q].item).join(",");
    const hist = await api(state.realm, "/history", params);
    if (mine !== seq) return;
    if (hist.item_name) title.textContent = hist.item_name;
    drawChart(chartBox, hist, markets);

    const empty = markets.filter((q, i) => !hist.points.some((p) => p.markets && p.markets[i])).map((q) => UNITS[q].label);
    note.textContent = (hist.bucket === "day"
      ? "Daily medians of the hourly low, mid and high; volume is the day's total."
      : "Hourly low–high band and midpoint; bars are volume traded.")
      + (unit !== "chaos" ? ` ${UNITS[unit].label} prices divide each hour by the ${UNITS[unit].orb}'s traded chaos rate in that same hour.` : "")
      + (markets.length
        ? " Compare: each hour, the item's traded rate in each market times that market currency's traded chaos rate in the same hour;"
          + (hist.bucket === "day" ? " each day weights its joined hours by volume;" : "")
          + " the band is still the chaos market's low–high, and the hover shows each market against the chaos one."
          + (empty.length ? ` No ${empty.join(" or ")} market for this item in this range.` : "")
        : "");
  }

  /// `hist` comes from `/history`, already in the display unit; `markets` are
  /// the quote currencies its points' `markets` entries follow.
  function drawChart(box, hist, markets) {
    destroyChart();
    const pts = hist.points;
    if (!pts.length) {
      box.replaceChildren(el("p", { class: "status", text: "No trades in this range." }));
      return;
    }
    const unit = curUnit();
    const extra = markets.map((quote) => ({ quote }));
    // Comparing markets compares what traded in each: their weighted rates.
    const weighted = extra.length > 0;
    const xs = [], hi = [], mid = [], lo = [], vol = [];
    const lines = extra.map(() => []);
    for (const p of pts) {
      xs.push(p.hour);
      hi.push(p.high);
      mid.push(weighted ? rateOf(p) : p.chaos);
      lo.push(p.low);
      let v = p.volume;
      extra.forEach((o, i) => {
        const m = p.markets && p.markets[i];
        lines[i].push(m ? m.price : null);
        if (m) v += m.volume;
      });
      vol.push(v);
    }
    const unitName = unitShort(unit);
    const price = (u, v) => (v == null ? "—" : fmtPrice(v));
    // An overlay's hover value with its gap to the chaos market at that point.
    const versus = (u, v, si, idx) => {
      if (v == null) return "—";
      const base = idx == null ? null : mid[idx];
      return base ? `${fmtPrice(v)} (${fmtPct(v / base - 1)})` : fmtPrice(v);
    };
    const opts = {
      width: chartWidth(box),
      height: 420,
      scales: {
        x: { time: true },
        y: { distr: state.log ? 3 : 1 },
        vol: { range: (u, min, max) => [0, (max || 1) * 4] },
      },
      series: [
        { label: hist.bucket === "day" ? "Day (UTC)" : "Hour (UTC)" },
        { label: "High", stroke: "rgba(224,176,64,0.45)", width: 1, value: price },
        {
          label: weighted ? `Chaos market (${unitName})` : `Mid (${unitName})`,
          stroke: MARKET_COLOURS.chaos,
          width: 2,
          spanGaps: weighted,
          value: (u, v) => (v == null ? "—" : `${fmtPrice(v)} (${fmtRatio(v)})`),
        },
        { label: "Low", stroke: "rgba(224,176,64,0.45)", width: 1, value: price },
        ...extra.map((o) => ({
          label: `${UNITS[o.quote].label} market`,
          stroke: MARKET_COLOURS[o.quote],
          width: 2,
          spanGaps: true,
          value: versus,
        })),
        {
          label: weighted ? "Volume (all markets)" : "Volume",
          scale: "vol",
          stroke: "rgba(110,150,210,0.7)",
          fill: "rgba(110,150,210,0.3)",
          paths: uPlot.paths.bars({ size: [0.7, 24] }),
          points: { show: false },
          value: (u, v) => fmtInt(v),
        },
      ],
      bands: [{ series: [1, 3], fill: "rgba(224,176,64,0.12)" }],
      axes: [
        { stroke: "#8a919c", grid: { stroke: "#2a2f38" }, ticks: { stroke: "#2a2f38" } },
        { stroke: "#8a919c", grid: { stroke: "#2a2f38" }, ticks: { stroke: "#2a2f38" }, size: 70, values: (u, vals) => vals.map((v) => fmtPrice(v)) },
        { scale: "vol", side: 1, stroke: "#5a6a80", grid: { show: false }, size: 80, values: (u, vals) => vals.map((v) => fmtInt(v)) },
      ],
      tzDate: (ts) => uPlot.tzDate(new Date(ts * 1000), "Etc/UTC"),
      legend: { live: true },
    };
    box.replaceChildren();
    chart = new uPlot(opts, [xs, hi, mid, lo, ...lines, vol], box);
  }

  /// The chart box's content width: its padding is 8px a side.
  const chartWidth = (box) => Math.max(300, box.clientWidth - 16);

  function destroyChart() {
    if (chart) {
      chart.destroy();
      chart = null;
    }
  }

  // ---- market list ---------------------------------------------------------

  const filterLabel = (id) => (MARKET_FILTERS.find((f) => f.id === id) || { label: "All" }).label;

  function rowMatchesFilter(r, filter) {
    if (filter === "All") return true;
    if (filter === "Book") return r.book != null;
    const f = MARKET_FILTERS.find((x) => x.id === filter);
    return !!f && !!f.quote && r.quote === f.quote;
  }

  function showMarkets() {
    destroyChart();
    pairData = null;
    const ml = state.markets;
    const q = state.query;
    // A different league, filter or search starts at the first batch again.
    const viewKey = `${state.league}|${state.marketFilter}|${q}`;
    if (state.marketKey !== viewKey) {
      state.marketKey = viewKey;
      state.marketLimit = MARKET_PAGE;
    }
    const rows = ml.markets
      .filter((r) => rowMatchesFilter(r, state.marketFilter))
      .filter((r) => !q || [r.base, r.quote, r.base_name, r.quote_name, r.base_short, r.quote_short, nameOf(r.base), nameOf(r.quote)]
        .filter(Boolean).some((s) => s.toLowerCase().includes(q)))
      .map((r) => ({
        ...r,
        name: `${niceName(r.base, r.base_name)} / ${niceName(r.quote, r.quote_name)}`,
        stockMean: meanOf(r.stock),
        stockQuoteMean: meanOf(r.stock_quote),
        bookAge: r.book ? Date.now() - r.book.captured_at_ms : null,
      }));
    const { key, dir } = state.marketSort;
    rows.sort((a, b) => {
      const x = a[key], y = b[key];
      if (x == null && y == null) return 0;
      if (x == null) return 1;
      if (y == null) return -1;
      return (typeof x === "string" ? x.localeCompare(y) : x - y) * dir;
    });

    const head = el("tr", {}, ...MARKET_COLUMNS.map((c) => el("th", {
      class: c.key === key ? "sorted" : null,
      title: c.title || null,
      text: c.label + (c.key === key ? (dir > 0 ? " ▲" : " ▼") : ""),
      onclick: () => {
        state.marketSort = {
          key: c.key,
          dir: state.marketSort.key === c.key ? -state.marketSort.dir : c.key === "name" ? 1 : -1,
        };
        showMarkets();
      },
    })));

    const body = el("tbody");
    for (const r of rows.slice(0, state.marketLimit)) {
      const go = href(state.realm, state.league, "p", r.base, r.quote);
      const tr = el("tr", { onclick: () => { location.hash = go; } },
        el("td", {},
          el("a", { class: "name", href: go, title: `${r.base} / ${r.quote}`, text: r.name })),
        el("td", {}, fmtPrice(r.price), el("span", { class: "ratio", text: niceName(r.quote, r.quote_name) })),
        el("td", { class: trend(r.change_24h), text: fmtPct(r.change_24h) }),
        el("td", { text: fmtInt(r.volume_24h) }),
        el("td", { text: fmtPrice(r.value_24h) }),
        el("td", { text: fmtInt(r.stockMean) }),
        el("td", { text: fmtInt(r.stockQuoteMean) }),
        el("td", { text: fmtImbalance(r.imbalance) }),
        el("td", {}, ...(r.book
          ? [el("span", { text: `${fmtPrice(r.book.best_bid)} / ${fmtPrice(r.book.best_ask)}` }),
            el("span", { class: "ratio", text: fmtAge(r.bookAge) })]
          : ["—"])),
      );
      body.append(tr);
    }

    const shown = Math.min(state.marketLimit, rows.length);
    const status = shown < rows.length
      ? `${shown} of ${rows.length} markets`
      : `${rows.length} markets in ${state.league} · ${filterLabel(state.marketFilter)}`;
    const more = shown < rows.length
      ? el("p", { class: "more" },
          el("button", {
            type: "button",
            text: `Show ${Math.min(MARKET_PAGE, rows.length - shown)} more`,
            onclick: () => { state.marketLimit = shown + MARKET_PAGE; showMarkets(); },
          }),
          el("button", {
            type: "button",
            text: `Show all ${rows.length}`,
            onclick: () => { state.marketLimit = rows.length; showMarkets(); },
          }))
      : null;
    $("main").replaceChildren(...[
      el("p", { class: "status", text: status }),
      el("div", { class: "tablewrap" }, el("table", { class: "items" }, el("thead", {}, head), body)),
      more,
    ].filter(Boolean));
  }

  // ---- pair page -----------------------------------------------------------

  function pairStatsValues() {
    const { base, quote, market, bookResp } = pairData;
    const ml = pairData.markets;
    let found = null;
    if (ml) {
      let row = ml.markets.find((r) => r.base === base && r.quote === quote);
      if (row) found = { row, flipped: false };
      else {
        row = ml.markets.find((r) => r.base === quote && r.quote === base);
        if (row) found = { row, flipped: true };
      }
    }
    const r = found && found.row;
    const flipped = !!(found && found.flipped);
    let price = null, change = null, volBase = null, volQuote = null, imbalance = null;
    if (r) {
      if (!flipped) {
        price = r.price;
        change = r.change_24h;
        volBase = r.volume_24h;
        volQuote = r.volume_quote_24h;
        imbalance = r.imbalance;
      } else {
        price = invert(r.price);
        change = r.change_24h != null && r.change_24h > -1 ? 1 / (1 + r.change_24h) - 1 : null;
        volBase = r.volume_quote_24h;
        volQuote = r.volume_24h;
        imbalance = invert(r.imbalance);
      }
    }
    const book = bookResp.book;
    let bid = book ? book.best_bid : null;
    let ask = book ? book.best_ask : null;
    if (!book && r && r.book) {
      bid = invert(flipped ? r.book.best_ask : r.book.best_bid);
      ask = invert(flipped ? r.book.best_bid : r.book.best_ask);
    }
    let spread = null, spreadPct = null;
    if (bid != null && ask != null) {
      spread = ask - bid;
      const mid = (ask + bid) / 2;
      spreadPct = mid > 0 ? (spread / mid) * 100 : null;
    }
    return { market, base, quote, price, change, volBase, volQuote, imbalance, bid, ask, spread, spreadPct };
  }

  function renderPairStats() {
    if (!pairData || !pairData.statsBox) return;
    const v = pairStatsValues();
    const m = v.market;
    const q = niceName(v.quote, m.quote_name);
    const base = niceName(v.base, m.base_name);
    const goldText = () => {
      if (m.base_gold_fee == null && m.quote_gold_fee == null) return "—";
      const buy = m.base_gold_fee == null ? "—" : fmtGold(m.base_gold_fee);
      const sell = m.quote_gold_fee == null
        ? "—"
        : v.price == null
          ? `— × ${fmtInt(m.quote_gold_fee)} g`
          : `${fmtPrice(v.price)} × ${fmtInt(m.quote_gold_fee)} g = ${fmtGold(v.price * m.quote_gold_fee)}`;
      return `buy 1: ${buy} · sell 1: ${sell}`;
    };
    const spreadText = v.spread == null
      ? "—"
      : `${fmtPrice(v.spread)}${v.spreadPct == null ? "" : ` (${v.spreadPct.toFixed(2)}%)`}`;
    pairData.statsBox.replaceChildren(
      stat("Price", v.price == null ? "—" : `${fmtPrice(v.price)} ${q}`),
      stat("24h", fmtPct(v.change), trend(v.change)),
      stat("Volume 24h",
        v.volBase == null && v.volQuote == null
          ? "—"
          : `${fmtInt(v.volBase)} ${base} · ${fmtInt(v.volQuote)} ${q}`),
      stat("Imbalance", fmtImbalance(v.imbalance)),
      stat("Best bid / ask",
        v.bid == null && v.ask == null ? "—" : `${fmtPrice(v.bid)} / ${fmtPrice(v.ask)}`),
      stat("Spread", spreadText),
      stat("Gold", goldText()),
    );
  }

  function bookRow(side, l, maxTotal) {
    const isAsk = side === "ask";
    const total = isAsk ? l.stock * l.price : l.stock;
    const size = isAsk ? l.stock : l.price > 0 ? l.stock / l.price : null;
    const priceText = l.beyond
      ? isAsk ? `> ${fmtPrice(l.price)}` : `< ${fmtPrice(l.price)}`
      : fmtPrice(l.price);
    const bar = el("span", { class: "bar" });
    if (!l.beyond && maxTotal > 0) {
      bar.style.width = ((total / maxTotal) * 100).toFixed(1) + "%";
    }
    return el("div", { class: `lrow ${side}${l.beyond ? " beyond" : ""}` },
      bar,
      el("span", { text: priceText }),
      el("span", { class: isAsk ? null : "dim", text: fmtPrice(size) }),
      el("span", { class: isAsk ? "dim" : null, text: fmtPrice(total) }),
    );
  }

  function bookLadder() {
    const { bookResp } = pairData;
    const book = bookResp.book;
    if (!book) {
      return {
        node: el("p", { class: "status", text: "No captured book for this pair yet." }),
        dimmed: false,
      };
    }
    const ageMs = Math.max(0, Date.now() - book.captured_at_ms);
    const asks = book.asks || [];
    const bids = book.bids || [];
    const ask0 = asks.find((l) => l.row === 0);
    const bid0 = bids.find((l) => l.row === 0);
    let maxTotal = 0;
    for (const l of asks) if (!l.beyond) maxTotal = Math.max(maxTotal, l.stock * l.price);
    for (const l of bids) if (!l.beyond) maxTotal = Math.max(maxTotal, l.stock);

    const { baseName, quoteName } = pairData;
    const rows = [];
    rows.push(el("div", { class: "lrow head" },
      el("span", { text: "Price" }),
      el("span", { text: `Size (${baseName})` }),
      el("span", { text: `Total (${quoteName})` })));
    if (!ask0) rows.push(el("div", { class: "lmsg", text: book.asks_empty ? "no asks" : "best ask not read" }));
    for (const l of [...asks].reverse()) rows.push(bookRow("ask", l, maxTotal));
    let spread = "—";
    if (ask0 && bid0) {
      const diff = ask0.price - bid0.price;
      const mid = (ask0.price + bid0.price) / 2;
      spread = `Spread ${fmtPrice(diff)}${mid > 0 ? ` (${((diff / mid) * 100).toFixed(2)}%)` : ""}`;
    }
    rows.push(el("div", { class: "spread", text: spread }));
    if (!bid0) rows.push(el("div", { class: "lmsg", text: book.bids_empty ? "no bids" : "best bid not read" }));
    for (const l of bids) rows.push(bookRow("bid", l, maxTotal));

    const metaParts = [`captured ${fmtAgo(ageMs)}`];
    if (book.unparsed_rows > 0) metaParts.push(`${book.unparsed_rows} rows not read`);
    const table = el("div", { class: "ladder" }, ...rows);
    const meta = el("div", { class: "bookmeta", text: metaParts.join(" · ") });

    if (ageMs >= 2 * 3600 * 1000) {
      return {
        node: el("details", { class: "bookdetails" },
          el("summary", { text: "Last captured book" }),
          table,
          meta),
        dimmed: false,
      };
    }
    const dimmed = ageMs >= 2 * 60 * 1000;
    const warn = ageMs >= 15 * 60 * 1000 ? el("div", { class: "warn", text: "Old book" }) : null;
    return {
      node: el("div", {}, ...[warn, table, meta].filter(Boolean)),
      dimmed,
    };
  }

  function renderBookBox() {
    if (!pairData || !pairData.bookBox) return;
    const box = pairData.bookBox;
    const { node, dimmed } = bookLadder();
    box.className = "bookbox" + (dimmed ? " dimmed" : "");
    box.replaceChildren(node);
  }

  function chartNote() {
    const { market, bookResp, quote, chartTab, quoteName } = pairData;
    const q = quoteName;
    if (chartTab === "stock") {
      return `Value terms in ${q} per ${market.bucket === "day" ? "day" : "hour"}: value for sale = mean stock × price; value waiting to buy = mean quote stock.`
        + (market.bucket === "day" ? " Days are medians of the hourly values." : "");
    }
    if (chartTab === "depth") {
      const bk = bookResp.book;
      if (!bk) return "No captured book for this pair yet.";
      const beyond = (levels, side) => levels.filter((l) => l.beyond).map((l) => {
        const value = side === "asks" ? l.stock * l.price : l.stock;
        return `${side} beyond ${fmtPrice(l.price)}: ${fmtPrice(value)} ${q}`;
      });
      const parts = [`Cumulative value in ${q} from the listed levels.`];
      const notes = [...beyond(bk.asks || [], "asks"), ...beyond(bk.bids || [], "bids")];
      if (notes.length) parts.push(`Beyond rows not drawn: ${notes.join("; ")}.`);
      return parts.join(" ");
    }
    const tops = market.book_tops || [];
    return (market.bucket === "day"
      ? "Daily medians of the hourly low, price and high; volume is the day's total."
      : "Hourly low–high band and traded price; bars are base volume.")
      + (tops.length ? " Captured best bid and ask are points at their capture time." : "");
  }

  function drawPriceChart(box, market, quote) {
    destroyChart();
    const pts = market.points;
    if (!pts.length) {
      box.replaceChildren(el("p", { class: "status", text: "No trades in this range." }));
      return;
    }
    const xs = [], hi = [], mid = [], lo = [], vol = [];
    for (const p of pts) {
      xs.push(p.hour);
      hi.push(p.high);
      mid.push(p.price);
      lo.push(p.low);
      vol.push(p.volume);
    }
    const tops = market.book_tops || [];
    const nulls = (arr) => arr.map(() => null);
    let data;
    if (tops.length) {
      // uPlot.join merges the hourly rows (whole seconds) and the captures
      // (fractional seconds) on a sorted union x.
      const hourly = [xs, hi, mid, lo, vol, nulls(xs), nulls(xs)];
      const bxs = tops.map((t) => t.captured_at_ms / 1000);
      const bookData = [
        bxs,
        nulls(bxs),
        nulls(bxs),
        nulls(bxs),
        nulls(bxs),
        tops.map((t) => t.best_bid),
        tops.map((t) => t.best_ask),
      ];
      data = uPlot.join([hourly, bookData]);
    } else {
      data = [xs, hi, mid, lo, vol, nulls(xs), nulls(xs)];
    }
    box.replaceChildren();
    chart = new uPlot({
      width: chartWidth(box),
      height: 420,
      scales: {
        x: { time: true },
        y: { distr: state.log ? 3 : 1 },
        vol: { range: (u, min, max) => [0, (max || 1) * 4] },
      },
      series: [
        { label: market.bucket === "day" ? "Day (UTC)" : "Hour (UTC)" },
        { label: "High", stroke: "rgba(224,176,64,0.45)", width: 1, spanGaps: true, value: (u, v) => fmtPrice(v) },
        {
          label: `Price (${niceName(quote, market.quote_name)})`,
          stroke: MARKET_COLOURS.chaos,
          width: 2,
          spanGaps: true,
          value: (u, v) => (v == null ? "—" : `${fmtPrice(v)} (${fmtRatio(v, ` ${shortName(quote, market.quote_short)}`)})`),
        },
        { label: "Low", stroke: "rgba(224,176,64,0.45)", width: 1, spanGaps: true, value: (u, v) => fmtPrice(v) },
        {
          label: "Volume",
          scale: "vol",
          stroke: "rgba(110,150,210,0.7)",
          fill: "rgba(110,150,210,0.3)",
          paths: uPlot.paths.bars({ size: [0.7, 24] }),
          points: { show: false },
          value: (u, v) => fmtInt(v),
        },
        {
          label: "Captured bid",
          stroke: "#4caf6a",
          width: 0,
          points: { show: true, size: 6 },
          spanGaps: false,
          value: (u, v) => fmtPrice(v),
        },
        {
          label: "Captured ask",
          stroke: "#e05050",
          width: 0,
          points: { show: true, size: 6 },
          spanGaps: false,
          value: (u, v) => fmtPrice(v),
        },
      ],
      bands: [{ series: [1, 3], fill: "rgba(224,176,64,0.12)" }],
      axes: [
        { stroke: "#8a919c", grid: { stroke: "#2a2f38" }, ticks: { stroke: "#2a2f38" } },
        { stroke: "#8a919c", grid: { stroke: "#2a2f38" }, ticks: { stroke: "#2a2f38" }, size: 70, values: (u, vals) => vals.map((v) => fmtPrice(v)) },
        { scale: "vol", side: 1, stroke: "#5a6a80", grid: { show: false }, size: 80, values: (u, vals) => vals.map((v) => fmtInt(v)) },
      ],
      tzDate: (ts) => uPlot.tzDate(new Date(ts * 1000), "Etc/UTC"),
      legend: { live: true },
    }, data, box);
  }

  function drawStockChart(box, market, quote) {
    destroyChart();
    const pts = market.points;
    if (!pts.length) {
      box.replaceChildren(el("p", { class: "status", text: "No trades in this range." }));
      return;
    }
    const xs = [], sale = [], wait = [];
    for (const p of pts) {
      xs.push(p.hour);
      const stock = meanOf(p.stock);
      const stockQuote = meanOf(p.stock_quote);
      sale.push(stock != null && p.price != null ? stock * p.price : null);
      wait.push(stockQuote);
    }
    box.replaceChildren();
    chart = new uPlot({
      width: chartWidth(box),
      height: 420,
      scales: { x: { time: true }, y: { distr: state.log ? 3 : 1 } },
      series: [
        { label: market.bucket === "day" ? "Day (UTC)" : "Hour (UTC)" },
        { label: `Value for sale (${niceName(quote, market.quote_name)})`, stroke: "#e05050", width: 2, value: (u, v) => fmtPrice(v) },
        { label: `Value waiting to buy (${niceName(quote, market.quote_name)})`, stroke: "#4caf6a", width: 2, value: (u, v) => fmtPrice(v) },
      ],
      axes: [
        { stroke: "#8a919c", grid: { stroke: "#2a2f38" }, ticks: { stroke: "#2a2f38" } },
        { stroke: "#8a919c", grid: { stroke: "#2a2f38" }, ticks: { stroke: "#2a2f38" }, size: 70, values: (u, vals) => vals.map((v) => fmtPrice(v)) },
      ],
      tzDate: (ts) => uPlot.tzDate(new Date(ts * 1000), "Etc/UTC"),
      legend: { live: true },
    }, [xs, sale, wait], box);
  }

  function drawDepthChart(box, book, base, quote) {
    destroyChart();
    const askMap = new Map();
    for (const l of (book && book.asks) || []) {
      if (l.beyond) continue;
      askMap.set(l.price, (askMap.get(l.price) || 0) + l.stock * l.price);
    }
    const bidMap = new Map();
    for (const l of (book && book.bids) || []) {
      if (l.beyond) continue;
      bidMap.set(l.price, (bidMap.get(l.price) || 0) + l.stock);
    }
    if (!askMap.size && !bidMap.size) {
      box.replaceChildren(el("p", {
        class: "status",
        text: book ? "No listed levels to draw." : "No captured book for this pair yet.",
      }));
      return;
    }
    // Equal prices are merged through the Maps above; x is every listed price
    // ascending, and each side's cumulative value at x (asks: levels at or
    // below x; bids: levels at or above x).
    const prices = [...new Set([...askMap.keys(), ...bidMap.keys()])].sort((a, b) => a - b);
    const cum = (map, asksSide) => prices.map((x) => {
      let v = 0, any = false;
      for (const [p, val] of map) {
        if (asksSide ? p <= x : p >= x) {
          v += val;
          any = true;
        }
      }
      return any ? v : null;
    });
    const { baseName, quoteName } = pairData;
    const series = [{ label: `Price (${quoteName} per ${baseName})`, value: (u, v) => fmtPrice(v) }];
    const data = [prices];
    if (askMap.size) {
      series.push({
        label: `Asks (${quoteName})`,
        stroke: "#e05050",
        width: 2,
        fill: "rgba(224,80,80,0.12)",
        paths: uPlot.paths.stepped({ align: 1 }),
        points: { show: false },
        value: (u, v) => fmtPrice(v),
      });
      data.push(cum(askMap, true));
    }
    if (bidMap.size) {
      series.push({
        label: `Bids (${quoteName})`,
        stroke: "#4caf6a",
        width: 2,
        fill: "rgba(76,175,106,0.12)",
        paths: uPlot.paths.stepped({ align: -1 }),
        points: { show: false },
        value: (u, v) => fmtPrice(v),
      });
      data.push(cum(bidMap, false));
    }
    box.replaceChildren();
    chart = new uPlot({
      width: chartWidth(box),
      height: 420,
      scales: { x: { time: false }, y: { distr: state.log ? 3 : 1 } },
      series,
      axes: [
        { stroke: "#8a919c", grid: { stroke: "#2a2f38" }, ticks: { stroke: "#2a2f38" }, size: 70, values: (u, vals) => vals.map((v) => fmtPrice(v)) },
        { stroke: "#8a919c", grid: { stroke: "#2a2f38" }, ticks: { stroke: "#2a2f38" }, size: 70, values: (u, vals) => vals.map((v) => fmtPrice(v)) },
      ],
      legend: { live: true },
    }, data, box);
  }

  function renderPairChartTabs() {
    if (!pairData) return;
    const tabs = [["price", "Price"], ["stock", "Stock"]];
    if (pairData.bookResp.book_delay_s != null) tabs.push(["depth", "Depth"]);
    pairData.tabsBox.replaceChildren(...tabs.map(([id, label]) => el("button", {
      type: "button",
      class: pairData.chartTab === id ? "on" : null,
      text: label,
      onclick: () => {
        pairData.chartTab = id;
        state.pairChart = id;
        renderPairChartTabs();
        renderPairChart();
      },
    })));
  }

  function renderPairChart() {
    if (!pairData) return;
    const { chartBox, noteBox, market, bookResp, base, quote, chartTab } = pairData;
    if (chartTab === "stock") drawStockChart(chartBox, market, quote);
    else if (chartTab === "depth") drawDepthChart(chartBox, bookResp.book, base, quote);
    else drawPriceChart(chartBox, market, quote);
    noteBox.textContent = chartNote();
  }

  function schedulePairPoll(mine, realm, league, base, quote) {
    clearPairTimer();
    const delay = pairData.bookResp.book_delay_s;
    if (delay == null) return;
    const every = delay === 0 ? 10000 : 60000;
    pairTimer = setInterval(async () => {
      if (document.hidden || mine !== seq) return;
      try {
        const resp = await api(realm, "/book", { league, base, quote });
        if (mine !== seq || !pairData) return;
        pairData.bookResp = resp;
        renderBookBox();
        renderPairStats();
        if (pairData.chartTab === "depth") renderPairChart();
      } catch {
        // Keep the last book; the next tick tries again.
      }
    }, every);
  }

  async function showPair(mine, realm, league, base, quote) {
    destroyChart();
    if (!base || !quote || base === quote) {
      pairData = null;
      $("main").replaceChildren(
        el("p", { class: "status error", text: "Pick a pair from the markets list." }),
        el("p", {}, el("a", { href: href(realm, league, "m"), text: "Markets" })));
      return;
    }
    const [market, bookResp] = await Promise.all([
      api(realm, "/market", { league, base, quote, range: state.range }),
      api(realm, "/book", { league, base, quote }),
    ]);
    if (mine !== seq) return;
    const showBooks = bookResp.book_delay_s != null;
    if (!showBooks && state.pairChart === "depth") state.pairChart = "price";
    const baseName = niceName(base, market.base_name);
    const quoteName = niceName(quote, market.quote_name);
    pairData = {
      realm, league, base, quote,
      baseName,
      quoteName,
      markets: state.markets,
      market,
      bookResp,
      chartTab: state.pairChart,
    };
    const statsBox = el("div", { class: "stats" });
    const chartBox = el("div", { class: "chart" }, el("p", { class: "status", text: "Loading chart…" }));
    const noteBox = el("p", { class: "note" });
    const tabsBox = el("div", { class: "ranges charttabs" });
    const bookBox = el("div", { class: "bookbox" });
    pairData.statsBox = statsBox;
    pairData.chartBox = chartBox;
    pairData.noteBox = noteBox;
    pairData.tabsBox = tabsBox;
    pairData.bookBox = bookBox;

    const ranges = el("div", { class: "ranges" }, ...RANGES.map((r) => el("button", {
      type: "button",
      class: r === state.range ? "on" : null,
      text: r,
      onclick: () => { state.range = r; localStorage.setItem("range", r); route(); },
    })));

    const left = el("div", { class: "left" },
      el("div", { class: "controls" }, ranges, tabsBox),
      chartBox,
      noteBox);
    const right = showBooks ? el("div", { class: "right" }, bookBox) : null;
    $("main").replaceChildren(
      el("div", { class: "crumbs" },
        el("a", { href: href(realm, league, "m"), text: `${realm.label} · ${league} · Markets` })),
      el("h1", { class: "item" },
        `${baseName} / ${quoteName}`,
        " ",
        el("a", { class: "flip", href: href(realm, league, "p", quote, base), text: "Flip" })),
      el("div", { class: "fullpath" }, el("code", { text: `${base} / ${quote}` })),
      statsBox,
      el("div", { class: "pair" + (showBooks ? "" : " single") }, left, right),
    );
    renderPairStats();
    renderBookBox();
    renderPairChartTabs();
    renderPairChart();
    schedulePairPoll(mine, realm, league, base, quote);
  }

  // ---- wiring --------------------------------------------------------------

  $("search").addEventListener("input", (e) => {
    state.query = e.target.value.trim().toLowerCase();
    if (state.page === "pair") {
      if (state.query) location.hash = href(state.realm, state.league, "m");
      return;
    }
    if (state.page === "markets") {
      if (state.markets) showMarkets();
      return;
    }
    if (!overview) return;
    if (state.item) location.hash = href(state.realm, state.league, "c", "All");
    else showList();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "/" && document.activeElement !== $("search")) {
      e.preventDefault();
      $("search").focus();
    }
  });
  window.addEventListener("resize", () => {
    const box = chart && chart.root.parentElement;
    if (box) chart.setSize({ width: chartWidth(box), height: 420 });
  });
  window.addEventListener("hashchange", route);
  route();
})();
