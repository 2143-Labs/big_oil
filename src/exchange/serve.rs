//! The long-running mode: collect an hour, sleep until the next boundary, and
//! serve `/metrics`, `/healthz`, the read-only `/v1` price API and the charts
//! page at `/` meanwhile.
//!
//! The walk runs on its own OS thread with the only writing connection. HTTP
//! handlers share one read-only connection: `rusqlite::Connection` is `Send`
//! but not `Sync`, so it sits behind a mutex that is only ever taken on the
//! blocking pool, never across an `.await`.

use crate::exchange::books::{self, BookStore, BookTop, BookView};
use crate::exchange::market::{self, MarketRow, PairHour};
use crate::exchange::metrics;
use crate::exchange::names;
use crate::exchange::store::ExchangeStore;
use crate::exchange::walk::{current_hour, walk};
use crate::exchange::{CHAOS, HOUR, Realm};
use anyhow::{Context, Result, bail};
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Extra wait past the hour boundary before asking for the hour that just
/// closed: GGG needs a moment to publish it.
const BOUNDARY_GRACE: i64 = 120;

/// The hours of silence after which `/healthz` reports stale.
const STALE_AFTER: i64 = 3 * HOUR;

/// How recently an hour must have been written for a catch-up to count as
/// healthy. One hour takes about two seconds, so this is a generous margin.
const PROGRESS_WINDOW: i64 = 900;

/// `/v1/prices` default and maximum window, in stored hours.
const DEFAULT_HOURS: u32 = 24;
const MAX_HOURS: u32 = 168;

/// The data changes once an hour; a minute of caching absorbs bursts.
const API_CACHE: &str = "public, max-age=60";

pub(super) const DAY: i64 = 24 * HOUR;

/// `/history?range=all` switches from hourly points to daily medians once the
/// item's history is longer than this: a month of hours is as much as a chart
/// can show point by point.
pub(super) const HOURLY_SPAN: i64 = 30 * DAY;

/// `/overview` sparkline: 28 buckets of six hours, the last seven days.
const SPARK_BUCKET: i64 = 6 * HOUR;
const SPARK_POINTS: i64 = 28;

/// A change needs a reference price no older than this before its target time;
/// an item that did not trade then has no change rather than a stale one.
pub(super) const CHANGE_SLACK: i64 = 6 * HOUR;

/// The page and its scripts are compiled in, so the binary stays the whole
/// deployment.
const INDEX_HTML: &str = include_str!("web/index.html");
const APP_JS: &str = include_str!("web/app.js");
const APP_CSS: &str = include_str!("web/app.css");
const UPLOT_JS: &str = include_str!("web/uPlot.iife.min.js");
const UPLOT_CSS: &str = include_str!("web/uPlot.min.css");

/// Everything the page needs is same-origin: its own scripts and the `/v1` API.
const PAGE_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'";

/// The page links its assets as `?v=<hash of their contents>`, so a deploy
/// changes every URL and an asset may be cached for as long as it exists.
const ASSET_CACHE: &str = "public, max-age=31536000, immutable";

const ASSET_VERSION: u64 = fnv1a(&[APP_JS, APP_CSS, UPLOT_JS, UPLOT_CSS]);

static INDEX: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| INDEX_HTML.replace("{{v}}", &format!("{ASSET_VERSION:016x}")));

/// Gold the PoE2 exchange charges per unit of the item an order wants, by item
/// id. GGG's feed does not carry it; the table is poe2db's Currency_Exchange
/// page (2026-12-19) with names mapped to ids through RePoE. PoE1 has none.
const GOLD_FEES_POE2: &str = include_str!("gold_fees_poe2.json");

static GOLD_FEES: std::sync::LazyLock<HashMap<String, u32>> = std::sync::LazyLock::new(|| {
    serde_json::from_str(GOLD_FEES_POE2).expect("gold_fees_poe2.json is a map of item id to gold")
});

/// The gold fee to buy one `item` on `realm`'s exchange, when known.
pub(super) fn gold_fee(realm: Realm, item: &str) -> Option<u32> {
    match realm {
        Realm::Poe1 => None,
        Realm::Poe2 => GOLD_FEES.get(item).copied(),
    }
}

/// FNV-1a over the assets, at compile time: a cache key, not a checksum.
const fn fnv1a(parts: &[&str]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut i = 0;
    while i < parts.len() {
        let bytes = parts[i].as_bytes();
        let mut j = 0;
        while j < bytes.len() {
            hash ^= bytes[j] as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
            j += 1;
        }
        i += 1;
    }
    hash
}

pub struct ServeOptions {
    pub db: PathBuf,
    pub base: String,
    pub user_agent: String,
    pub since: Option<i64>,
    pub listen: SocketAddr,
    pub pace: Duration,
    pub realm: Realm,
    /// Where the JSON routes live, e.g. `/v1` or `/v1/poe2`; no trailing slash.
    pub api_prefix: String,
    /// Captured order books, in their own database file.
    pub books_db: Option<PathBuf>,
    /// A second listener for undelayed books (tailnet only). Book uploads are
    /// accepted on both listeners when a books database is configured.
    pub internal_listen: Option<SocketAddr>,
    /// Seconds a captured book must age before the public listener shows it.
    pub book_delay_secs: Option<u64>,
}

pub fn run(opts: ServeOptions) -> Result<()> {
    let ServeOptions {
        db,
        base,
        user_agent,
        since,
        listen,
        pace,
        realm,
        api_prefix,
        books_db,
        internal_listen,
        book_delay_secs,
    } = opts;
    let writer = ExchangeStore::open(&db)?;
    // Bind before doing any work: a port that cannot be taken must fail now,
    // not after a backfill.
    let listener =
        std::net::TcpListener::bind(listen).with_context(|| format!("binding {listen}"))?;
    listener.set_nonblocking(true)?;
    let internal = match internal_listen {
        Some(addr) => {
            let l = std::net::TcpListener::bind(addr).with_context(|| format!("binding {addr}"))?;
            l.set_nonblocking(true)?;
            Some(l)
        }
        None => None,
    };
    // Opened after the writer, which has created the file and its WAL files.
    let reader = ExchangeStore::open_readonly(&db)?;
    // A books database that cannot be opened ends the process here rather than
    // running without books.
    let books = books_db.as_deref().map(BookStore::open).transpose()?;

    let start = match writer.newest_hour()? {
        Some(newest) => {
            if since.is_some() {
                tracing::info!(newest, "ignoring --since: the database already holds hours");
            }
            newest + HOUR
        }
        None => match since {
            Some(since) => since,
            None => bail!(
                "the exchange database is empty: pass --since for the first run ({})",
                realm.since_hint()
            ),
        },
    };
    let raw_dir = crate::exchange::raw_dir(&db);

    let errors = Arc::new(AtomicU64::new(0));
    let started_at = crate::store::unix_now();
    {
        let errors = Arc::clone(&errors);
        std::thread::spawn(move || {
            walk_loop(writer, base, user_agent, start, pace, raw_dir, errors)
        });
    }
    let app = Arc::new(App::new(
        reader,
        errors,
        started_at,
        realm,
        api_prefix,
        books,
        book_delay_secs,
    ));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let internal = internal
            .map(tokio::net::TcpListener::from_std)
            .transpose()?;
        // One shutdown signal flips a watch both listeners wait on, so the
        // telemetry flush happens once after both have stopped.
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut public_rx = shutdown_rx.clone();
        let mut internal_rx = shutdown_rx;
        let public = {
            let app = Arc::clone(&app);
            async move {
                axum::serve(
                    listener,
                    crate::telemetry::with_http_tracing(router(app, Access::Public)),
                )
                .with_graceful_shutdown(async move {
                    let _ = public_rx.wait_for(|v| *v).await;
                })
                .await?;
                anyhow::Ok(())
            }
        };
        let internal_serve = {
            let app = Arc::clone(&app);
            async move {
                match internal {
                    Some(listener) => {
                        axum::serve(
                            listener,
                            crate::telemetry::with_http_tracing(router(app, Access::Internal)),
                        )
                        .with_graceful_shutdown(async move {
                            let _ = internal_rx.wait_for(|v| *v).await;
                        })
                        .await?;
                    }
                    None => {
                        let _ = internal_rx.wait_for(|v| *v).await;
                    }
                }
                anyhow::Ok(())
            }
        };
        let signal = async move {
            shutdown_signal().await;
            let _ = shutdown_tx.send(true);
            anyhow::Ok(())
        };
        tokio::try_join!(public, internal_serve, signal)?;
        crate::telemetry::shutdown();
        anyhow::Ok(())
    })
}

/// Walk to the live edge, sleep to the next boundary, repeat. Never returns: a
/// SIGTERM ends the process, and a half-written hour rolls back and is fetched
/// again on the next start (hours are idempotent).
fn walk_loop(
    mut store: ExchangeStore,
    base: String,
    user_agent: String,
    mut start: i64,
    pace: Duration,
    raw_dir: PathBuf,
    errors: Arc<AtomicU64>,
) -> ! {
    loop {
        match walk(
            &mut store,
            &base,
            &user_agent,
            start,
            pace,
            &raw_dir,
            crate::store::unix_now(),
        ) {
            Ok(walked) => {
                if !walked.stored.is_empty() {
                    tracing::info!(
                        hours = walked.stored.len(),
                        cursor = walked.cursor,
                        "exchange walk finished"
                    );
                }
                start = walked.cursor;
            }
            Err(e) => {
                // Never exit: the hour that failed becomes available again on
                // the next boundary, and the pod must stay scrapeable.
                errors.fetch_add(1, Ordering::Relaxed);
                tracing::error!(error = %format!("{e:#}"), "exchange walk failed");
            }
        }
        let now = crate::store::unix_now();
        let next = current_hour(now) + HOUR + BOUNDARY_GRACE;
        let wait = (next - now).max(1) as u64;
        tracing::info!(seconds = wait, "sleeping until the next hour");
        std::thread::sleep(Duration::from_secs(wait));
    }
}

async fn shutdown_signal() {
    let term = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler")
            .recv()
            .await;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = term => {},
    }
    tracing::info!("shutting down");
}

struct App {
    store: Mutex<ExchangeStore>,
    errors: Arc<AtomicU64>,
    started_at: i64,
    realm: Realm,
    api_prefix: String,
    /// Rendered `/overview` bodies by league, with the newest hour each was
    /// built from. The data only changes when an hour lands, and one overview
    /// reads a week of every item.
    overviews: Mutex<HashMap<String, (i64, Bytes)>>,
    /// The `/markets` rows by league, with the newest hour they were built
    /// from, same rule as `overviews`.
    market_lists: Mutex<MarketListCache>,
    /// Captured order books; `None` when no books database was configured.
    books: Option<Mutex<BookStore>>,
    /// Public delay before a captured book is shown; `None` means the public
    /// listener never shows books.
    book_delay_s: Option<u64>,
    /// Books rejected by the upload route.
    books_rejected: AtomicU64,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn new(
        store: ExchangeStore,
        errors: Arc<AtomicU64>,
        started_at: i64,
        realm: Realm,
        api_prefix: String,
        books: Option<BookStore>,
        book_delay_s: Option<u64>,
    ) -> Self {
        Self {
            store: Mutex::new(store),
            errors,
            started_at,
            realm,
            api_prefix,
            overviews: Mutex::new(HashMap::new()),
            market_lists: Mutex::new(HashMap::new()),
            books: books.map(Mutex::new),
            book_delay_s,
            books_rejected: AtomicU64::new(0),
        }
    }
}

type Shared = Arc<App>;

