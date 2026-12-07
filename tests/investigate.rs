//! The investigator as a policy runner, end to end, every external service mocked: Kalshi (markets, market,
//! order book), Bing RSS (one request, not read) and Anthropic (P0's run-1 review, P2's bars review, P3's
//! search review). Each policy writes exactly one `policy_decisions` row per candidate.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use informed_pit::candidates::next_queued;
use informed_pit::config::Settings;
use informed_pit::db;
use informed_pit::eventlog::EventLog;
use informed_pit::http::Http;
use informed_pit::investigate::{recover_on_boot, run_one, Deps, FinalStatus, MAX_ELAPSED_S};
use informed_pit::news::NewsEndpoints;
use informed_pit::review::SYSTEM_PROMPT_V1;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Move started 2026-11-18 14:00 UTC.
const MOVE_START: i64 = 1_795_010_400;
/// The candidate was created at 14:30.
const CREATED: i64 = 1_795_012_200;
/// Investigation clock: five minutes after creation.
const NOW: i64 = CREATED + 300;
const CAND: i64 = 1;

struct Fx {
    _dir: TempDir,
    conn: Connection,
    http: Http,
    log: EventLog,
    settings: Settings,
    srv: MockServer,
    ep: NewsEndpoints,
    clock: Arc<AtomicI64>,
}

async fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts,
             best_to_c, from_c, series_tag, features_json)
         VALUES (?1, 'EV', 'yes', ?2, 92, 'queued', ?3, ?3, 62, 40, 'news', ?4)",
        params![
            CAND,
            MOVE_START,
            CREATED,
            // Only the first member's flow: the investigator must read the best member's instead.
            json!({"max_print": 5000, "n_prints": 1, "top_share": 1.0}).to_string()
        ],
    )
    .unwrap();
    // The best market, and a late joiner with a lower score (and a flow that would fail the prefilter).
    for (ticker, total, from_c, to_c, max_print) in
        [("M-2", 85.0, 30, 45, 5000), ("M-1", 92.0, 40, 62, 50)]
    {
        conn.execute(
            "INSERT INTO candidate_markets (candidate_id, ticker, score_json) VALUES (?1, ?2, ?3)",
            params![
                CAND,
                ticker,
                json!({"ticker": ticker, "total": total, "from_c": from_c, "to_c": to_c, "window_min": 30,
                       "direction": "yes", "move_start_ts": MOVE_START, "max_print": max_print,
                       "n_prints": 12, "top_share": 0.3})
                .to_string()
            ],
        )
        .unwrap();
    }
    // The run is active (paper buys happen only inside the run window).
    conn.execute_batch(&format!(
        "INSERT INTO kv (key, value) VALUES ('run_start_ts', '{s}'), ('run_end_ts', '{e}');",
        s = MOVE_START - 3600,
        e = MOVE_START - 3600 + 30 * 86_400
    ))
    .unwrap();
    // A few minute snapshots of the move for the Sonnet bars.
    for (i, mid) in [(0i64, 40.0), (10, 50.0), (20, 58.0), (30, 62.0)] {
        conn.execute(
            "INSERT INTO snapshots (ticker, ts, yes_bid_c, yes_ask_c, last_c, volume, mid_c) VALUES ('M-1', ?1, ?2, ?2, ?2, ?3, ?2)",
            params![MOVE_START + i * 60, mid, 100.0 + i as f64 * 10.0],
        )
        .unwrap();
    }
    let http = Http::with_spacing(EventLog::new(dir.path()), HashMap::new())
        .with_backoff_base(Duration::from_millis(1));
    let srv = MockServer::start().await;
    let ep = NewsEndpoints {
        rss_base: srv.uri(),
    };
    let data = dir.path().to_string_lossy().to_string();
    let settings = Settings::from_lookup(move |k| match k {
        "ANTHROPIC_API_KEY" => Some("sk-ant-test".to_string()),
        "PIT_DATA" => Some(data.clone()),
        _ => None,
    });
    Fx {
        log: EventLog::new(dir.path()),
        _dir: dir,
        conn,
        http,
        settings,
        srv,
        ep,
        clock: Arc::new(AtomicI64::new(NOW)),
    }
}

