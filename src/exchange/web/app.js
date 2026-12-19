"use strict";
// The charts page. Everything it shows comes from the same-origin /v1 API:
// /leagues for the league picker, /overview for the item table and
// /history for one item's chart. Item names are the raw game paths.
(() => {
  const REALMS = [
    { id: "poe2", label: "PoE2", api: "/v1/poe2" },
    { id: "poe1", label: "PoE1", api: "/v1" },
  ];
  const DIVINE = "Metadata/Items/Currency/CurrencyModValues";
  const PREFIX = "Metadata/Items/";
  const RANGES = ["24h", "7d", "30d", "all"];
  const OVERVIEW_TTL_MS = 5 * 60 * 1000;
  const SVGNS = "http://www.w3.org/2000/svg";
  const $ = (id) => document.getElementById(id);

  const state = {
    realm: REALMS[0],
    league: null,
    category: "All",
    item: null,
    query: "",
    unit: localStorage.getItem("unit") === "divine" ? "divine" : "chaos",
    range: RANGES.includes(localStorage.getItem("range")) ? localStorage.getItem("range") : "7d",
    log: localStorage.getItem("log") === "1",
    sort: { key: "traded", dir: -1 },
  };
  const leaguesByRealm = {};
  const overviews = new Map(); // "realm|league" -> { at, body }
  let overview = null;
  let chart = null;
  let seq = 0;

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

  function href(realm, league, kind, value) {
    let h = "#/" + realm.id;
    if (league) {
      h += "/" + encodeURIComponent(league);
      if (kind) h += "/" + kind + "/" + encodeURIComponent(value);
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
    };
  }

  const nameOf = (item) => item.split("/").pop();
  function categoryOf(item) {
    if (!item.startsWith(PREFIX)) return "Other";
    return item.slice(PREFIX.length).split("/")[0] || "Other";
  }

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
  function fmtRatio(x) {
    if (x == null || !isFinite(x) || x <= 0) return "—";
    return x < 1 ? `${fmtPrice(1 / x)} : 1${unitSuffix()}` : `1 : ${fmtPrice(x)}${unitSuffix()}`;
  }
  const fmtInt = (n) => (n == null ? "—" : Math.round(n).toLocaleString());
  function fmtPct(x) {
    if (x == null) return "—";
    return (x > 0 ? "+" : "") + (x * 100).toFixed(1) + "%";
  }
  const trend = (x) => (x == null || Math.abs(x) < 0.005 ? "flat" : x > 0 ? "up" : "down");
  const unitSuffix = () => (state.unit === "divine" ? " div" : " c");
  const utc = (t) => new Date(t * 1000).toISOString().slice(0, 16).replace("T", " ") + " UTC";

  /// The Divine Orb's chaos price in the current overview, or null.
  function divineChaos() {
    const d = overview && overview.items.find((i) => i.item === DIVINE);
    return d ? d.chaos : null;
  }
  function inUnit(chaos) {
    if (chaos == null) return null;
    if (state.unit !== "divine") return chaos;
    const d = divineChaos();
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

  // ---- routing -------------------------------------------------------------

  async function route() {
    const mine = ++seq;
    const h = parseHash();
    state.realm = h.realm;
    renderRealms();
    renderUnits();
    try {
      if (!leaguesByRealm[h.realm.id]) {
        leaguesByRealm[h.realm.id] = await api(h.realm, "/leagues");
      }
      const ov = await getOverview(h.realm, h.league);
      if (mine !== seq) return;
      overview = ov;
      state.league = ov.league;
      if (!h.league) history.replaceState(null, "", href(h.realm, ov.league));
      state.item = h.kind === "i" ? h.value : null;
      state.category = h.kind === "c" && h.value ? h.value : state.item ? categoryOf(state.item) : "All";
      renderLeagues();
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
    $("main").replaceChildren(
      el("p", { class: "status error", text: "Could not load: " + e.message }),
      el("p", {}, el("a", { href: href(state.realm), text: "Back to " + state.realm.label })),
    );
  }

  // ---- header and sidebar --------------------------------------------------

  function renderRealms() {
    $("realms").replaceChildren(...REALMS.map((r) =>
      el("a", { href: href(r), class: r === state.realm ? "on" : null, text: r.label })));
  }

  function renderUnits() {
    $("units").replaceChildren(...["chaos", "divine"].map((u) =>
      el("button", {
        type: "button",
        class: state.unit === u ? "on" : null,
        text: u === "chaos" ? "Chaos" : "Divine",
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
    sel.onchange = () => { location.hash = href(state.realm, sel.value); };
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
      }, el("span", { text: c }), el("span", { class: "n", text: String(n) })))));
  }

  // ---- item table ----------------------------------------------------------

  const COLUMNS = [
    { key: "name", label: "Item" },
    { key: "price", label: "Price" },
    { key: "change_24h", label: "24h" },
    { key: "change_7d", label: "7d" },
    { key: null, label: "Last 7 days", cls: "hide-sm" },
    { key: "volume_24h", label: "Volume 24h", cls: "hide-sm" },
    { key: "traded", label: "Traded 24h", title: "Volume × price: what the default order sorts by" },
  ];

  function showList() {
    destroyChart();
    const q = state.query;
    const rows = overview.items
      .filter((it) => state.category === "All" || categoryOf(it.item) === state.category)
      .filter((it) => !q || it.item.toLowerCase().includes(q))
      .map((it) => ({
        ...it,
        name: nameOf(it.item),
        price: inUnit(it.chaos),
        traded: inUnit(it.chaos * it.volume_24h),
      }));
    const { key, dir } = state.sort;
    rows.sort((a, b) => {
      const x = a[key], y = b[key];
      if (x == null && y == null) return 0;
      if (x == null) return 1;
      if (y == null) return -1;
      return (typeof x === "string" ? x.localeCompare(y) : x - y) * dir;
    });

    const head = el("tr", {}, ...COLUMNS.map((c) => el("th", {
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
        el("td", { text: fmtPrice(r.traded) + unitSuffix() }),
      );
      body.append(tr);
    }

    const note = state.unit === "divine" && divineChaos() == null
      ? el("p", { class: "status error", text: "No Divine Orb price in this league, so prices cannot be shown in divines." })
      : null;
    $("main").replaceChildren(...[
      note,
      el("p", { class: "status", text: `${rows.length} items in ${state.league} · ${state.category}` }),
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

  async function showItem(mine) {
    destroyChart();
    const item = state.item;
    const it = overview.items.find((x) => x.item === item);
    const stat = (k, v, cls) => el("div", {}, el("span", { class: "k", text: k }), el("span", { class: "v " + (cls || ""), text: v }));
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
    const note = el("p", { class: "note" });

    $("main").replaceChildren(
      el("div", { class: "crumbs" },
        el("a", { href: href(state.realm, state.league), text: `${state.realm.label} · ${state.league}` }),
        " / ",
        el("a", { href: href(state.realm, state.league, "c", categoryOf(item)), text: categoryOf(item) })),
      el("h1", { class: "item", text: nameOf(item) }),
      el("div", { class: "fullpath" }, el("code", { text: item })),
      el("div", { class: "stats" },
        stat("Price", it ? fmtPrice(inUnit(it.chaos)) + unitSuffix() : "—"),
        stat("Ratio (item : currency)", it ? fmtRatio(inUnit(it.chaos)) : "—"),
        stat("Low – high", it ? `${fmtPrice(inUnit(it.low))} – ${fmtPrice(inUnit(it.high))}` : "—"),
        stat("24h", fmtPct(it && it.change_24h), trend(it && it.change_24h)),
        stat("7d", fmtPct(it && it.change_7d), trend(it && it.change_7d)),
        stat("Volume 24h", fmtInt(it && it.volume_24h)),
        stat("Last traded", it ? utc(it.hour) : "not in the last 7 days")),
      el("div", { class: "controls" }, ranges, el("label", { class: "field" }, logBox, "Log scale")),
      chartBox,
      note,
    );

    const needDivine = state.unit === "divine" && item !== DIVINE;
    const [hist, div] = await Promise.all([
      api(state.realm, "/history", { league: state.league, item, range: state.range }),
      needDivine ? api(state.realm, "/history", { league: state.league, item: DIVINE, range: state.range }) : null,
    ]);
    if (mine !== seq) return;
    drawChart(chartBox, hist, div, item);
    note.textContent = (hist.bucket === "day"
      ? "Daily medians of the hourly low, mid and high; volume is the day's total."
      : "Hourly low–high band and midpoint; bars are volume traded.")
      + (state.unit === "divine" ? " Divine prices use the Divine Orb's chaos price at each point." : "");
  }

  /// The Divine Orb's chaos price at or before `t`, from its own history.
  function divineAt(div) {
    if (!div || !div.points.length) return () => null;
    const pts = div.points;
    return (t) => {
      let lo = 0, hi = pts.length - 1, best = 0;
      while (lo <= hi) {
        const m = (lo + hi) >> 1;
        if (pts[m].hour <= t) { best = m; lo = m + 1; } else hi = m - 1;
      }
      return pts[best].chaos;
    };
  }

  function drawChart(box, hist, div, item) {
    destroyChart();
    const pts = hist.points;
    if (!pts.length) {
      box.replaceChildren(el("p", { class: "status", text: "No trades in this range." }));
      return;
    }
    const divine = item === DIVINE ? (() => null) : divineAt(div);
    const conv = (x, t) => {
      if (state.unit !== "divine") return x;
      if (item === DIVINE) return 1;
      const d = divine(t);
      return d ? x / d : null;
    };
    const xs = [], hi = [], mid = [], lo = [], vol = [];
    for (const p of pts) {
      xs.push(p.hour);
      hi.push(conv(p.high, p.hour));
      mid.push(conv(p.chaos, p.hour));
      lo.push(conv(p.low, p.hour));
      vol.push(p.volume);
    }
    const unit = state.unit === "divine" ? "div" : "chaos";
    const price = (u, v) => (v == null ? "—" : fmtPrice(v));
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
        { label: `Mid (${unit})`, stroke: "#e0b040", width: 2, value: (u, v) => (v == null ? "—" : `${fmtPrice(v)} (${fmtRatio(v)})`) },
        { label: "Low", stroke: "rgba(224,176,64,0.45)", width: 1, value: price },
        {
          label: "Volume",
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
    chart = new uPlot(opts, [xs, hi, mid, lo, vol], box);
  }

  /// The chart box's content width: its padding is 8px a side.
  const chartWidth = (box) => Math.max(300, box.clientWidth - 16);

  function destroyChart() {
    if (chart) {
      chart.destroy();
      chart = null;
    }
  }

  // ---- wiring --------------------------------------------------------------

  $("search").addEventListener("input", (e) => {
    state.query = e.target.value.trim().toLowerCase();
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