/// Cached `/markets` rows by league: the newest hour they were built from and
/// the rows themselves.
type MarketListCache = HashMap<String, (i64, Arc<Vec<MarketRow>>)>;

/// Which listener a request arrived on: the public one (behind the bot check
/// or the gateway) or the internal tailnet one that shows undelayed books.
/// Both accept book uploads when a books database is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Public,
    Internal,
}

fn cache_control(access: Access) -> &'static str {
    match access {
        Access::Public => API_CACHE,
        Access::Internal => "no-store",
    }
}

/// The delay books are shown with on this listener; `None` when it never
/// shows books.
fn book_delay(app: &App, access: Access) -> Option<u64> {
    app.books.as_ref()?;
    match access {
        Access::Internal => Some(0),
        Access::Public => app.book_delay_s,
    }
}

fn router(app: Shared, access: Access) -> Router {
    let prefix = app.api_prefix.clone();
    let markets_path = format!("{prefix}/markets");
    let market_path = format!("{prefix}/market");
    let book_path = format!("{prefix}/book");
    let mut router = Router::new()
        .route("/", get(index_route))
        .route("/assets/{name}", get(asset_route))
        .route("/metrics", get(metrics_route))
        .route("/healthz", get(healthz_route))
        .route(
            &format!("{prefix}/leagues"),
            get(move |state: State<Shared>| async move { leagues_route(state, access).await }),
        )
        .route(
            &format!("{prefix}/prices"),
            get(
                move |state: State<Shared>,
                      query: Result<Query<PricesQuery>, QueryRejection>| async move {
                    prices_route(state, query, access).await
                },
            ),
        )
        .route(
            &format!("{prefix}/overview"),
            get(
                move |state: State<Shared>,
                      query: Result<Query<OverviewQuery>, QueryRejection>| async move {
                    overview_route(state, query, access).await
                },
            ),
        )
        .route(
            &format!("{prefix}/history"),
            get(
                move |state: State<Shared>,
                      query: Result<Query<HistoryQuery>, QueryRejection>| async move {
                    history_route(state, query, access).await
                },
            ),
        )
        .route(
            &markets_path,
            get(
                move |state: State<Shared>,
                      query: Result<Query<MarketsQuery>, QueryRejection>| async move {
                    markets_route(state, query, access).await
                },
            ),
        )
        .route(
            &market_path,
            get(
                move |state: State<Shared>,
                      query: Result<Query<MarketQuery>, QueryRejection>| async move {
                    market_route(state, query, access).await
                },
            ),
        )
        .route(
            &book_path,
            get(
                move |state: State<Shared>,
                      query: Result<Query<BookQuery>, QueryRejection>| async move {
                    book_route(state, query, access).await
                },
            ),
        );
    if app.books.is_some() {
        router = router.route(
            &format!("{prefix}/books"),
            post(books_post_route).layer(DefaultBodyLimit::max(65536)),
        );
    }
    router
        .fallback(not_found)
        .layer(tower_http::compression::CompressionLayer::new())
        .with_state(app)
}

/// Run `f` against the shared reader on the blocking pool: SQLite calls are
/// synchronous, and the mutex must never be held by an async worker.
async fn with_store<F>(app: Shared, f: F) -> Response
where
    F: FnOnce(&App, &ExchangeStore) -> Result<Response> + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(move || {
        let store = app.store.lock().unwrap_or_else(PoisonError::into_inner);
        f(&app, &store)
    })
    .await;
    match joined {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            tracing::warn!(error = %format!("{e:#}"), "request failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        Err(e) => {
            tracing::warn!(error = %e, "request handler panicked");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

async fn metrics_route(State(app): State<Shared>) -> Response {
    with_store(app, |app, store| {
        let mut body = metrics::render(
            store,
            app.realm,
            app.errors.load(Ordering::Relaxed),
            app.started_at,
            crate::store::unix_now(),
        )?;
        if let Some(books) = &app.books {
            // Lock order is store, then books.
            let db = books.lock().unwrap_or_else(PoisonError::into_inner);
            let (snapshots, last_ms) = db.newest()?;
            body.push_str(&metrics::books(
                app.realm,
                snapshots,
                last_ms,
                app.books_rejected.load(Ordering::Relaxed),
            ));
        }
        Ok(([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response())
    })
    .await
}

async fn healthz_route(State(app): State<Shared>) -> Response {
    with_store(app, |_, store| {
        let now = crate::store::unix_now();
        let fresh = store
            .newest_hour()?
            .is_some_and(|hour| hour >= current_hour(now) - STALE_AFTER);
        // A catch-up writes one hour every few seconds while it is behind the
        // live edge, so a recent write also means healthy: otherwise a backfill
        // of hundreds of hours would trip the liveness probe.
        let writing = store
            .newest_fetch_at()?
            .is_some_and(|at| now - at < PROGRESS_WINDOW);
        Ok(if fresh || writing {
            (StatusCode::OK, "ok\n").into_response()
        } else {
            (StatusCode::SERVICE_UNAVAILABLE, "stale\n").into_response()
        })
    })
    .await
}

async fn not_found() -> Response {
    json_error(StatusCode::NOT_FOUND, "not found")
}

async fn index_route() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONTENT_SECURITY_POLICY, PAGE_CSP),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        INDEX.as_str(),
    )
        .into_response()
}

async fn asset_route(Path(name): Path<String>) -> Response {
    let (content_type, body) = match name.as_str() {
        "app.js" => ("text/javascript; charset=utf-8", APP_JS),
        "app.css" => ("text/css; charset=utf-8", APP_CSS),
        "uPlot.iife.min.js" => ("text/javascript; charset=utf-8", UPLOT_JS),
        "uPlot.min.css" => ("text/css; charset=utf-8", UPLOT_CSS),
        _ => return not_found().await,
    };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, ASSET_CACHE),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

#[derive(serde::Serialize)]
struct Point {
    hour: i64,
    chaos: f64,
    low: f64,
    high: f64,
    volume: i64,
    /// Volume-weighted price: quote traded over item traded. `null` when
    /// the market reported no volume.
    vwap: Option<f64>,
    /// `/history?markets=`: the item's price in each listed market, in the
    /// order asked, converted with that same hour's rates. `null` where the
    /// item or the market's currency did not trade that hour.
    #[serde(skip_serializing_if = "Option::is_none")]
    markets: Option<Vec<Option<MarketPoint>>>,
}

#[derive(serde::Serialize)]
struct MarketPoint {
    /// The item's volume-weighted rate in the market (its band midpoint when
    /// nothing traded), times the market currency's chaos rate, over the
    /// unit's chaos rate: all three from the same hour.
    price: f64,
    /// Units of the item traded in the market.
    volume: i64,
}

#[derive(serde::Serialize)]
struct ItemSeries {
    item: String,
    points: Vec<Point>,
}

#[derive(serde::Serialize)]
struct PricesResponse {
    league: String,
    generated_at: i64,
    newest_hour: i64,
    from: i64,
    to: i64,
    hours: u32,
    items: Vec<ItemSeries>,
}

#[derive(serde::Serialize)]
struct LeagueRow {
    league: String,
    markets: i64,
}

#[derive(serde::Serialize)]
struct LeaguesResponse {
    generated_at: i64,
    newest_hour: i64,
    leagues: Vec<LeagueRow>,
}

#[derive(serde::Deserialize)]
struct PricesQuery {
    league: Option<String>,
    hours: Option<u32>,
    item: Option<String>,
}

#[derive(serde::Deserialize)]
struct OverviewQuery {
    league: Option<String>,
}

#[derive(serde::Serialize)]
struct OverviewItem {
    item: String,
    /// The item's nice name (`Divine Orb`), when known.
    name: Option<&'static str>,
    /// The item's short name (the trade-site id, e.g. `divine`), when known.
    short: Option<&'static str>,
    /// The item's newest stored hour, which can trail the league's.
    hour: i64,
    chaos: f64,
    low: f64,
    high: f64,
    /// The newest hour's volume-weighted price, when it reported volume.
    vwap: Option<f64>,
    volume_24h: i64,
    /// Fractional change of the midpoint, e.g. `0.05` for +5%.
    change_24h: Option<f64>,
    change_7d: Option<f64>,
    /// Median midpoint per six-hour bucket over the last seven days, oldest
    /// first; `null` where the item did not trade.
    spark: Vec<Option<f64>>,
    /// Gold the exchange charges per unit bought; `null` where unknown.
    gold_fee: Option<u32>,
}

#[derive(serde::Serialize)]
struct OverviewResponse {
    league: String,
    generated_at: i64,
    newest_hour: i64,
    spark_bucket: i64,
    items: Vec<OverviewItem>,
}

#[derive(serde::Deserialize, Clone, Copy)]
enum HistoryRange {
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
    #[serde(rename = "all")]
    All,
}

impl HistoryRange {
    fn name(self) -> &'static str {
        match self {
            Self::Day => "24h",
            Self::Week => "7d",
            Self::Month => "30d",
            Self::All => "all",
        }
    }

    /// The window in hours; `None` for the whole history.
    fn hours(self) -> Option<i64> {
        match self {
            Self::Day => Some(24),
            Self::Week => Some(168),
            Self::Month => Some(720),
            Self::All => None,
        }
    }
}

/// What each history point spans. Left out, it follows the data: daily once
/// the series covers more than `HOURLY_SPAN`. Charts that overlay several
/// series pass the first series' bucket so the rest line up with it.
#[derive(serde::Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Bucket {
    Hour,
    Day,
}

#[derive(serde::Deserialize)]
struct HistoryQuery {
    league: Option<String>,
    item: Option<String>,
    range: Option<HistoryRange>,
    /// The currency the item is priced in: the other side of its market.
    /// Chaos when left out.
    quote: Option<String>,
    bucket: Option<Bucket>,
    /// The currency to express chaos prices in, converted with each hour's
    /// own rate. Chaos when left out.
    unit: Option<String>,
    /// Comma-separated currencies whose markets with the item to join hour by
    /// hour onto the chaos market.
    markets: Option<String>,
}

#[derive(serde::Serialize)]
struct HistoryResponse {
    league: String,
    item: String,
    item_name: Option<&'static str>,
    item_short: Option<&'static str>,
    /// The currency the points are priced in.
    quote: String,
    /// The currency the prices are expressed in: `quote` unless converted.
    unit: String,
    /// The `markets` each point's `markets` entries follow; empty if none.
    markets: Vec<String>,
    generated_at: i64,
    newest_hour: i64,
    range: &'static str,
    /// `hour` or `day`: what each point's `hour` (its bucket start) spans.
    bucket: &'static str,
    /// Oldest first, unlike `/prices`: this is what a chart consumes.
    points: Vec<Point>,
}

async fn leagues_route(State(app): State<Shared>, access: Access) -> Response {
    with_store(app, move |_, store| {
        let Some(newest) = store.newest_hour()? else {
            return Ok(json_error(StatusCode::SERVICE_UNAVAILABLE, "no data"));
        };
        let leagues = public_leagues(store, newest)?
            .into_iter()
            .map(|(league, markets)| LeagueRow { league, markets })
            .collect();
        Ok(api_json(
            access,
            LeaguesResponse {
                generated_at: crate::store::unix_now(),
                newest_hour: newest,
                leagues,
            },
        ))
    })
    .await
}

async fn prices_route(
    State(app): State<Shared>,
    query: Result<Query<PricesQuery>, QueryRejection>,
    access: Access,
) -> Response {
    let Ok(Query(query)) = query else {
        return json_error(StatusCode::BAD_REQUEST, "invalid query");
    };
    let hours = query.hours.unwrap_or(DEFAULT_HOURS);
    if hours == 0 || hours > MAX_HOURS {
        return json_error(StatusCode::BAD_REQUEST, "hours must be 1..=168");
    }
    with_store(app, move |app, store| {
        prices(store, query, hours, app.realm, access)
    })
    .await
}