async fn run_with(fx: &Fx, search_allowed: bool) -> FinalStatus {
    let base = fx.srv.uri();
    let deps = Deps {
        http: &fx.http,
        conn: &fx.conn,
        log: &fx.log,
        settings: &fx.settings,
        news: &fx.ep,
        kalshi_base: &base,
        anthropic_base: &base,
        search_allowed,
    };
    let clock = fx.clock.clone();
    let now_fn = move || clock.load(Ordering::SeqCst);
    run_one(&deps, CAND, &now_fn).await.unwrap()
}

async fn run(fx: &Fx) -> FinalStatus {
    run_with(fx, true).await
}

// ---------------------------------------------------------------------------------------------------------
// Mocks
// ---------------------------------------------------------------------------------------------------------

fn reply(v: &Value) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5",
        "content": [{"type": "text", "text": v.to_string()}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 800, "output_tokens": 90}
    })
}

/// A run-1 (P0) answer.
fn v1(decision: &str, ticker: Option<&str>) -> Value {
    json!({"haiku_errors": [], "hallucination_found": false, "explained_by_public_info": false,
           "explaining_articles": [], "decision": decision, "side": "yes", "ticker": ticker,
           "reason": "no public news explains a move this fast"})
}

/// A v2 (P2 / P3) answer.
fn v2(decision: &str, probability: f64) -> Value {
    v2_on(
        decision,
        probability,
        if decision == "buy" { Some("M-1") } else { None },
    )
}

/// A v2 answer naming `ticker`.
fn v2_on(decision: &str, probability: f64, ticker: Option<&str>) -> Value {
    json!({"explained_by_public_info": false, "explaining_sources": [], "other_sources": [],
           "decision": decision, "side": "yes", "ticker": ticker,
           "probability": probability, "reason": "nothing public explains it"})
}

/// Which review a request is: P3 carries the tools, P2 the v2 bars prompt, P0 the run-1 prompt.
fn kind_of(body: &str) -> &'static str {
    if body.contains("web_search_20260209") {
        "P3"
    } else if body.contains("there is no news search") {
        "P2"
    } else if body.contains("You are the verifier in a paper-trading study") {
        "P0"
    } else {
        "other"
    }
}

/// Every Anthropic request, answered per review kind. `None` answers 400 (a non-retryable API error). When
/// `bump_on_p3` is set, the clock jumps there as P3's review is served.
struct Sonnet {
    answers: HashMap<&'static str, Option<Value>>,
    seen: Arc<Mutex<Vec<(&'static str, Value)>>>,
    clock: Arc<AtomicI64>,
    bump_on_p3: Option<i64>,
}

impl Respond for Sonnet {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let text = String::from_utf8_lossy(&req.body).into_owned();
        let kind = kind_of(&text);
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        self.seen.lock().unwrap().push((kind, body));
        if kind == "P3" {
            if let Some(to) = self.bump_on_p3 {
                self.clock.store(to, Ordering::SeqCst);
            }
        }
        match self.answers.get(kind).cloned().flatten() {
            Some(v) => ResponseTemplate::new(200).set_body_json(reply(&v)),
            None => ResponseTemplate::new(400).set_body_json(
                json!({"type": "error", "error": {"type": "invalid_request_error", "message": "nope"}}),
            ),
        }
    }
}

type Seen = Arc<Mutex<Vec<(&'static str, Value)>>>;

async fn mount_sonnet(
    fx: &Fx,
    p0: Option<Value>,
    p2: Option<Value>,
    p3: Option<Value>,
    bump_on_p3: Option<i64>,
) -> Seen {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let answers = HashMap::from([("P0", p0), ("P2", p2), ("P3", p3)]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(Sonnet {
            answers,
            seen: seen.clone(),
            clock: fx.clock.clone(),
            bump_on_p3,
        })
        .mount(&fx.srv)
        .await;
    seen
}

fn kinds(seen: &Seen) -> Vec<&'static str> {
    seen.lock().unwrap().iter().map(|(k, _)| *k).collect()
}

fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn market(ticker: &str, bid: f64, ask: f64) -> Value {
    json!({
        "ticker": ticker, "event_ticker": "EV", "title": format!("Will the Fed cut ({ticker})?"),
        "yes_sub_title": "Dec 2026", "rules_primary": "Resolves Yes if the target rate is lowered.",
        "close_time": iso(NOW + 2 * 86_400), "status": "active", "result": "",
        "yes_bid_dollars": format!("{:.4}", bid / 100.0), "yes_ask_dollars": format!("{:.4}", ask / 100.0),
        "last_price_dollars": format!("{:.4}", (bid + ask) / 200.0),
        "volume_fp": "1000.00", "volume_24h_fp": "500.00", "open_interest_fp": "700.00"
    })
}

/// `GET /markets?tickers=...` with M-1 at `bid`/`ask` (M-1 left out when `None`).
async fn mount_markets(fx: &Fx, m1: Option<(f64, f64)>) {
    mount_markets_with(fx, m1, (44.0, 46.0), None).await;
}

/// [`mount_markets`] with M-2 at `m2` (bid, ask), answered at most `times` times when given.
async fn mount_markets_with(fx: &Fx, m1: Option<(f64, f64)>, m2: (f64, f64), times: Option<u64>) {
    let mut markets = vec![market("M-2", m2.0, m2.1)];
    if let Some((bid, ask)) = m1 {
        markets.insert(0, market("M-1", bid, ask));
    }
    let m = Mock::given(method("GET"))
        .and(path("/markets"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"cursor": "", "markets": markets})),
        );
    match times {
        Some(n) => m.up_to_n_times(n).mount(&fx.srv).await,
        None => m.mount(&fx.srv).await,
    }
}

/// The paper ledger's market and book reads; `expect` is how many book reads the test expects. The book's
/// YES asks: 10 at 60 c, 20 at 62 c.
async fn mount_paper(fx: &Fx, expect: u64) {
    Mock::given(method("GET"))
        .and(path("/markets/M-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"market": market("M-1", 60.0, 64.0)})),
        )
        .mount(&fx.srv)
        .await;
    Mock::given(method("GET"))
        .and(path("/markets/M-1/orderbook"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"orderbook_fp": {"yes_dollars": [], "no_dollars": [["0.3800", "20.00"], ["0.4000", "10.00"]]}}),
        ))
        .expect(expect)
        .named("order book")
        .mount(&fx.srv)
        .await;
}

/// Bing RSS: an empty, valid feed.
async fn mount_rss(fx: &Fx) {
    let rss =
        "<?xml version=\"1.0\" encoding=\"utf-8\" ?><rss version=\"2.0\"><channel><title>t</title>\
               </channel></rss>";
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(rss, "application/rss+xml; charset=utf-8"),
        )
        .mount(&fx.srv)
        .await;
}