/// The newest stored hour and the league a request names, or the realm's
/// default; `Err` is the response to send instead.
fn resolve_league(
    store: &ExchangeStore,
    requested: Option<String>,
    realm: Realm,
) -> Result<std::result::Result<(i64, String), Response>> {
    let Some(newest) = store.newest_hour()? else {
        return Ok(Err(json_error(StatusCode::SERVICE_UNAVAILABLE, "no data")));
    };
    let leagues = public_leagues(store, newest)?;
    let league = match requested {
        // A private league is answered exactly like a missing one, so its name
        // cannot be probed for.
        Some(name) => {
            if !leagues.iter().any(|(l, _)| *l == name) {
                return Ok(Err(json_error(StatusCode::NOT_FOUND, "unknown league")));
            }
            name
        }
        None => match leagues
            .iter()
            .find(|(l, _)| l == realm.default_league())
            .or(leagues.first())
        {
            Some((l, _)) => l.clone(),
            None => return Ok(Err(json_error(StatusCode::SERVICE_UNAVAILABLE, "no data"))),
        },
    };
    Ok(Ok((newest, league)))
}

fn prices(
    store: &ExchangeStore,
    query: PricesQuery,
    hours: u32,
    realm: Realm,
    access: Access,
) -> Result<Response> {
    let (newest, league) = match resolve_league(store, query.league, realm)? {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    let from = newest - (i64::from(hours) - 1) * HOUR;
    let mut series: BTreeMap<String, Vec<Point>> = BTreeMap::new();
    for row in store.prices_range(&league, from, newest, query.item.as_deref(), CHAOS)? {
        // Rows arrive newest hour first, so each series does too.
        series.entry(row.item).or_default().push(Point {
            hour: row.hour,
            chaos: round6(row.chaos_mid),
            low: round6(row.chaos_low),
            high: round6(row.chaos_high),
            volume: row.volume,
            vwap: row.vwap.map(round6),
            markets: None,
        });
    }
    Ok(api_json(
        access,
        PricesResponse {
            league,
            generated_at: crate::store::unix_now(),
            newest_hour: newest,
            from,
            to: newest,
            hours,
            items: series
                .into_iter()
                .map(|(item, points)| ItemSeries { item, points })
                .collect(),
        },
    ))
}

async fn overview_route(
    State(app): State<Shared>,
    query: Result<Query<OverviewQuery>, QueryRejection>,
    access: Access,
) -> Response {
    let Ok(Query(query)) = query else {
        return json_error(StatusCode::BAD_REQUEST, "invalid query");
    };
    with_store(app, move |app, store| {
        let (newest, league) = match resolve_league(store, query.league, app.realm)? {
            Ok(found) => found,
            Err(response) => return Ok(response),
        };
        let mut cache = app.overviews.lock().unwrap_or_else(PoisonError::into_inner);
        let body = match cache.get(&league) {
            Some((hour, body)) if *hour == newest => body.clone(),
            _ => {
                let body = Bytes::from(serde_json::to_vec(&overview(
                    store, &league, newest, app.realm,
                )?)?);
                cache.insert(league, (newest, body.clone()));
                body
            }
        };
        Ok((
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, cache_control(access)),
            ],
            body,
        )
            .into_response())
    })
    .await
}

/// Every chaos-quoted item of `league` over the week ending at `newest`.
fn overview(
    store: &ExchangeStore,
    league: &str,
    newest: i64,
    realm: Realm,
) -> Result<OverviewResponse> {
    // One hour past a week, so the 7d change has its reference hour.
    let from = newest - 7 * DAY;
    let mut series: BTreeMap<String, Vec<Point>> = BTreeMap::new();
    for row in store.prices_range(league, from, newest, None, CHAOS)? {
        series.entry(row.item).or_default().push(Point {
            hour: row.hour,
            chaos: row.chaos_mid,
            low: row.chaos_low,
            high: row.chaos_high,
            volume: row.volume,
            vwap: row.vwap,
            markets: None,
        });
    }
    let items = series
        .into_iter()
        .filter_map(|(item, points)| {
            // Newest first, as prices_range returns them.
            let latest = points.first()?;
            let spark = (0..SPARK_POINTS)
                .map(|i| {
                    let end = newest - (SPARK_POINTS - 1 - i) * SPARK_BUCKET;
                    let start = end - SPARK_BUCKET + HOUR;
                    let mids: Vec<f64> = points
                        .iter()
                        .filter(|p| p.hour >= start && p.hour <= end)
                        .map(|p| p.chaos)
                        .collect();
                    median(mids).map(round6)
                })
                .collect();
            Some(OverviewItem {
                hour: latest.hour,
                chaos: round6(latest.chaos),
                low: round6(latest.low),
                high: round6(latest.high),
                vwap: latest.vwap.map(round6),
                volume_24h: points
                    .iter()
                    .filter(|p| p.hour > newest - DAY)
                    .map(|p| p.volume)
                    .sum(),
                change_24h: change(&points, DAY),
                change_7d: change(&points, 7 * DAY),
                spark,
                gold_fee: gold_fee(realm, &item),
                name: names::name_of(realm, &item),
                short: names::short_of(realm, &item),
                item,
            })
        })
        .collect();
    Ok(OverviewResponse {
        league: league.to_string(),
        generated_at: crate::store::unix_now(),
        newest_hour: newest,
        spark_bucket: SPARK_BUCKET,
        items,
    })
}

/// The newest midpoint against the one `ago` seconds before it. `points` are
/// newest first.
fn change(points: &[Point], ago: i64) -> Option<f64> {
    let latest = points.first()?;
    let target = latest.hour - ago;
    let reference = points.iter().find(|p| p.hour <= target)?;
    if target - reference.hour > CHANGE_SLACK || reference.chaos <= 0.0 {
        return None;
    }
    Some(round6(latest.chaos / reference.chaos - 1.0))
}

async fn history_route(
    State(app): State<Shared>,
    query: Result<Query<HistoryQuery>, QueryRejection>,
    access: Access,
) -> Response {
    let Ok(Query(query)) = query else {
        return json_error(StatusCode::BAD_REQUEST, "invalid query");
    };
    let Some(item) = query.item.clone().filter(|i| !i.is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "item is required");
    };
    let range = query.range.unwrap_or(HistoryRange::Week);
    let quote = match query.quote.clone() {
        None => CHAOS.to_string(),
        Some(q) if !q.is_empty() && q != item => q,
        Some(_) => {
            return json_error(StatusCode::BAD_REQUEST, "quote must be another item");
        }
    };
    let forced = query.bucket;
    let unit = match query.unit.clone() {
        None => quote.clone(),
        Some(u) if u.is_empty() || u == CHAOS || u == quote => {
            return json_error(StatusCode::BAD_REQUEST, "unit must be another item");
        }
        Some(_) if quote != CHAOS => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "unit converts chaos prices; leave quote as chaos",
            );
        }
        Some(u) => u,
    };
    let markets: Vec<String> = match query.markets.as_deref() {
        None => Vec::new(),
        Some(raw) => {
            let list: Vec<String> = raw.split(',').map(str::to_string).collect();
            let mut seen = std::collections::HashSet::new();
            if list.len() > 4
                || list.iter().any(|m| {
                    m.is_empty()
                        || m == &item
                        || m == CHAOS
                        || m == &quote
                        || !seen.insert(m.clone())
                })
            {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "markets must be distinct currencies other than the item and its quote",
                );
            }
            list
        }
    };
    if !markets.is_empty() && quote != CHAOS {
        return json_error(
            StatusCode::BAD_REQUEST,
            "markets join onto the chaos market; leave quote as chaos",
        );
    }
    // Left out, `unit` is the quote and prices stay as traded.
    let convert = unit != quote;
    with_store(app, move |app, store| {
        let (newest, league) = match resolve_league(store, query.league, app.realm)? {
            Ok(found) => found,
            Err(response) => return Ok(response),
        };
        let from = match range.hours() {
            Some(hours) => newest - (hours - 1) * HOUR,
            None => 0,
        };
        // Each currency's chaos price per hour, from its own chaos market:
        // what traded, else the band midpoint. Hours with no trade are absent.
        let chaos_by_hour = |currency: &str| -> Result<HashMap<i64, f64>> {
            Ok(store
                .prices_range(&league, from, newest, Some(currency), CHAOS)?
                .into_iter()
                .filter_map(|row| {
                    let rate = row.vwap.unwrap_or(row.chaos_mid);
                    (rate.is_finite() && rate > 0.0).then_some((row.hour, rate))
                })
                .collect())
        };
        let unit_rate = if convert {
            chaos_by_hour(&unit)?
        } else {
            HashMap::new()
        };
        // Per listed market: the item's rate in it and units traded by hour,
        // and the market currency's own chaos rate by hour.
        let mut joins = Vec::with_capacity(markets.len());
        for m in &markets {
            let direct: HashMap<i64, (f64, i64)> = store
                .prices_range(&league, from, newest, Some(&item), m)?
                .into_iter()
                .map(|row| (row.hour, (row.vwap.unwrap_or(row.chaos_mid), row.volume)))
                .collect();
            joins.push((direct, chaos_by_hour(m)?));
        }
        let mut points: Vec<Point> = Vec::new();
        for row in store
            .prices_range(&league, from, newest, Some(&item), &quote)?
            .into_iter()
            .rev()
        {
            let factor = if convert {
                match unit_rate.get(&row.hour) {
                    Some(&r) => 1.0 / r,
                    None => continue,
                }
            } else {
                1.0
            };
            let markets = if markets.is_empty() {
                None
            } else {
                Some(
                    joins
                        .iter()
                        .map(|(direct, rates)| {
                            let (price, volume) = *direct.get(&row.hour)?;
                            let rate = *rates.get(&row.hour)?;
                            Some(MarketPoint {
                                price: round_price(price * rate * factor),
                                volume,
                            })
                        })
                        .collect(),
                )
            };
            points.push(Point {
                hour: row.hour,
                chaos: round_price(row.chaos_mid * factor),
                low: round_price(row.chaos_low * factor),
                high: round_price(row.chaos_high * factor),
                volume: row.volume,
                vwap: row.vwap.map(|v| round_price(v * factor)),
                markets,
            });
        }
        let span = match (points.first(), points.last()) {
            (Some(first), Some(last)) => last.hour - first.hour,
            _ => 0,
        };
        let auto = if span > HOURLY_SPAN {
            Bucket::Day
        } else {
            Bucket::Hour
        };
        let bucket = match forced.unwrap_or(auto) {
            Bucket::Day => {
                points = daily(points);
                "day"
            }
            Bucket::Hour => "hour",
        };
        Ok(api_json(
            access,
            HistoryResponse {
                league,
                item_name: names::name_of(app.realm, &item),
                item_short: names::short_of(app.realm, &item),
                item,
                quote,
                unit,
                markets,
                generated_at: crate::store::unix_now(),
                newest_hour: newest,
                range: range.name(),
                bucket,
                points,
            },
        ))
    })
    .await
}

/// Hourly points (oldest first) as one point per UTC day: the median low, mid
/// and high, so a single odd hour cannot spike a day, the summed volume, and
/// the day's volume-weighted price over the hours that reported one.
fn daily(points: Vec<Point>) -> Vec<Point> {
    let mut days: BTreeMap<i64, Vec<Point>> = BTreeMap::new();
    for p in points {
        days.entry(p.hour - p.hour.rem_euclid(DAY))
            .or_default()
            .push(p);
    }
    days.into_iter()
        .filter_map(|(day, ps)| {
            let markets = ps[0].markets.as_ref().map(|slots| {
                slots
                    .iter()
                    .enumerate()
                    .map(|(i, _)| {
                        let hits: Vec<(f64, i64)> = ps
                            .iter()
                            .filter_map(|p| p.markets.as_ref()?.get(i)?.as_ref())
                            .map(|m| (m.price, m.volume))
                            .collect();
                        let volume: i64 = hits.iter().map(|(_, v)| v).sum();
                        (!hits.is_empty()).then(|| {
                            let weighted: f64 =
                                hits.iter().map(|(x, v)| x * *v as f64).sum::<f64>()
                                    / volume as f64;
                            let price = if volume > 0 {
                                weighted
                            } else {
                                hits.iter().map(|(x, _)| x).sum::<f64>() / hits.len() as f64
                            };
                            MarketPoint {
                                price: round_price(price),
                                volume,
                            }
                        })
                    })
                    .collect()
            });
            Some(Point {
                hour: day,
                chaos: round_price(median(ps.iter().map(|p| p.chaos).collect())?),
                low: round_price(median(ps.iter().map(|p| p.low).collect())?),
                high: round_price(median(ps.iter().map(|p| p.high).collect())?),
                volume: ps.iter().map(|p| p.volume).sum(),
                vwap: {
                    let (paid, units) = ps
                        .iter()
                        .filter_map(|p| p.vwap.map(|v| (v * p.volume as f64, p.volume)))
                        .fold((0.0, 0), |(a, n), (v, k)| (a + v, n + k));
                    (units > 0).then(|| round_price(paid / units as f64))
                },
                markets,
            })
        })
        .collect()
}

// ---- market list, pair pages and captured books --------------------------

#[derive(serde::Deserialize)]
struct MarketsQuery {
    league: Option<String>,
}

#[derive(serde::Serialize)]
struct MarketListEntry {
    #[serde(flatten)]
    row: MarketRow,
    book: Option<BookTop>,
}

#[derive(serde::Serialize)]
struct MarketListResponse {
    league: String,
    generated_at: i64,
    newest_hour: i64,
    book_delay_s: Option<u64>,
    markets: Vec<MarketListEntry>,
}

async fn markets_route(
    State(app): State<Shared>,
    query: Result<Query<MarketsQuery>, QueryRejection>,
    access: Access,
) -> Response {
    let Ok(Query(query)) = query else {
        return json_error(StatusCode::BAD_REQUEST, "invalid query");
    };
    with_store(app, move |app, store| {
        let (newest, league) = match resolve_league(store, query.league, app.realm)? {
            Ok(found) => found,
            Err(response) => return Ok(response),
        };
        let rows: Arc<Vec<MarketRow>> = {
            let mut cache = app
                .market_lists
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match cache.get(&league) {
                Some((hour, rows)) if *hour == newest => Arc::clone(rows),
                _ => {
                    let computed = Arc::new(market::list(
                        &store.markets_between(&league, newest - 30 * HOUR, newest)?,
                        newest,
                        app.realm,
                    ));
                    cache.insert(league.clone(), (newest, Arc::clone(&computed)));
                    computed
                }
            }
        };
        let delay = book_delay(app, access);
        // Lock order is store, then books.
        let tops: HashMap<String, BookTop> = match (delay, &app.books) {
            (Some(delay), Some(books)) => {
                let cutoff = crate::store::unix_now() * 1000 - delay as i64 * 1000;
                let db = books.lock().unwrap_or_else(PoisonError::into_inner);
                db.latest_all(&league, cutoff)?
            }
            _ => HashMap::new(),
        };
        let markets = rows
            .iter()
            .map(|row| {
                let book = tops.get(&row.market_id).cloned().map(|top| {
                    let flip = row
                        .market_id
                        .split_once('|')
                        .is_some_and(|(a, _)| a == row.quote);
                    books::flip_top_if(top, flip)
                });
                MarketListEntry {
                    row: row.clone(),
                    book,
                }
            })
            .collect();
        Ok(api_json(
            access,
            MarketListResponse {
                league,
                generated_at: crate::store::unix_now(),
                newest_hour: newest,
                book_delay_s: delay,
                markets,
            },
        ))
    })
    .await
}

#[derive(serde::Deserialize)]
struct MarketQuery {
    league: Option<String>,
    base: Option<String>,
    quote: Option<String>,
    range: Option<HistoryRange>,
}

#[derive(serde::Serialize)]
struct MarketResponse {
    league: String,
    base: String,
    quote: String,
    base_name: Option<&'static str>,
    quote_name: Option<&'static str>,
    base_short: Option<&'static str>,
    quote_short: Option<&'static str>,
    base_gold_fee: Option<u32>,
    quote_gold_fee: Option<u32>,
    generated_at: i64,
    newest_hour: i64,
    range: &'static str,
    bucket: &'static str,
    points: Vec<PairHour>,
    book_tops: Vec<BookTop>,
}

fn canonical_pair_id(base: &str, quote: &str) -> String {
    if base < quote {
        format!("{base}|{quote}")
    } else {
        format!("{quote}|{base}")
    }
}

/// The pair's two item ids, or the 400 when either is missing or they match.
fn pair_request(
    base: Option<String>,
    quote: Option<String>,
) -> std::result::Result<(String, String), &'static str> {
    match (base, quote) {
        (Some(base), Some(quote)) if !base.is_empty() && !quote.is_empty() && base != quote => {
            Ok((base, quote))
        }
        _ => Err("base and quote are required and must differ"),
    }
}