// ---------------------------------------------------------------------------------------------------------
// Assertions
// ---------------------------------------------------------------------------------------------------------

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn status(conn: &Connection) -> (String, Option<String>) {
    conn.query_row(
        "SELECT status, reason FROM candidates WHERE id = ?1",
        [CAND],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// `(policy, decision, reason)` of every `policy_decisions` row, by policy.
fn decisions(conn: &Connection) -> Vec<(String, String, String)> {
    conn.prepare(
        "SELECT policy, decision, COALESCE(reason, '') FROM policy_decisions WHERE candidate_id = ?1 ORDER BY policy",
    )
    .unwrap()
    .query_map([CAND], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn d(policy: &str, decision: &str, reason: &str) -> (String, String, String) {
    (policy.into(), decision.into(), reason.into())
}

/// `(from, to, reason)` of every `candidate_state` event, in order.
fn transitions(conn: &Connection) -> Vec<(String, String, String)> {
    conn.prepare("SELECT payload FROM events WHERE kind = 'candidate_state' AND candidate_id = ?1 ORDER BY id")
        .unwrap()
        .query_map([CAND], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|p| {
            let v: Value = serde_json::from_str(&p.unwrap()).unwrap();
            (
                v["from"].as_str().unwrap().to_string(),
                v["to"].as_str().unwrap().to_string(),
                v["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn t(from: &str, to: &str, reason: &str) -> (String, String, String) {
    (from.into(), to.into(), reason.into())
}

// ---------------------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn four_policies_decide_and_only_two_buy() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.80)),
        Some(v2("buy", 0.60)),
        None,
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "buy", "ok"),
            d("P2", "buy", "ok"),
            d("P3", "no_buy", "probability"),
        ]
    );
    assert_eq!(kinds(&seen), vec!["P0", "P2", "P3"]);
    // P1 needs no review and decides first (policy::RUN_ORDER = P1, P0, P2, P3).
    let (p1, p0) = (row_of(&fx.conn, "P1"), row_of(&fx.conn, "P0"));
    assert!(p1.1 <= p0.1, "P1 ts {} after P0 ts {}", p1.1, p0.1);
    assert!(p1.0 < p0.0, "P1's row is written before P0's");
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=2".into())));
    assert_eq!(
        transitions(&fx.conn),
        vec![
            t("queued", "investigating", "start"),
            t("investigating", "decided", "buys=2")
        ]
    );

    // P1 and P2 each hold their own fixed-risk limit trade: side mid 62, limit 65, floor(1500 / 62) = 24.
    let trades: Vec<(String, i64, i64)> = fx
        .conn
        .prepare("SELECT policy, contracts, cost_c FROM paper_trades ORDER BY policy")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        trades,
        vec![
            ("P1".into(), 24, 10 * 60 + 14 * 62),
            ("P2".into(), 24, 10 * 60 + 14 * 62)
        ]
    );
    let (mid, limit, size, prefilter_ok, has_trade, has_review): (f64, i64, i64, bool, bool, bool) = fx
        .conn
        .query_row(
            "SELECT side_mid_c, limit_c, size, prefilter_ok, trade_id IS NOT NULL, review_id IS NOT NULL
             FROM policy_decisions WHERE policy = 'P2'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap();
    assert_eq!(
        (mid, limit, size, prefilter_ok, has_trade, has_review),
        (62.0, 65, 24, true, true, true)
    );
    // P0's review is linked to its row; P1 has none.
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM policy_decisions p JOIN sonnet_reviews s ON s.id = p.review_id
             WHERE p.policy = 'P0' AND s.kind = 'bars_v1'"
        ),
        1
    );
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM policy_decisions WHERE policy = 'P1' AND review_id IS NULL"
        ),
        1
    );
    // One event per decision, and one Bing request recorded but not read.
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM events WHERE kind = 'policy_decision'"
        ),
        4
    );
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM searches WHERE candidate_id = 1 AND source = 'rss' AND ok = 1"
        ),
        1
    );
}

#[tokio::test]
async fn a_refused_fill_stores_the_book_detail_on_its_policy_row() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    Mock::given(method("GET"))
        .and(path("/markets/M-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"market": market("M-1", 60.0, 64.0)})),
        )
        .mount(&fx.srv)
        .await;
    // The only YES ask is 70 c (a 30 c NO bid), above the 65 c limit.
    Mock::given(method("GET"))
        .and(path("/markets/M-1/orderbook"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"orderbook_fp": {"yes_dollars": [], "no_dollars": [["0.3000", "20.00"]]}}),
        ))
        .mount(&fx.srv)
        .await;
    mount_rss(&fx).await;
    mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.80)),
        Some(v2("buy", 0.60)),
        None,
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    let detail: String = fx
        .conn
        .query_row(
            "SELECT detail_json FROM policy_decisions WHERE policy = 'P1' AND reason = 'paper_no_liquidity'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["best_ask_c"], 70, "{detail}");
    assert_eq!(detail["depth_at_or_under_limit"], 0, "{detail}");
    assert_eq!(detail["top_levels"], json!([[70, 20]]), "{detail}");
    assert!(
        detail["fill"] == "limit" && detail["max_open_per_event"] == 2,
        "the row keeps what it stored before: {detail}"
    );
}

#[tokio::test]
async fn prefilter_failure_skips_p2_p3_reviews() {
    let fx = fx().await;
    // YES mid 90: outside the 45..85 side-price band.
    mount_markets(&fx, Some((89.0, 91.0))).await;
    mount_paper(&fx, 0).await;
    mount_rss(&fx).await;
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.99)),
        Some(v2("buy", 0.99)),
        None,
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "no_buy", "prefilter:side_price"),
            d("P2", "no_buy", "prefilter:side_price"),
            d("P3", "no_buy", "prefilter:side_price"),
        ]
    );
    assert_eq!(kinds(&seen), vec!["P0"], "only P0's review is paid for");
    // The prefilter result is stored for P0 too.
    let (ok, why): (bool, String) = fx
        .conn
        .query_row(
            "SELECT prefilter_ok, prefilter_reason FROM policy_decisions WHERE policy = 'P0'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((ok, why.as_str()), (false, "side_price"));
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=0".into())));
}

#[tokio::test]
async fn search_pressure_marks_p3_cap_skipped() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("no_buy", 0.50)),
        Some(v2("buy", 0.99)),
        None,
    )
    .await;

    assert_eq!(run_with(&fx, false).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "buy", "ok"),
            d("P2", "no_buy", "sonnet_no_buy"),
            d("P3", "no_buy", "cap_skipped:search_pressure"),
        ]
    );
    assert_eq!(kinds(&seen), vec!["P0", "P2"], "no search request");
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=1".into())));
}

#[tokio::test]
async fn missing_market_records_market_unavailable_for_all() {
    let fx = fx().await;
    Mock::given(method("GET"))
        .and(path("/markets"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"cursor": "", "markets": []})),
        )
        .mount(&fx.srv)
        .await;
    mount_paper(&fx, 0).await;
    mount_rss(&fx).await;
    let seen = mount_sonnet(&fx, None, None, None, None).await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "market_unavailable"),
            d("P1", "no_buy", "market_unavailable"),
            d("P2", "no_buy", "market_unavailable"),
            d("P3", "no_buy", "market_unavailable"),
        ]
    );
    assert!(kinds(&seen).is_empty());
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=0".into())));
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM events WHERE kind = 'policy_decision'"
        ),
        4
    );
}

#[tokio::test]
async fn stale_is_per_policy() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    // P3's search review returns 21 minutes after the candidate was created.
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("no_buy", 0.50)),
        Some(v2("buy", 0.99)),
        Some(CREATED + 21 * 60),
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "buy", "ok"),
            d("P2", "no_buy", "sonnet_no_buy"),
            d("P3", "no_buy", "stale"),
        ]
    );
    assert_eq!(kinds(&seen), vec!["P0", "P2", "P3"]);
    let detail: Value = serde_json::from_str(
        &fx.conn
            .query_row(
                "SELECT detail_json FROM policy_decisions WHERE policy = 'P3'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(detail["stale"], "elapsed_20min", "{detail}");
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=1".into())));
}

#[tokio::test]
async fn p0_uses_run_1_prompt_and_medium_effort() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    let seen = mount_sonnet(
        &fx,
        Some(v1("buy", Some("M-1"))),
        Some(v2("no_buy", 0.50)),
        Some(v2("no_buy", 0.50)),
        None,
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    let p0: Vec<Value> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| *k == "P0")
        .map(|(_, b)| b.clone())
        .collect();
    assert_eq!(p0.len(), 1);
    let body = &p0[0];
    assert_eq!(body["system"], SYSTEM_PROMPT_V1);
    assert_eq!(body["output_config"]["effort"], "medium");
    assert_eq!(body["model"], "claude-sonnet-5-5");
    assert!(body.get("tools").is_none());
    // The run-1 coverage block says the one Bing request succeeded and nothing was kept or dropped.
    let user = body["messages"][0]["content"].as_str().unwrap();
    for part in [
        "\"rss_ok\": 1",
        "\"rss_failed\": 0",
        "\"articles_kept\": 0",
        "\"fallback_used\": false",
    ] {
        assert!(user.contains(part), "{part} in {user}");
    }
    // P0's buy is the run-1 book walk: up to 25 contracts at no more than 92 c.
    let (contracts, decision): (i64, String) = fx
        .conn
        .query_row(
            "SELECT t.contracts, p.decision FROM policy_decisions p JOIN paper_trades t ON t.id = p.trade_id
             WHERE p.policy = 'P0'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((contracts, decision.as_str()), (25, "buy"));
}

#[tokio::test]
async fn review_error_is_per_policy() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    // P2's review fails with a 400; the others are unaffected and the candidate is not retried.
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        None,
        Some(v2("no_buy", 0.50)),
        None,
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "buy", "ok"),
            d("P2", "no_buy", "review_error"),
            d("P3", "no_buy", "sonnet_no_buy"),
        ]
    );
    assert_eq!(kinds(&seen), vec!["P0", "P2", "P3"]);
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=1".into())));
}