async fn market_route(
    State(app): State<Shared>,
    query: Result<Query<MarketQuery>, QueryRejection>,
    access: Access,
) -> Response {
    let Ok(Query(query)) = query else {
        return json_error(StatusCode::BAD_REQUEST, "invalid query");
    };
    let (base, quote) = match pair_request(query.base, query.quote) {
        Ok(pair) => pair,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let range = query.range.unwrap_or(HistoryRange::Week);
    with_store(app, move |app, store| {
        let (newest, league) = match resolve_league(store, query.league, app.realm)? {
            Ok(found) => found,
            Err(response) => return Ok(response),
        };
        let from = match range.hours() {
            Some(hours) => newest - (hours - 1) * HOUR,
            None => 0,
        };
        let market_id = canonical_pair_id(&base, &quote);
        let rows = store.market_hours(&league, &market_id, from, newest)?;
        let (bucket, points) = market::series(rows, &quote);
        let delay = book_delay(app, access);
        let book_tops = match (delay, &app.books) {
            (Some(delay), Some(books)) if !matches!(range, HistoryRange::All) => {
                let cutoff = crate::store::unix_now() * 1000 - delay as i64 * 1000;
                let db = books.lock().unwrap_or_else(PoisonError::into_inner);
                let flip = quote.as_str() < base.as_str();
                db.tops(&league, &market_id, from * 1000, cutoff)?
                    .into_iter()
                    .map(|top| books::flip_top_if(top, flip))
                    .collect()
            }
            _ => Vec::new(),
        };
        Ok(api_json(
            access,
            MarketResponse {
                league,
                base_name: names::name_of(app.realm, &base),
                quote_name: names::name_of(app.realm, &quote),
                base_short: names::short_of(app.realm, &base),
                quote_short: names::short_of(app.realm, &quote),
                base_gold_fee: gold_fee(app.realm, &base),
                quote_gold_fee: gold_fee(app.realm, &quote),
                base,
                quote,
                generated_at: crate::store::unix_now(),
                newest_hour: newest,
                range: range.name(),
                bucket,
                points,
                book_tops,
            },
        ))
    })
    .await
}

#[derive(serde::Deserialize)]
struct BookQuery {
    league: Option<String>,
    base: Option<String>,
    quote: Option<String>,
}

#[derive(serde::Serialize)]
struct BookResponse {
    league: String,
    base: String,
    quote: String,
    book_delay_s: Option<u64>,
    book: Option<BookView>,
}

async fn book_route(
    State(app): State<Shared>,
    query: Result<Query<BookQuery>, QueryRejection>,
    access: Access,
) -> Response {
    let Ok(Query(query)) = query else {
        return json_error(StatusCode::BAD_REQUEST, "invalid query");
    };
    let (base, quote) = match pair_request(query.base, query.quote) {
        Ok(pair) => pair,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    with_store(app, move |app, store| {
        let (_, league) = match resolve_league(store, query.league, app.realm)? {
            Ok(found) => found,
            Err(response) => return Ok(response),
        };
        let delay = book_delay(app, access);
        let book = match (delay, &app.books) {
            (Some(delay), Some(books)) => {
                let cutoff = crate::store::unix_now() * 1000 - delay as i64 * 1000;
                let market_id = canonical_pair_id(&base, &quote);
                let db = books.lock().unwrap_or_else(PoisonError::into_inner);
                db.latest(&league, &market_id, cutoff)?
                    .map(|snapshot| books::view(&snapshot, &quote))
            }
            _ => None,
        };
        Ok(api_json(
            access,
            BookResponse {
                league,
                base,
                quote,
                book_delay_s: delay,
                book,
            },
        ))
    })
    .await
}

async fn books_post_route(
    State(app): State<Shared>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let Json(value) = match body {
        Ok(value) => value,
        Err(rejection) => return json_error(rejection.status(), &rejection.body_text()),
    };
    let (league, lines) = match (
        value.get("league").and_then(serde_json::Value::as_str),
        value.get("books").and_then(serde_json::Value::as_array),
    ) {
        (Some(league), Some(lines)) => (league.to_string(), lines.clone()),
        _ => {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "expected a JSON object with league and books",
            );
        }
    };
    if lines.is_empty() || lines.len() > 20 {
        return json_error(StatusCode::BAD_REQUEST, "books must hold 1..=20 books");
    }
    let joined = tokio::task::spawn_blocking(move || -> Result<Response> {
        let app = app;
        let store = app.store.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(newest) = store.newest_hour()? else {
            return Ok(json_error(StatusCode::SERVICE_UNAVAILABLE, "no data"));
        };
        if !public_leagues(&store, newest)?
            .iter()
            .any(|(l, _)| *l == league)
        {
            return Ok(json_error(StatusCode::BAD_REQUEST, "unknown league"));
        }
        let now_ms = crate::store::unix_now() * 1000;
        // Resolve names and canonicalise every line while the store lock is
        // held; then release it before touching the books database.
        let mut outcomes: Vec<(
            Option<String>,
            std::result::Result<books::Snapshot, &'static str>,
        )> = Vec::with_capacity(lines.len());
        for line in &lines {
            let id = line
                .get("id")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 64)
                .map(str::to_string);
            let names = match books::market_names(line) {
                Ok(names) => names,
                Err(reason) => {
                    outcomes.push((id, Err(reason)));
                    continue;
                }
            };
            let mut resolved: [Option<String>; 2] = [None, None];
            let mut rejected = None;
            for (slot, name) in [names.0, names.1].into_iter().enumerate() {
                let Some(name) = name else {
                    continue;
                };
                match books::resolve_item(&store, app.realm, &league, &name, newest)? {
                    Ok(id) => resolved[slot] = Some(id),
                    Err(reason) => {
                        rejected = Some(reason);
                        break;
                    }
                }
            }
            if let Some(reason) = rejected {
                outcomes.push((id, Err(reason)));
                continue;
            }
            let outcome = books::canonical(line, resolved[0].as_deref(), resolved[1].as_deref());
            outcomes.push((id, outcome));
        }
        drop(store);
        let Some(books) = &app.books else {
            return Ok(json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "books database not configured",
            ));
        };
        let mut db = books.lock().unwrap_or_else(PoisonError::into_inner);
        let mut results = Vec::with_capacity(outcomes.len());
        for (id, outcome) in outcomes {
            match outcome {
                Ok(snapshot) => {
                    let inserted = db.insert(&league, &snapshot, now_ms)?;
                    results.push(serde_json::json!({
                        "id": snapshot.id,
                        "status": if inserted { "stored" } else { "duplicate" },
                        "reason": serde_json::Value::Null,
                    }));
                }
                Err(reason) => {
                    app.books_rejected.fetch_add(1, Ordering::Relaxed);
                    results.push(serde_json::json!({
                        "id": id,
                        "status": "rejected",
                        "reason": reason,
                    }));
                }
            }
        }
        Ok(api_json(
            Access::Internal,
            serde_json::json!({ "results": results }),
        ))
    })
    .await;
    match joined {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            tracing::warn!(error = %format!("{e:#}"), "request failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        Err(e) => {
            tracing::warn!(error = %e, "request handler panicked");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

pub(super) fn median(mut xs: Vec<f64>) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(f64::total_cmp);
    let mid = xs.len() / 2;
    Some(if xs.len().is_multiple_of(2) {
        (xs[mid - 1] + xs[mid]) / 2.0
    } else {
        xs[mid]
    })
}

/// The newest hour's leagues, busiest first, without private ones.
fn public_leagues(store: &ExchangeStore, hour: i64) -> Result<Vec<(String, i64)>> {
    Ok(store
        .leagues_at(hour)?
        .into_iter()
        .filter(|(name, _)| is_public_league(name))
        .collect())
}

/// GGG names private leagues `<name> (PL<digits>)`. Those are players' own
/// league names and are never published.
fn is_public_league(name: &str) -> bool {
    let Some((_, rest)) = name.rsplit_once(" (PL") else {
        return true;
    };
    let Some(digits) = rest.strip_suffix(')') else {
        return true;
    };
    digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// A converted price: six decimals at or above 1, six significant digits
/// below, so a cheap item in divines (0.000111) keeps its digits.
pub(super) fn round_price(x: f64) -> f64 {
    if x.abs() >= 1.0 || x == 0.0 {
        round6(x)
    } else {
        let scale = 10f64.powi(6 - x.abs().log10().floor() as i32 - 1);
        (x * scale).round() / scale
    }
}

fn api_json<T: serde::Serialize>(access: Access, body: T) -> Response {
    ([(header::CACHE_CONTROL, cache_control(access))], Json(body)).into_response()
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const CHAOS: &str = "Metadata/Items/Currency/CurrencyRerollRare";
    const DIVINE: &str = "Metadata/Items/Currency/CurrencyModValues";
    const EXALT: &str = "Metadata/Items/Currency/CurrencyAddModToRare";

    fn dict() -> serde_json::Value {
        serde_json::Value::Object(serde_json::Map::new())
    }

    fn json_dict(pairs: &[(&str, i64)]) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for (k, v) in pairs {
            map.insert((*k).to_string(), serde_json::Value::from(*v));
        }
        serde_json::Value::Object(map)
    }

    /// One chaos market: `item` priced between `chaos_lo` and `chaos_hi` chaos,
    /// with `volume` of the item traded.
    fn market(
        league: &str,
        item: &str,
        chaos_lo: i64,
        chaos_hi: i64,
        volume: i64,
    ) -> serde_json::Value {
        serde_json::json!({
            "league": league,
            "market_id": format!("{CHAOS}|{item}"),
            "market_pair": [CHAOS, item],
            "volume_traded": json_dict(&[(CHAOS, volume * chaos_lo), (item, volume)]),
            "lowest_ratio": json_dict(&[(CHAOS, chaos_lo), (item, 1)]),
            "highest_ratio": json_dict(&[(CHAOS, chaos_hi), (item, 1)]),
        })
    }

    fn record(store: &mut ExchangeStore, hour: i64, markets: Vec<serde_json::Value>) {
        let page = serde_json::from_value(serde_json::json!({
            "next_change_id": hour + HOUR,
            "markets": markets,
        }))
        .unwrap();
        store.record_hour(hour, &page, 1, "hash").unwrap();
    }

    fn store_with_one_hour() -> ExchangeStore {
        let mut store = ExchangeStore::open_memory().unwrap();
        let page = serde_json::from_value(serde_json::json!({
            "next_change_id": HOUR,
            "markets": [{
                "league": "Covens",
                "market_id": format!("{CHAOS}|{DIVINE}"),
                "market_pair": [CHAOS, DIVINE],
                "volume_traded": dict(),
                "lowest_ratio": json_dict(&[(CHAOS, 850), (DIVINE, 1)]),
                "highest_ratio": json_dict(&[(CHAOS, 850), (DIVINE, 1)]),
            }]
        }))
        .unwrap();
        store.record_hour(0, &page, 1, "hash").unwrap();
        store
    }

    /// `n` consecutive hours of one Covens chaos/divine market, ending at
    /// `(n - 1) * HOUR`.
    fn store_with_hours(n: i64) -> ExchangeStore {
        let mut store = ExchangeStore::open_memory().unwrap();
        for h in 0..n {
            record(
                &mut store,
                h * HOUR,
                vec![market("Covens", DIVINE, 150, 170, 10)],
            );
        }
        store
    }

    async fn get(store: ExchangeStore, uri: &str) -> (StatusCode, Response) {
        get_with(store, Realm::Poe1, "/v1", uri).await
    }

    async fn get_with(
        store: ExchangeStore,
        realm: Realm,
        api_prefix: &str,
        uri: &str,
    ) -> (StatusCode, Response) {
        let app = Arc::new(App::new(
            store,
            Arc::new(AtomicU64::new(0)),
            0,
            realm,
            api_prefix.to_string(),
            None,
            None,
        ));
        let response = router(app, Access::Public)
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        (response.status(), response)
    }

    async fn body(response: Response) -> Vec<u8> {
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    async fn get_json(store: ExchangeStore, uri: &str) -> (StatusCode, serde_json::Value) {
        let (status, response) = get(store, uri).await;
        let bytes = body(response).await;
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn prices_defaults_to_24_newest_hours() {
        let (status, json) = get_json(store_with_hours(30), "/v1/prices").await;
        assert_eq!(status, StatusCode::OK);
        let newest = 29 * HOUR;
        assert_eq!(json["league"], "Covens");
        assert_eq!(json["hours"], 24);
        assert_eq!(json["newest_hour"], newest);
        assert_eq!(json["from"], newest - 23 * HOUR);
        assert_eq!(json["to"], newest);
        let points = json["items"][0]["points"].as_array().unwrap();
        assert_eq!(points.len(), 24);
        assert_eq!(points[0]["hour"], newest);
        assert_eq!(points[23]["hour"], newest - 23 * HOUR);
    }

    #[tokio::test]
    async fn prices_carries_low_mid_high_and_volume() {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(&mut store, 0, vec![market("Covens", DIVINE, 160, 170, 35)]);
        let (status, json) = get_json(store, "/v1/prices?hours=1").await;
        assert_eq!(status, StatusCode::OK);
        let point = &json["items"][0]["points"][0];
        assert_eq!(json["items"][0]["item"], DIVINE);
        assert_eq!(point["low"], 160.0);
        assert_eq!(point["chaos"], 165.0);
        assert_eq!(point["high"], 170.0);
        assert_eq!(point["volume"], 35);
    }

    #[tokio::test]
    async fn prices_rejects_hours_outside_the_range() {
        for uri in [
            "/v1/prices?hours=0",
            "/v1/prices?hours=169",
            "/v1/prices?hours=abc",
        ] {
            let (status, json) = get_json(store_with_hours(2), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert!(json["error"].is_string(), "{uri}: {json}");
        }
    }

    #[tokio::test]
    async fn prices_hides_private_leagues() {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![
                market("Covens", DIVINE, 160, 170, 35),
                market("Test (PL123)", DIVINE, 160, 170, 35),
            ],
        );
        let (status, json) = get_json(store, "/v1/prices?league=Test%20(PL123)").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json["error"], "unknown league");
        let (status, _) = get_json(store_with_hours(1), "/v1/prices?league=Nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    fn store_with_two_items() -> ExchangeStore {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![
                market("Covens", DIVINE, 160, 170, 35),
                market("Covens", EXALT, 10, 12, 400),
            ],
        );
        store
    }

    #[tokio::test]
    async fn prices_filters_to_one_item() {
        let (_, all) = get_json(store_with_two_items(), "/v1/prices").await;
        assert_eq!(all["items"].as_array().unwrap().len(), 2);

        let uri = format!("/v1/prices?item={EXALT}");
        let (status, one) = get_json(store_with_two_items(), &uri).await;
        assert_eq!(status, StatusCode::OK);
        let items = one["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["item"], EXALT);

        let (status, none) = get_json(store_with_two_items(), "/v1/prices?item=Nope").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(none["items"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn api_responses_are_cacheable_for_a_minute() {
        let (_, response) = get(store_with_hours(1), "/v1/leagues").await;
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=60"
        );
    }

    #[tokio::test]
    async fn leagues_excludes_private_leagues() {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![
                market("Covens", DIVINE, 160, 170, 35),
                market("Puzzle (PL1)", DIVINE, 160, 170, 35),
            ],
        );
        let (status, json) = get_json(store, "/v1/leagues").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json["leagues"],
            serde_json::json!([{"league": "Covens", "markets": 1}])
        );
    }

    #[test]
    fn private_league_names_are_recognised() {
        for name in [
            "Progress and Poverty (PL87708)",
            "Poverty League Bargain (PL88132)",
            "No scarabs oops (PL87702)",
            "Puzzle (PL1)",
        ] {
            assert!(!is_public_league(name), "{name}");
        }
        for name in [
            "Covens",
            "Hardcore Covens",
            "HC Ruthless Covens",
            "Standard",
            "Phrecia 2.0",
            "Odd (PL)",
            "Odd (PLx1)",
        ] {
            assert!(is_public_league(name), "{name}");
        }
    }

    #[tokio::test]
    async fn metrics_are_still_served() {
        let (status, response) = get(store_with_one_hour(), "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; version=0.0.4"
        );
        let text = String::from_utf8(body(response).await).unwrap();
        assert!(
            text.contains("poe_exchange_hours{realm=\"poe1\"} 1"),
            "{text}"
        );
    }

    /// Standard is busier, so it sorts first; the realm's own league still wins
    /// the default.
    fn store_with_poe2_leagues() -> ExchangeStore {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![
                market("Standard", DIVINE, 160, 170, 35),
                market("Standard", EXALT, 10, 12, 400),
                market("Conquerors of Wraeclast", DIVINE, 160, 170, 35),
            ],
        );
        store
    }

    async fn json_of(response: Response) -> serde_json::Value {
        serde_json::from_slice(&body(response).await).unwrap()
    }

    #[tokio::test]
    async fn poe2_league_is_the_default_under_its_prefix() {
        let (status, response) = get_with(
            store_with_poe2_leagues(),
            Realm::Poe2,
            "/v1/poe2",
            "/v1/poe2/prices?hours=1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(response).await["league"], "Conquerors of Wraeclast");

        // The same data under PoE1 falls back to the busiest league.
        let (status, response) = get(store_with_poe2_leagues(), "/v1/prices?hours=1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(response).await["league"], "Standard");
    }

    #[tokio::test]
    async fn routes_live_only_under_the_configured_prefix() {
        let (status, _) = get(store_with_one_hour(), "/v1/poe2/leagues").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = get_with(
            store_with_one_hour(),
            Realm::Poe2,
            "/v1/poe2",
            "/v1/leagues",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, response) = get_with(
            store_with_one_hour(),
            Realm::Poe2,
            "/v1/poe2",
            "/v1/poe2/leagues",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json_of(response).await["leagues"],
            serde_json::json!([{"league": "Covens", "markets": 1}])
        );
    }

    #[tokio::test]
    async fn healthz_is_ok_after_a_recent_write() {
        // A catch-up that is still behind the live edge is healthy as long as it
        // keeps writing, which is what keeps the liveness probe from restarting
        // the pod mid-backfill.
        let (status, response) = get(store_with_one_hour(), "/healthz").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body(response).await, b"ok\n");
    }

    #[tokio::test]
    async fn healthz_is_stale_before_anything_is_stored() {
        let (status, response) = get(ExchangeStore::open_memory().unwrap(), "/healthz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body(response).await, b"stale\n");
    }

    /// One market with the item first and chaos second: the order GGG uses
    /// whenever the item's id sorts before chaos.
    fn market_item_first(league: &str, item: &str, chaos: i64, volume: i64) -> serde_json::Value {
        serde_json::json!({
            "league": league,
            "market_id": format!("{item}|{CHAOS}"),
            "market_pair": [item, CHAOS],
            "volume_traded": json_dict(&[(item, volume), (CHAOS, volume * chaos)]),
            "lowest_ratio": json_dict(&[(item, 1), (CHAOS, chaos)]),
            "highest_ratio": json_dict(&[(item, 1), (CHAOS, chaos)]),
        })
    }

    #[tokio::test]
    async fn history_is_hourly_and_oldest_first() {
        let (status, json) = get_json(
            store_with_hours(30),
            &format!("/v1/history?item={DIVINE}&range=24h"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let newest = 29 * HOUR;
        assert_eq!(json["item"], DIVINE);
        assert_eq!(json["item_name"], "Divine Orb");
        assert_eq!(json["item_short"], "divine");
        assert_eq!(json["league"], "Covens");
        assert_eq!(json["range"], "24h");
        assert_eq!(json["bucket"], "hour");
        let points = json["points"].as_array().unwrap();
        assert_eq!(points.len(), 24);
        assert_eq!(points[0]["hour"], newest - 23 * HOUR);
        assert_eq!(points[23]["hour"], newest);
        assert_eq!(points[0]["chaos"], 160.0);
    }

    #[tokio::test]
    async fn history_defaults_to_a_week() {
        let (_, json) =
            get_json(store_with_hours(200), &format!("/v1/history?item={DIVINE}")).await;
        assert_eq!(json["range"], "7d");
        assert_eq!(json["points"].as_array().unwrap().len(), 168);
    }

    #[tokio::test]
    async fn history_needs_an_item_and_a_known_range() {
        for uri in [
            "/v1/history".to_string(),
            "/v1/history?item=".to_string(),
            format!("/v1/history?item={DIVINE}&range=1y"),
            format!("/v1/history?item={DIVINE}&quote={DIVINE}"),
            format!("/v1/history?item={DIVINE}&quote="),
            format!("/v1/history?item={DIVINE}&bucket=week"),
            format!("/v1/history?item={DIVINE}&unit="),
            format!("/v1/history?item={DIVINE}&unit={CHAOS}"),
            format!("/v1/history?item={DIVINE}&quote={EXALT}&unit={EXALT}"),
            format!("/v1/history?item={DIVINE}&markets="),
            format!("/v1/history?item={DIVINE}&markets={CHAOS}"),
            format!("/v1/history?item={DIVINE}&markets={DIVINE}"),
            format!("/v1/history?item={DIVINE}&markets={EXALT},{EXALT}"),
            format!("/v1/history?item={DIVINE}&markets=a,b,c,d,e"),
            format!("/v1/history?item={DIVINE}&quote={EXALT}&markets=a"),
        ] {
            let (status, json) = get_json(store_with_hours(2), &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert!(json["error"].is_string(), "{uri}: {json}");
        }
    }

    #[tokio::test]
    async fn history_of_everything_is_daily_past_a_month() {
        // 32 whole days of hourly points: past the 30-day hourly span.
        let (status, json) = get_json(
            store_with_hours(32 * 24),
            &format!("/v1/history?item={DIVINE}&range=all"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["bucket"], "day");
        let points = json["points"].as_array().unwrap();
        assert_eq!(points.len(), 32);
        assert_eq!(points[1]["hour"], DAY);
        assert_eq!(points[1]["low"], 150.0);
        assert_eq!(points[1]["chaos"], 160.0);
        assert_eq!(points[1]["high"], 170.0);
        assert_eq!(points[1]["volume"], 240);
        // market() trades every unit at the low end: 150 chaos each.
        assert_eq!(points[1]["vwap"], 150.0);
    }

    #[tokio::test]
    async fn history_of_a_short_life_stays_hourly() {
        let (_, json) = get_json(
            store_with_hours(48),
            &format!("/v1/history?item={DIVINE}&range=all"),
        )
        .await;
        assert_eq!(json["bucket"], "hour");
        assert_eq!(json["points"].as_array().unwrap().len(), 48);
    }

    #[tokio::test]
    async fn history_prices_an_item_in_another_quote() {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![
                market("Covens", EXALT, 100, 100, 10),
                // 1 exalt for 3 divines on both ends, 10 exalts traded.
                serde_json::json!({
                    "league": "Covens",
                    "market_id": format!("{DIVINE}|{EXALT}"),
                    "market_pair": [DIVINE, EXALT],
                    "volume_traded": json_dict(&[(DIVINE, 30), (EXALT, 10)]),
                    "lowest_ratio": json_dict(&[(DIVINE, 3), (EXALT, 1)]),
                    "highest_ratio": json_dict(&[(DIVINE, 3), (EXALT, 1)]),
                }),
            ],
        );
        let (status, json) = get_json(
            store,
            &format!("/v1/history?item={EXALT}&quote={DIVINE}&range=24h"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["quote"], DIVINE);
        assert_eq!(json["unit"], DIVINE);
        let points = json["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["chaos"], 3.0);
        assert_eq!(points[0]["volume"], 10);
        assert_eq!(points[0]["vwap"], 3.0);
    }

    #[tokio::test]
    async fn history_quotes_chaos_by_default() {
        let (_, json) = get_json(
            store_with_hours(2),
            &format!("/v1/history?item={DIVINE}&range=24h"),
        )
        .await;
        assert_eq!(json["quote"], CHAOS);
        assert_eq!(json["unit"], CHAOS);
        assert_eq!(json["markets"], serde_json::json!([]));
        assert_eq!(json["points"][0]["chaos"], 160.0);
        assert!(json["points"][0].get("markets").is_none());

        // A market that reported no volume has a price but no weighted one.
        let (_, json) = get_json(
            store_with_one_hour(),
            &format!("/v1/history?item={DIVINE}&range=24h"),
        )
        .await;
        assert_eq!(json["points"][0]["chaos"], 850.0);
        assert!(json["points"][0]["vwap"].is_null());
    }

    #[tokio::test]
    async fn history_bucket_can_be_forced_either_way() {
        let (_, json) = get_json(
            store_with_hours(48),
            &format!("/v1/history?item={DIVINE}&range=7d&bucket=day"),
        )
        .await;
        assert_eq!(json["bucket"], "day");
        assert_eq!(json["points"].as_array().unwrap().len(), 2);

        let (_, json) = get_json(
            store_with_hours(32 * 24),
            &format!("/v1/history?item={DIVINE}&range=all&bucket=hour"),
        )
        .await;
        assert_eq!(json["bucket"], "hour");
        assert_eq!(json["points"].as_array().unwrap().len(), 32 * 24);
    }

    const ITEM: &str = "Metadata/Items/Currency/CurrencyRerollRare2";

    /// `item` traded for divines: `per_divine` items to one divine on both
    /// ends of the band, `item_volume` items traded.
    fn divine_market(item: &str, per_divine: i64, item_volume: i64) -> serde_json::Value {
        serde_json::json!({
            "league": "Covens",
            "market_id": format!("{DIVINE}|{item}"),
            "market_pair": [DIVINE, item],
            "volume_traded": json_dict(&[(DIVINE, item_volume / per_divine), (item, item_volume)]),
            "lowest_ratio": json_dict(&[(DIVINE, 1), (item, per_divine)]),
            "highest_ratio": json_dict(&[(DIVINE, 1), (item, per_divine)]),
        })
    }

    /// Three hours: the divine's chaos market trades in hours 0 and 1, the
    /// item's divine market in hours 0 and 2, its chaos market in all three.
    fn store_for_joins() -> ExchangeStore {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![
                market("Covens", DIVINE, 100, 100, 10),
                market("Covens", ITEM, 10, 10, 50),
                divine_market(ITEM, 8, 80),
            ],
        );
        record(
            &mut store,
            HOUR,
            vec![
                market("Covens", DIVINE, 200, 200, 10),
                market("Covens", ITEM, 10, 10, 50),
            ],
        );
        record(
            &mut store,
            2 * HOUR,
            vec![
                market("Covens", ITEM, 10, 10, 50),
                divine_market(ITEM, 8, 80),
            ],
        );
        store
    }

    #[tokio::test]
    async fn history_converts_each_hour_with_that_hours_rate() {
        let (status, json) = get_json(
            store_for_joins(),
            &format!("/v1/history?item={ITEM}&range=24h&unit={DIVINE}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["unit"], DIVINE);
        let points = json["points"].as_array().unwrap();
        // Hour 2 has no divine rate of its own: it is dropped, not priced
        // with hour 1's.
        assert_eq!(points.len(), 2, "{json}");
        assert_eq!(points[0]["hour"], 0);
        assert_eq!(points[0]["chaos"], 0.1);
        assert_eq!(points[0]["vwap"], 0.1);
        assert_eq!(points[1]["hour"], HOUR);
        assert_eq!(points[1]["chaos"], 0.05);
    }

    #[tokio::test]
    async fn history_joins_each_market_onto_the_same_hour() {
        let (status, json) = get_json(
            store_for_joins(),
            &format!("/v1/history?item={ITEM}&range=24h&markets={DIVINE}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["markets"], serde_json::json!([DIVINE]));
        let points = json["points"].as_array().unwrap();
        assert_eq!(points.len(), 3);
        // 1/8 divine at hour 0's 100 chaos.
        assert_eq!(points[0]["markets"][0]["price"], 12.5);
        assert_eq!(points[0]["markets"][0]["volume"], 80);
        // No divine market for the item in hour 1.
        assert!(points[1]["markets"][0].is_null());
        // A divine market in hour 2 but no divine rate that hour.
        assert!(points[2]["markets"][0].is_null());

        // In divines the divine market reads as its own rate, still joined
        // only where the divine's chaos rate exists.
        let (_, json) = get_json(
            store_for_joins(),
            &format!("/v1/history?item={ITEM}&range=24h&unit={DIVINE}&markets={DIVINE}"),
        )
        .await;
        let points = json["points"].as_array().unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0]["markets"][0]["price"], 0.125);
        assert!(points[1]["markets"][0].is_null());
    }

    #[tokio::test]
    async fn history_days_weigh_joined_hours_not_daily_rates() {
        let mut store = ExchangeStore::open_memory().unwrap();
        // Hour 0: 1/8 divine at 100 chaos = 12.5 chaos, 80 items.
        record(
            &mut store,
            0,
            vec![
                market("Covens", DIVINE, 100, 100, 10),
                market("Covens", ITEM, 10, 10, 50),
                divine_market(ITEM, 8, 80),
            ],
        );
        // Hour 1: 1/4 divine at 200 chaos = 50 chaos, 40 items.
        record(
            &mut store,
            HOUR,
            vec![
                market("Covens", DIVINE, 200, 200, 30),
                market("Covens", ITEM, 10, 10, 50),
                divine_market(ITEM, 4, 40),
            ],
        );
        let (_, json) = get_json(
            store,
            &format!("/v1/history?item={ITEM}&range=24h&bucket=day&markets={DIVINE}"),
        )
        .await;
        let points = json["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        // (12.5 * 80 + 50 * 40) / 120. The day's divine rate (175) times the
        // day's divine price (20 / 120) would say 29.17.
        assert_eq!(points[0]["markets"][0]["price"], 25.0);
        assert_eq!(points[0]["markets"][0]["volume"], 120);
    }

    #[test]
    fn converted_prices_keep_six_significant_digits() {
        assert_eq!(round_price(0.000_111_234_567), 0.000_111_235);
        assert_eq!(round_price(0.5), 0.5);
        assert_eq!(round_price(1_234.567_891_23), 1_234.567_891);
        assert_eq!(round_price(0.0), 0.0);
    }

    #[tokio::test]
    async fn history_finds_markets_with_chaos_on_either_side() {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![market_item_first("Covens", EXALT, 12, 5)],
        );
        let (_, json) = get_json(store, &format!("/v1/history?item={EXALT}&range=24h")).await;
        let points = json["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["chaos"], 12.0);
        assert_eq!(points[0]["volume"], 5);
    }

    /// A week and an hour of Divine at `100 + hours` chaos, so every change
    /// and bucket has a known answer, plus an Exalt seen only in the newest
    /// hour.
    fn store_for_overview() -> ExchangeStore {
        let mut store = ExchangeStore::open_memory().unwrap();
        for h in 0..=168 {
            let mut markets = vec![market("Covens", DIVINE, 100 + h, 100 + h, 10)];
            if h == 168 {
                markets.push(market("Covens", EXALT, 12, 12, 7));
            }
            record(&mut store, h * HOUR, markets);
        }
        store
    }

    #[tokio::test]
    async fn overview_summarises_each_item() {
        let (status, json) = get_json(store_for_overview(), "/v1/overview").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["league"], "Covens");
        assert_eq!(json["newest_hour"], 168 * HOUR);
        assert_eq!(json["spark_bucket"], 6 * HOUR);
        let items = json["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);

        let divine = items.iter().find(|i| i["item"] == DIVINE).unwrap();
        assert_eq!(divine["name"], "Divine Orb");
        assert_eq!(divine["short"], "divine");
        assert_eq!(divine["hour"], 168 * HOUR);
        assert_eq!(divine["chaos"], 268.0);
        assert_eq!(divine["volume_24h"], 240);
        assert_eq!(divine["change_24h"], round6(268.0 / 244.0 - 1.0));
        assert_eq!(divine["change_7d"], round6(268.0 / 100.0 - 1.0));
        let spark = divine["spark"].as_array().unwrap();
        assert_eq!(spark.len(), 28);
        // First bucket: hours 1..=6, prices 101..=106.
        assert_eq!(spark[0], 103.5);
        // Last bucket: hours 163..=168, prices 263..=268.
        assert_eq!(spark[27], 265.5);

        // Seen once: a price and volume, but nothing to compare against.
        let exalt = items.iter().find(|i| i["item"] == EXALT).unwrap();
        assert_eq!(exalt["chaos"], 12.0);
        assert_eq!(exalt["volume_24h"], 7);
        assert!(exalt["change_24h"].is_null());
        assert!(exalt["change_7d"].is_null());
        let spark = exalt["spark"].as_array().unwrap();
        assert!(spark[..27].iter().all(serde_json::Value::is_null));
        assert_eq!(spark[27], 12.0);
    }

    #[tokio::test]
    async fn overview_hides_private_leagues() {
        let (status, json) = get_json(store_for_overview(), "/v1/overview?league=Nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json["error"], "unknown league");
    }

    #[tokio::test]
    async fn overview_carries_poe2_gold_fees_only() {
        let mut store = store_with_poe2_leagues();
        record(
            &mut store,
            HOUR,
            vec![
                market("Standard", DIVINE, 160, 170, 35),
                market("Standard", EXALT, 10, 12, 400),
                market("Standard", "Metadata/Items/Currency/NotInTheTable", 1, 1, 1),
            ],
        );
        let (status, response) = get_with(
            store,
            Realm::Poe2,
            "/v1/poe2",
            "/v1/poe2/overview?league=Standard",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        let fee = |item: &str| {
            json["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["item"] == item)
                .unwrap()["gold_fee"]
                .clone()
        };
        assert_eq!(fee(DIVINE), 800);
        assert_eq!(fee(EXALT), 120);
        assert!(fee("Metadata/Items/Currency/NotInTheTable").is_null());

        // PoE1's exchange fees are not known.
        let (status, json) =
            get_json(store_with_poe2_leagues(), "/v1/overview?league=Standard").await;
        assert_eq!(status, StatusCode::OK);
        let items = json["items"].as_array().unwrap();
        assert!(!items.is_empty());
        assert!(items.iter().all(|i| i["gold_fee"].is_null()));
    }

    #[test]
    fn gold_fee_table_parses_and_covers_the_base_orbs() {
        assert!(GOLD_FEES.len() > 700);
        assert!(GOLD_FEES.values().all(|&g| g > 0));
        assert_eq!(gold_fee(Realm::Poe2, CHAOS), Some(160));
        assert_eq!(gold_fee(Realm::Poe1, CHAOS), None);
    }

    #[tokio::test]
    async fn overview_is_rebuilt_when_an_hour_lands() {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(&mut store, 0, vec![market("Covens", DIVINE, 100, 100, 1)]);
        let app = Arc::new(App::new(
            store,
            Arc::new(AtomicU64::new(0)),
            0,
            Realm::Poe1,
            "/v1".to_string(),
            None,
            None,
        ));
        let fetch = |app: Shared| async move {
            let response = router(app, Access::Public)
                .oneshot(Request::get("/v1/overview").body(Body::empty()).unwrap())
                .await
                .unwrap();
            json_of(response).await
        };
        assert_eq!(fetch(Arc::clone(&app)).await["items"][0]["chaos"], 100.0);
        // A new hour invalidates the cached body.
        {
            let mut writer = app.store.lock().unwrap();
            record(
                &mut writer,
                HOUR,
                vec![market("Covens", DIVINE, 120, 120, 1)],
            );
        }
        let json = fetch(Arc::clone(&app)).await;
        assert_eq!(json["newest_hour"], HOUR);
        assert_eq!(json["items"][0]["chaos"], 120.0);
    }

    #[tokio::test]
    async fn the_page_is_served_at_the_root_with_a_strict_policy() {
        let (status, response) = get(store_with_one_hour(), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .to_string();
        assert!(csp.contains("script-src 'self'"), "{csp}");
        let html = String::from_utf8(body(response).await).unwrap();
        let versioned = format!("/assets/app.js?v={ASSET_VERSION:016x}");
        assert!(html.contains(&versioned), "{html}");
        assert!(!html.contains("{{v}}"), "{html}");

        for (path, content_type) in [
            ("/assets/app.js", "text/javascript; charset=utf-8"),
            ("/assets/app.css", "text/css; charset=utf-8"),
            (
                "/assets/uPlot.iife.min.js",
                "text/javascript; charset=utf-8",
            ),
            ("/assets/uPlot.min.css", "text/css; charset=utf-8"),
        ] {
            let (status, response) = get(store_with_one_hour(), path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                content_type,
                "{path}"
            );
        }
        let (status, _) = get(store_with_one_hour(), "/assets/../Cargo.toml").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = get(store_with_one_hour(), "/assets/nope.js").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn median_handles_odd_even_and_empty() {
        assert_eq!(median(vec![3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(vec![4.0, 1.0, 3.0, 2.0]), Some(2.5));
        assert_eq!(median(vec![]), None);
    }

    // ---- market list, pair pages and captured books ----------------------

    const POE2_LEAGUE: &str = "Conquerors of Wraeclast";

    fn books_app(store: ExchangeStore, books: Option<BookStore>, delay: Option<u64>) -> Shared {
        Arc::new(App::new(
            store,
            Arc::new(AtomicU64::new(0)),
            0,
            Realm::Poe2,
            "/v1/poe2".to_string(),
            books,
            delay,
        ))
    }

    async fn get_access(app: Shared, access: Access, uri: &str) -> (StatusCode, Response) {
        let response = router(app, access)
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        (response.status(), response)
    }

    async fn post_json(
        app: Shared,
        access: Access,
        uri: &str,
        body: serde_json::Value,
    ) -> (StatusCode, Response) {
        let request = Request::post(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router(app, access).oneshot(request).await.unwrap();
        (response.status(), response)
    }

    fn test_book(id: &str, want: &str, have: &str, captured_ms: i64) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "version": "0.1.0",
            "ts_ms": captured_ms,
            "market": {"want": want, "have": have},
            "book": {
                "market_ratio": null,
                "unparsed_rows": 0,
                "available": [{"ratio": [1, 27.40], "stock": 50, "row": 0, "beyond": false}],
                "competing": [{"ratio": [1, 27.38], "stock": 1533, "row": 0, "beyond": false}],
            },
            "reads": 1,
            "frame": null,
        })
    }

    fn pair_market(league: &str, item: &str) -> serde_json::Value {
        serde_json::json!({
            "league": league,
            "market_id": format!("{CHAOS}|{item}"),
            "market_pair": [CHAOS, item],
            "volume_traded": json_dict(&[(CHAOS, 10), (item, 1)]),
            "lowest_ratio": json_dict(&[(CHAOS, 10), (item, 1)]),
            "highest_ratio": json_dict(&[(CHAOS, 10), (item, 1)]),
        })
    }

    fn poe2_store() -> ExchangeStore {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![
                market(POE2_LEAGUE, DIVINE, 160, 170, 35),
                market("Standard", EXALT, 10, 12, 400),
            ],
        );
        store
    }

    #[tokio::test]
    async fn markets_and_pair_routes_answer() {
        let app = books_app(poe2_store(), None, None);
        let (status, response) = get_access(
            app.clone(),
            Access::Public,
            "/v1/poe2/markets?league=Conquerors%20of%20Wraeclast",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=60"
        );
        let json = json_of(response).await;
        assert_eq!(json["league"], POE2_LEAGUE);
        assert_eq!(json["book_delay_s"], serde_json::Value::Null);
        let markets = json["markets"].as_array().unwrap();
        assert_eq!(markets.len(), 1);
        assert_eq!(markets[0]["base"], DIVINE);
        assert_eq!(markets[0]["quote"], CHAOS);
        assert_eq!(markets[0]["base_name"], "Divine Orb");
        assert_eq!(markets[0]["quote_name"], "Chaos Orb");
        assert_eq!(markets[0]["base_short"], "divine");
        assert_eq!(markets[0]["quote_short"], "chaos");
        assert_eq!(markets[0]["price"], 160.0);
        assert_eq!(markets[0]["volume_24h"], 35);
        assert_eq!(markets[0]["volume_quote_24h"], 5600);
        assert_eq!(markets[0]["value_24h"], 5600.0);
        assert!(markets[0]["book"].is_null());
        assert!(markets[0].get("market_id").is_none());

        let (status, response) = get_access(
            app.clone(),
            Access::Internal,
            "/v1/poe2/markets?league=Conquerors%20of%20Wraeclast",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");

        let uri = format!(
            "/v1/poe2/market?league=Conquerors%20of%20Wraeclast&base={DIVINE}&quote={CHAOS}&range=24h"
        );
        let (status, response) = get_access(app.clone(), Access::Public, &uri).await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        assert_eq!(json["league"], POE2_LEAGUE);
        assert_eq!(json["base"], DIVINE);
        assert_eq!(json["quote"], CHAOS);
        assert_eq!(json["base_name"], "Divine Orb");
        assert_eq!(json["quote_name"], "Chaos Orb");
        assert_eq!(json["base_short"], "divine");
        assert_eq!(json["quote_short"], "chaos");
        assert_eq!(json["base_gold_fee"], 800);
        assert_eq!(json["quote_gold_fee"], 160);
        assert_eq!(json["range"], "24h");
        assert_eq!(json["bucket"], "hour");
        assert_eq!(json["points"][0]["price"], 160.0);
        assert_eq!(json["points"][0]["volume"], 35);
        assert_eq!(json["book_tops"], serde_json::json!([]));

        for uri in [
            "/v1/poe2/market?base=a&quote=a",
            "/v1/poe2/market?base=a",
            "/v1/poe2/market?quote=a",
            "/v1/poe2/book?base=a&quote=a",
            "/v1/poe2/book?lemma=1",
        ] {
            let (status, _) = get_access(app.clone(), Access::Public, uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }

        let uri =
            format!("/v1/poe2/book?league=Conquerors%20of%20Wraeclast&base={DIVINE}&quote={CHAOS}");
        let (status, response) = get_access(app.clone(), Access::Public, &uri).await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        assert_eq!(json["base"], DIVINE);
        assert_eq!(json["quote"], CHAOS);
        assert!(json["book"].is_null());
        assert!(json["book_delay_s"].is_null());

        // No books database: there is nothing to post to.
        let (status, _) =
            post_json(app, Access::Public, "/v1/poe2/books", serde_json::json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn captured_books_are_delayed_publicly_and_immediate_internally() {
        let app = books_app(
            poe2_store(),
            Some(BookStore::open_memory().unwrap()),
            Some(900),
        );
        let now_ms = crate::store::unix_now() * 1000;
        let recent_ms = now_ms - 5 * 60_000;
        let older_ms = now_ms - 16 * 60_000;
        let recent_body = serde_json::json!({
            "league": POE2_LEAGUE,
            "books": [test_book("recent", "Divine Orb", "Chaos Orb", recent_ms)],
        });
        let (status, response) =
            post_json(app.clone(), Access::Internal, "/v1/poe2/books", recent_body).await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        assert_eq!(json["results"][0]["status"], "stored");

        // The public listener accepts uploads too, with the same validation.
        let older_body = serde_json::json!({
            "league": POE2_LEAGUE,
            "books": [test_book("older", "Divine Orb", "Chaos Orb", older_ms)],
        });
        let (status, response) = post_json(
            app.clone(),
            Access::Public,
            "/v1/poe2/books",
            older_body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        assert_eq!(json["results"][0]["status"], "stored");
        let (status, response) =
            post_json(app.clone(), Access::Public, "/v1/poe2/books", older_body).await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        assert_eq!(json["results"][0]["status"], "duplicate");

        let uri =
            format!("/v1/poe2/book?league=Conquerors%20of%20Wraeclast&base={DIVINE}&quote={CHAOS}");
        let (status, response) = get_access(app.clone(), Access::Public, &uri).await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        assert_eq!(json["book_delay_s"], 900);
        assert_eq!(json["book"]["captured_at_ms"], older_ms);
        assert_eq!(json["book"]["best_bid"], 27.38);
        assert_eq!(json["book"]["best_ask"], 27.4);
        assert_eq!(json["book"]["asks"][0]["stock"], 50);
        assert_eq!(json["book"]["bids"][0]["stock"], 1533);

        let (status, response) = get_access(app.clone(), Access::Internal, &uri).await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        assert_eq!(json["book_delay_s"], 0);
        assert_eq!(json["book"]["captured_at_ms"], recent_ms);

        // The list carries the same visible top and delay.
        let markets_uri = "/v1/poe2/markets?league=Conquerors%20of%20Wraeclast";
        let (_, response) = get_access(app.clone(), Access::Public, markets_uri).await;
        let json = json_of(response).await;
        assert_eq!(json["book_delay_s"], 900);
        assert_eq!(json["markets"][0]["book"]["captured_at_ms"], older_ms);
        assert_eq!(json["markets"][0]["book"]["best_ask"], 27.4);
        let (_, response) = get_access(app.clone(), Access::Internal, markets_uri).await;
        let json = json_of(response).await;
        assert_eq!(json["book_delay_s"], 0);
        assert_eq!(json["markets"][0]["book"]["captured_at_ms"], recent_ms);
    }

    #[tokio::test]
    async fn a_batch_stores_good_lines_and_reports_rejections() {
        let mut store = ExchangeStore::open_memory().unwrap();
        record(
            &mut store,
            0,
            vec![
                market(POE2_LEAGUE, DIVINE, 160, 170, 35),
                pair_market(POE2_LEAGUE, "Metadata/Items/Pinnacle/PinnacleKey3"),
            ],
        );
        let app = books_app(store, Some(BookStore::open_memory().unwrap()), None);
        let now_ms = crate::store::unix_now() * 1000;
        let mut empty_levels = test_book("bad", "Divine Orb", "Chaos Orb", now_ms - 60_000);
        empty_levels["book"]["available"] = serde_json::json!([]);
        empty_levels["book"]["competing"] = serde_json::json!([]);
        let payload = serde_json::json!({
            "league": POE2_LEAGUE,
            "books": [
                test_book("one", "Divine Orb", "Chaos Orb", now_ms - 60_000),
                empty_levels,
                test_book("one", "Divine Orb", "Chaos Orb", now_ms - 60_000),
                test_book("two", "Not An Item", "Chaos Orb", now_ms - 60_000),
                test_book("three", "Weathered Crisis Fragment", "Chaos Orb", now_ms - 60_000),
                serde_json::json!("not an object"),
            ],
        });
        let (status, response) =
            post_json(app.clone(), Access::Internal, "/v1/poe2/books", payload).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let json = json_of(response).await;
        let results = json["results"].as_array().unwrap();
        assert_eq!(results.len(), 6);
        assert_eq!(results[0]["status"], "stored");
        assert_eq!(results[0]["id"], "one");
        assert!(results[0]["reason"].is_null());
        assert_eq!(results[1]["status"], "rejected");
        assert_eq!(results[1]["id"], "bad");
        assert_eq!(results[1]["reason"], "bad_levels");
        assert_eq!(results[2]["status"], "duplicate");
        assert_eq!(results[2]["id"], "one");
        assert_eq!(results[3]["status"], "rejected");
        assert_eq!(results[3]["reason"], "unknown_item");
        // Only PinnacleKey3 traded, so the name resolves to it.
        assert_eq!(results[4]["status"], "stored");
        assert_eq!(results[4]["id"], "three");
        assert_eq!(results[5]["status"], "rejected");
        assert!(results[5]["id"].is_null());
        assert_eq!(results[5]["reason"], "malformed");

        // Two stored rows: the duplicate did not add one.
        let (snapshots, last_ms) = app
            .books
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .newest()
            .unwrap();
        assert_eq!(snapshots, 2);
        assert!(last_ms > 0);

        // Metrics carry the books gauges and the rejection counter.
        let (status, response) = get_access(app.clone(), Access::Public, "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(body(response).await).unwrap();
        assert!(
            text.contains("poe_book_snapshots{realm=\"poe2\"} 2\n"),
            "{text}"
        );
        assert!(
            text.contains("poe_book_rejected_total{realm=\"poe2\"} 3\n"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "poe_book_last_captured_timestamp_seconds{{realm=\"poe2\"}} {}\n",
                last_ms / 1000
            )),
            "{text}"
        );

        // Once the second Crisis Fragment id trades in the same league, the
        // name is ambiguous.
        {
            let mut writer = app.store.lock().unwrap();
            record(
                &mut writer,
                HOUR,
                vec![pair_market(
                    POE2_LEAGUE,
                    "Metadata/Items/Pinnacle/BurningMonolithKey3",
                )],
            );
        }
        let payload = serde_json::json!({
            "league": POE2_LEAGUE,
            "books": [test_book("four", "Weathered Crisis Fragment", "Chaos Orb", now_ms - 60_000)],
        });
        let (status, response) =
            post_json(app.clone(), Access::Internal, "/v1/poe2/books", payload).await;
        assert_eq!(status, StatusCode::OK);
        let json = json_of(response).await;
        assert_eq!(json["results"][0]["status"], "rejected");
        assert_eq!(json["results"][0]["reason"], "ambiguous_item");
    }

    #[tokio::test]
    async fn books_post_rejects_bad_requests() {
        let app = books_app(poe2_store(), Some(BookStore::open_memory().unwrap()), None);
        let now_ms = crate::store::unix_now() * 1000;
        let good = test_book("x", "Divine Orb", "Chaos Orb", now_ms - 60_000);

        // 415 wrong content type
        let request = Request::post("/v1/poe2/books")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from("{}"))
            .unwrap();
        let response = router(app.clone(), Access::Internal)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // 400 invalid JSON
        let request = Request::post("/v1/poe2/books")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{nope"))
            .unwrap();
        let response = router(app.clone(), Access::Internal)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 422 JSON without league/books
        for body in [
            serde_json::json!({"books": [good]}),
            serde_json::json!({"league": POE2_LEAGUE}),
            serde_json::json!([good]),
        ] {
            let (status, _) =
                post_json(app.clone(), Access::Internal, "/v1/poe2/books", body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }

        // 400 zero books and more than 20 books
        for body in [
            serde_json::json!({"league": POE2_LEAGUE, "books": []}),
            serde_json::json!({"league": POE2_LEAGUE, "books": vec![serde_json::Value::Null; 21]}),
            serde_json::json!({"league": "Nope", "books": [good]}),
        ] {
            let (status, _) =
                post_json(app.clone(), Access::Internal, "/v1/poe2/books", body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }

        // 413 too large
        let big = "x".repeat(70_000);
        let request = Request::post("/v1/poe2/books")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"league":"{POE2_LEAGUE}","books":["{big}"]}}"#
            )))
            .unwrap();
        let response = router(app.clone(), Access::Internal)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 503 before the first hour is stored
        let empty = books_app(
            ExchangeStore::open_memory().unwrap(),
            Some(BookStore::open_memory().unwrap()),
            None,
        );
        let body = serde_json::json!({"league": POE2_LEAGUE, "books": [good]});
        let (status, _) = post_json(empty, Access::Internal, "/v1/poe2/books", body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn metrics_carry_books_only_when_a_books_database_is_configured() {
        let app = books_app(poe2_store(), None, None);
        let (status, response) = get_access(app, Access::Public, "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(body(response).await).unwrap();
        assert!(!text.contains("poe_book_"), "{text}");

        let app = books_app(poe2_store(), Some(BookStore::open_memory().unwrap()), None);
        let (_, response) = get_access(app, Access::Public, "/metrics").await;
        let text = String::from_utf8(body(response).await).unwrap();
        assert!(
            text.contains("poe_book_snapshots{realm=\"poe2\"} 0\n"),
            "{text}"
        );
        assert!(
            text.contains("poe_book_last_captured_timestamp_seconds{realm=\"poe2\"} 0\n"),
            "{text}"
        );
        assert!(
            text.contains("poe_book_rejected_total{realm=\"poe2\"} 0\n"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn unknown_paths_are_404() {
        let (status, json) = get_json(store_with_one_hour(), "/nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json["error"], "not found");
    }
}