#[tokio::test]
async fn restart_marks_investigating_failed() {
    let fx = fx().await;
    fx.conn
        .execute(
            "UPDATE candidates SET status = 'investigating' WHERE id = 1",
            [],
        )
        .unwrap();
    fx.conn
        .execute(
            "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts)
             VALUES (2, 'EV2', 'no', 0, 90, 'queued', 0, 0)",
            [],
        )
        .unwrap();

    assert_eq!(recover_on_boot(&fx.conn, &fx.log).unwrap(), 1);
    assert_eq!(status(&fx.conn), ("failed".into(), Some("restart".into())));
    assert_eq!(
        transitions(&fx.conn),
        vec![t("investigating", "failed", "restart")]
    );
    let other: String = fx
        .conn
        .query_row("SELECT status FROM candidates WHERE id = 2", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(other, "queued", "queued candidates are left alone");
    assert_eq!(recover_on_boot(&fx.conn, &fx.log).unwrap(), 0);
}

#[tokio::test]
async fn recover_on_boot_writes_policy_rows() {
    let fx = fx().await;
    fx.conn
        .execute(
            "UPDATE candidates SET status = 'investigating' WHERE id = 1",
            [],
        )
        .unwrap();
    // P0 had already decided before the restart: its row stays as it is.
    fx.conn
        .execute(
            "INSERT INTO policy_decisions (candidate_id, policy, ts, decision, reason)
             VALUES (1, 'P0', ?1, 'no_buy', 'hold')",
            [NOW],
        )
        .unwrap();

    assert_eq!(recover_on_boot(&fx.conn, &fx.log).unwrap(), 1);
    let rows: Vec<(String, String, String, String)> = fx
        .conn
        .prepare(
            "SELECT policy, decision, reason, COALESCE(detail_json, 'null')
             FROM policy_decisions ORDER BY policy",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let policies: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(policies, ["P0", "P1", "P2", "P3"], "one row per policy");
    assert_eq!(rows[0].2, "hold", "the earlier decision is untouched");
    for row in &rows[1..] {
        assert_eq!((row.1.as_str(), row.2.as_str()), ("no_buy", "error"));
        let detail: Value = serde_json::from_str(&row.3).unwrap();
        assert_eq!(detail, json!({"reason": "restart"}));
    }
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM events WHERE kind = 'policy_decision'"
        ),
        3
    );
    assert_eq!(status(&fx.conn), ("failed".into(), Some("restart".into())));
    assert_eq!(recover_on_boot(&fx.conn, &fx.log).unwrap(), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM policy_decisions"), 4);
}

#[tokio::test]
async fn transient_error_requeues_with_backoff_then_fails() {
    let fx = fx().await;
    Mock::given(method("GET"))
        .and(path("/markets"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&fx.srv)
        .await;

    assert_eq!(run(&fx).await, FinalStatus::Requeued);
    let (st, attempts, retry_after): (String, i64, Option<i64>) = fx
        .conn
        .query_row(
            "SELECT status, attempts, retry_after_ts FROM candidates WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (st.as_str(), attempts, retry_after),
        ("queued", 1, Some(NOW + 60))
    );
    assert_eq!(
        next_queued(&fx.conn, NOW + 59).unwrap(),
        None,
        "backing off"
    );
    assert_eq!(next_queued(&fx.conn, NOW + 60).unwrap(), Some(CAND));

    // Retries 2 and 3 wait 4 and 16 minutes; the failure after the third retry is final.
    assert_eq!(run(&fx).await, FinalStatus::Requeued);
    assert_eq!(
        count(&fx.conn, "SELECT retry_after_ts FROM candidates"),
        NOW + 240
    );
    assert_eq!(run(&fx).await, FinalStatus::Requeued);
    assert_eq!(
        count(&fx.conn, "SELECT retry_after_ts FROM candidates"),
        NOW + 960
    );
    assert_eq!(run(&fx).await, FinalStatus::Failed);
    assert_eq!(status(&fx.conn), ("failed".into(), Some("error".into())));
    assert_eq!(count(&fx.conn, "SELECT attempts FROM candidates"), 4);
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM errors WHERE source = 'investigate'"
        ),
        4
    );
    // The final failure still gives every policy its row.
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "error"),
            d("P1", "no_buy", "error"),
            d("P2", "no_buy", "error"),
            d("P3", "no_buy", "error"),
        ]
    );
}

#[tokio::test]
async fn non_best_ticker_is_refiltered_before_buy() {
    let fx = fx().await;
    // The best member passes the prefilter (side mid 62); M-2's side mid is 90.
    mount_markets_with(&fx, Some((60.0, 64.0)), (89.0, 91.0), None).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2_on("buy", 0.99, Some("M-2"))),
        Some(v2_on("buy", 0.99, Some("M-2"))),
        None,
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "buy", "ok"),
            d("P2", "no_buy", "prefilter:side_price"),
            d("P3", "no_buy", "prefilter:side_price"),
        ]
    );
    assert_eq!(kinds(&seen), vec!["P0", "P2", "P3"]);
    let (ticker, ok, mid, detail): (String, bool, f64, String) = fx
        .conn
        .query_row(
            "SELECT ticker, prefilter_ok, side_mid_c, detail_json FROM policy_decisions WHERE policy = 'P2'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!((ticker.as_str(), ok, mid), ("M-2", false, 90.0));
    assert_eq!(detail["best_member_passed"], true, "{detail}");
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM paper_trades WHERE policy IN ('P2', 'P3')"
        ),
        0
    );
}

/// `(id, ts, decision, reason, trade_id)` of a policy's row.
type RowKey = (i64, i64, String, String, Option<i64>);

fn row_of(conn: &Connection, policy: &str) -> RowKey {
    conn.query_row(
        "SELECT id, ts, decision, reason, trade_id FROM policy_decisions WHERE policy = ?1",
        [policy],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap()
}

#[tokio::test]
async fn retry_resumes_without_duplicate_rows_or_trades() {
    let fx = fx().await;
    // /markets reads: the start (P1's snapshot), P0, after P0's review, P2; the fifth (after P2's review) fails.
    mount_markets_with(&fx, Some((60.0, 64.0)), (44.0, 46.0), Some(4)).await;
    Mock::given(method("GET"))
        .and(path("/markets"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&fx.srv)
        .await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.80)),
        Some(v2("no_buy", 0.50)),
        None,
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Requeued);
    assert_eq!(
        decisions(&fx.conn),
        vec![d("P0", "no_buy", "sonnet_no_buy"), d("P1", "buy", "ok")]
    );
    let (p0, p1) = (row_of(&fx.conn, "P0"), row_of(&fx.conn, "P1"));

    // Kalshi is back; the retry decides P2 and P3 only.
    fx.srv.reset().await;
    fx.clock.store(NOW + 60, Ordering::SeqCst);
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.80)),
        Some(v2("no_buy", 0.50)),
        None,
    )
    .await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(kinds(&seen), vec!["P2", "P3"], "P0 is not reviewed again");
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "buy", "ok"),
            d("P2", "buy", "ok"),
            d("P3", "no_buy", "sonnet_no_buy"),
        ]
    );
    assert_eq!(row_of(&fx.conn, "P0"), p0, "P0's row is not rewritten");
    assert_eq!(row_of(&fx.conn, "P1"), p1, "P1's row is not rewritten");
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM paper_trades WHERE policy = 'P1'"
        ),
        1
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 2);
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM searches WHERE candidate_id = 1"
        ),
        1,
        "the Bing request is not repeated"
    );
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=2".into())));
}

#[tokio::test]
async fn existing_trade_is_not_filled_again() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.80)),
        Some(v2("no_buy", 0.50)),
        None,
    )
    .await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    let trade = row_of(&fx.conn, "P1").4;
    assert!(trade.is_some());

    // An attempt that opened P1's trade but lost its row before recording it: the retry must not buy again.
    fx.conn
        .execute_batch(
            "DELETE FROM policy_decisions WHERE policy = 'P1';
             UPDATE candidates SET status = 'queued' WHERE id = 1;",
        )
        .unwrap();
    fx.srv.reset().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 0).await;
    let seen = mount_sonnet(&fx, None, None, None, None).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert!(kinds(&seen).is_empty());
    let p1 = row_of(&fx.conn, "P1");
    assert_eq!((p1.2.as_str(), p1.4), ("buy", trade));
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 2);
}

#[tokio::test]
async fn review_past_the_deadline_is_stale_not_retried() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    // P3's answer is not JSON, and the injected clock passes the candidate's deadline (created_ts + 20 min) while
    // it is served: the bad-JSON retry would start after the deadline, so it is not sent.
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.80)),
        Some(json!("searching, no answer")),
        Some(CREATED + MAX_ELAPSED_S + 1),
    )
    .await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(kinds(&seen), vec!["P0", "P2", "P3"], "one P3 request only");
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "buy", "ok"),
            d("P2", "buy", "ok"),
            d("P3", "no_buy", "stale"),
        ]
    );
    let detail: String = fx
        .conn
        .query_row(
            "SELECT detail_json FROM policy_decisions WHERE policy = 'P3'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["stage"], "review_deadline", "{detail}");
}

/// Spec section 10, steady state: a move that keeps scoring (the same event and direction three times over three
/// minutes) is one candidate with three label passes, at most three Sonnet reviews (P0, P2, P3) and one decision
/// row per policy.
#[tokio::test]
async fn a_repeating_move_is_one_candidate_three_labels_four_decisions() {
    use informed_pit::candidates::{on_score, Outcome};
    use informed_pit::features::OrderFlow;
    use informed_pit::kalshi::Side;
    use informed_pit::score::Score;

    let fx = fx().await;
    // Start from an empty candidate table: the move creates its own candidate.
    fx.conn
        .execute_batch("DELETE FROM candidate_markets; DELETE FROM candidates;")
        .unwrap();
    let flow = OrderFlow {
        max_print: 50,
        n_prints: 12,
        top_share: 0.3,
    };
    let mut ids = Vec::new();
    for (i, to_c) in [(0i64, 60u32), (1, 61), (2, 62)] {
        let now = CREATED + i * 60;
        let s = Score {
            total: 92.0,
            move_pts: 23.0,
            volume_pts: 23.0,
            onesided_pts: 23.0,
            quiet_pts: 23.0,
            window_min: 30,
            move_start_ts: MOVE_START,
            direction: Side::Yes,
            from_c: 40,
            to_c,
            move_z: 5.0,
            vol_ratio: 4.0,
            onesided: 0.7,
            quiet_ratio: 0.4,
            window_trades: 12,
        };
        let out = on_score(
            &fx.conn, &fx.log, "M-1", "EV", "news", &s, &flow, now, 80.0, 50,
        )
        .unwrap();
        ids.push(out);
    }
    let Outcome::NewCandidate(id) = ids[0] else {
        panic!("first score creates the candidate: {:?}", ids[0])
    };
    assert_eq!(id, CAND);
    assert!(
        ids[1..]
            .iter()
            .all(|o| !matches!(o, Outcome::NewCandidate(_))),
        "{ids:?}"
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM candidates"), 1);
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM labels WHERE candidate_id = 1"
        ),
        3
    );

    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    let seen = mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.80)),
        Some(v2("no_buy", 0.50)),
        None,
    )
    .await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert!(kinds(&seen).len() <= 3, "{:?}", kinds(&seen));
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM llm_calls WHERE role LIKE 'sonnet_review%'"
        ),
        kinds(&seen).len() as i64
    );
    assert_eq!(
        count(&fx.conn, "SELECT COUNT(*) FROM sonnet_reviews"),
        kinds(&seen).len() as i64
    );
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM policy_decisions WHERE candidate_id = 1"
        ),
        4
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM labels"), 3);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM candidates"), 1);
}

#[tokio::test]
async fn search_review_resume_within_the_deadline_is_performed() {
    let fx = fx().await;
    mount_markets(&fx, Some((60.0, 64.0))).await;
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    // P3's first request pauses (server tool loop); the injected clock (NOW, 5 min after creation) is well inside
    // the deadline, so the resume is sent and answered.
    let mut paused = reply(&json!({}));
    paused["stop_reason"] = json!("pause_turn");
    paused["content"] = json!([
        {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "fed"}}
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("web_search_20260209"))
        .respond_with(ResponseTemplate::new(200).set_body_json(paused))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&fx.srv)
        .await;
    mount_sonnet(
        &fx,
        Some(v1("no_buy", None)),
        Some(v2("buy", 0.80)),
        Some(v2("no_buy", 0.50)),
        None,
    )
    .await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    let search_requests = fx
        .srv
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| {
            r.url.path() == "/v1/messages"
                && String::from_utf8_lossy(&r.body).contains("web_search_20260209")
        })
        .count();
    assert_eq!(search_requests, 2, "first request and its resume");
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("P0", "no_buy", "sonnet_no_buy"),
            d("P1", "buy", "ok"),
            d("P2", "buy", "ok"),
            d("P3", "no_buy", "sonnet_no_buy"),
        ]
    );
}
