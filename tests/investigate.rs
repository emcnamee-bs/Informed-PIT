//! The investigator as a policy runner, end to end, every external service mocked: Kalshi (markets, market,
//! order book), Bing RSS (one request, not read) and Anthropic (counted; the Task 2 scaffold makes no model
//! call). Each policy writes exactly one `policy_decisions` row per candidate.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use informed_pit::candidates::next_queued;
use informed_pit::config::Settings;
use informed_pit::db;
use informed_pit::eventlog::EventLog;
use informed_pit::http::Http;
use informed_pit::investigate::{recover_on_boot, run_one, Deps, FinalStatus, MAX_ELAPSED_S};
use informed_pit::news::NewsEndpoints;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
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
         VALUES (?1, 'EV', 'yes', ?2, 92, 'queued', ?3, ?3, 56, 40, 'news', ?4)",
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
        [("M-2", 85.0, 30, 45, 5000), ("M-1", 92.0, 40, 56, 50)]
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
    // A few minute snapshots of the move for the bars.
    for (i, mid) in [(0i64, 40.0), (10, 48.0), (20, 53.0), (30, 56.0)] {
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

/// Every Anthropic request is counted and refused (400): the scaffold investigator must make none.
struct Anthropic {
    seen: Arc<AtomicUsize>,
}

impl Respond for Anthropic {
    fn respond(&self, _req: &Request) -> ResponseTemplate {
        self.seen.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(400).set_body_json(
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "nope"}}),
        )
    }
}

async fn mount_anthropic(fx: &Fx) -> Arc<AtomicUsize> {
    let seen = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(Anthropic { seen: seen.clone() })
        .mount(&fx.srv)
        .await;
    seen
}

fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn market(ticker: &str, bid: f64, ask: f64) -> Value {
    json!({
        "ticker": ticker, "event_ticker": "EV", "series_ticker": "KXEV",
        "title": format!("Will the Fed cut ({ticker})?"),
        "yes_sub_title": "Dec 2026", "rules_primary": "Resolves Yes if the target rate is lowered.",
        "close_time": iso(NOW + 2 * 86_400), "status": "active", "result": "",
        "yes_bid_dollars": format!("{:.4}", bid / 100.0), "yes_ask_dollars": format!("{:.4}", ask / 100.0),
        "last_price_dollars": format!("{:.4}", (bid + ask) / 200.0),
        "volume_fp": "1000.00", "volume_24h_fp": "500.00", "open_interest_fp": "700.00"
    })
}

/// `GET /markets?tickers=...` with M-1 at `bid`/`ask` (M-1 left out when `None`) and M-2 at 44/46.
async fn mount_markets(fx: &Fx, m1: Option<(f64, f64)>) {
    mount_markets_times(fx, m1, None).await;
}

/// [`mount_markets`], answered at most `times` times when given.
async fn mount_markets_times(fx: &Fx, m1: Option<(f64, f64)>, times: Option<u64>) {
    let mut markets = vec![market("M-2", 44.0, 46.0)];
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
/// YES asks: 10 at 56 c, 20 at 58 c (NO bids 44 and 42).
async fn mount_paper(fx: &Fx, expect: u64) {
    Mock::given(method("GET"))
        .and(path("/markets/M-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"market": market("M-1", 54.0, 58.0)})),
        )
        .mount(&fx.srv)
        .await;
    Mock::given(method("GET"))
        .and(path("/markets/M-1/orderbook"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"orderbook_fp": {"yes_dollars": [], "no_dollars": [["0.4200", "20.00"], ["0.4400", "10.00"]]}}),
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

fn detail_of(conn: &Connection, policy: &str) -> Value {
    let raw: String = conn
        .query_row(
            "SELECT detail_json FROM policy_decisions WHERE candidate_id = ?1 AND policy = ?2",
            params![CAND, policy],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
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

// ---------------------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn three_policies_decide_and_q0_buys_on_r5() {
    let fx = fx().await;
    // YES mid 56: inside the 25..60 side-price band, two days to close, tag news, print 50.
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "no_decision"),
            d("Q2", "no_buy", "no_decision"),
        ]
    );
    assert_eq!(
        seen.load(Ordering::SeqCst),
        0,
        "the scaffold makes no model call"
    );
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=1".into())));
    assert_eq!(
        transitions(&fx.conn),
        vec![
            t("queued", "investigating", "start"),
            t("investigating", "decided", "buys=1")
        ]
    );

    // Q0's taker shadow fill: side mid 56, taker limit 59, floor(1500 / 56) = 26 contracts: 10 at 56 + 16 at 58.
    let trades: Vec<(String, i64, i64, String)> = fx
        .conn
        .prepare("SELECT policy, contracts, cost_c, fill_kind FROM paper_trades ORDER BY policy")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        trades,
        vec![("Q0".into(), 26, 10 * 56 + 16 * 58, "taker".into())]
    );
    let (mid, limit, size, prefilter_ok, has_trade, sampled): (f64, i64, i64, bool, bool, bool) =
        fx.conn
            .query_row(
                "SELECT side_mid_c, limit_c, size, prefilter_ok, trade_id IS NOT NULL, sampled
             FROM policy_decisions WHERE policy = 'Q0'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
    // The row's limit is the maker limit (mid + 2); the taker limit is in the detail.
    assert_eq!(
        (mid, limit, size, prefilter_ok, has_trade, sampled),
        (56.0, 58, 26, true, true, false)
    );
    let q0 = detail_of(&fx.conn, "Q0");
    assert_eq!(q0["limit_taker_c"], 59, "{q0}");
    assert_eq!(q0["fill"], "taker", "{q0}");
    for p in ["Q1", "Q2"] {
        let (ok, llm_id): (bool, Option<i64>) = fx
            .conn
            .query_row(
                "SELECT prefilter_ok, llm_decision_id FROM policy_decisions WHERE policy = ?1",
                [p],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((ok, llm_id), (true, None), "{p}");
        assert_eq!(detail_of(&fx.conn, p)["scaffold"], true, "{p}");
    }
    // One event per decision, and one Bing request recorded but not read.
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM events WHERE kind = 'policy_decision'"
        ),
        3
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
async fn r5_failure_is_recorded_on_every_policy() {
    let fx = fx().await;
    // YES mid 70: outside the 25..60 side-price band.
    mount_markets(&fx, Some((69.0, 71.0))).await;
    mount_paper(&fx, 0).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "no_buy", "prefilter:side_price"),
            d("Q1", "no_buy", "prefilter:side_price"),
            d("Q2", "no_buy", "prefilter:side_price"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    let (ok, why, mid): (bool, String, f64) = fx
        .conn
        .query_row(
            "SELECT prefilter_ok, prefilter_reason, side_mid_c FROM policy_decisions WHERE policy = 'Q0'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((ok, why.as_str(), mid), (false, "side_price", 70.0));
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=0".into())));
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 0);
}

#[tokio::test]
async fn a_refused_fill_stores_the_book_detail_on_its_policy_row() {
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    Mock::given(method("GET"))
        .and(path("/markets/M-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"market": market("M-1", 54.0, 58.0)})),
        )
        .mount(&fx.srv)
        .await;
    // The only YES ask is 70 c (a 30 c NO bid), above the 59 c taker limit.
    Mock::given(method("GET"))
        .and(path("/markets/M-1/orderbook"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"orderbook_fp": {"yes_dollars": [], "no_dollars": [["0.3000", "20.00"]]}}),
        ))
        .mount(&fx.srv)
        .await;
    mount_rss(&fx).await;
    mount_anthropic(&fx).await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn)[0],
        d("Q0", "no_buy", "paper_no_liquidity")
    );
    let detail = detail_of(&fx.conn, "Q0");
    assert_eq!(detail["best_ask_c"], 70, "{detail}");
    assert_eq!(detail["depth_at_or_under_limit"], 0, "{detail}");
    assert_eq!(detail["top_levels"], json!([[70, 20]]), "{detail}");
    assert!(
        detail["fill"] == "taker"
            && detail["max_open_per_event"] == 2
            && detail["limit_taker_c"] == 59,
        "the row keeps what it stored before: {detail}"
    );
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=0".into())));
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
    let seen = mount_anthropic(&fx).await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "no_buy", "market_unavailable"),
            d("Q1", "no_buy", "market_unavailable"),
            d("Q2", "no_buy", "market_unavailable"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=0".into())));
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM events WHERE kind = 'policy_decision'"
        ),
        3
    );
}

#[tokio::test]
async fn stale_past_the_deadline_is_per_policy_row() {
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 0).await;
    mount_rss(&fx).await;
    mount_anthropic(&fx).await;
    // The investigation starts 21 minutes after the candidate was created.
    fx.clock
        .store(CREATED + MAX_ELAPSED_S + 60, Ordering::SeqCst);

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "no_buy", "stale"),
            d("Q1", "no_buy", "stale"),
            d("Q2", "no_buy", "stale"),
        ]
    );
    let detail = detail_of(&fx.conn, "Q0");
    assert_eq!(detail["stale"], "elapsed_20min", "{detail}");
    assert_eq!(detail["elapsed_s"], MAX_ELAPSED_S + 60, "{detail}");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 0);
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
    // Q0 had already decided before the restart: its row stays as it is.
    fx.conn
        .execute(
            "INSERT INTO policy_decisions (candidate_id, policy, ts, decision, reason)
             VALUES (1, 'Q0', ?1, 'no_buy', 'hold')",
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
    assert_eq!(policies, ["Q0", "Q1", "Q2"], "one row per policy");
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
        2
    );
    assert_eq!(status(&fx.conn), ("failed".into(), Some("restart".into())));
    assert_eq!(recover_on_boot(&fx.conn, &fx.log).unwrap(), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM policy_decisions"), 3);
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
            d("Q0", "no_buy", "error"),
            d("Q1", "no_buy", "error"),
            d("Q2", "no_buy", "error"),
        ]
    );
}

#[tokio::test]
async fn retry_resumes_without_duplicate_rows_or_trades() {
    let fx = fx().await;
    // /markets reads: the start (Q0's snapshot) and Q1's; the third (Q2's) fails.
    mount_markets_times(&fx, Some((54.0, 58.0)), Some(2)).await;
    Mock::given(method("GET"))
        .and(path("/markets"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&fx.srv)
        .await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    mount_anthropic(&fx).await;

    assert_eq!(run(&fx).await, FinalStatus::Requeued);
    assert_eq!(
        decisions(&fx.conn),
        vec![d("Q0", "buy", "ok"), d("Q1", "no_buy", "no_decision")]
    );
    let (q0, q1) = (row_of(&fx.conn, "Q0"), row_of(&fx.conn, "Q1"));

    // Kalshi is back; the retry decides Q2 only.
    fx.srv.reset().await;
    fx.clock.store(NOW + 60, Ordering::SeqCst);
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 0).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "no_decision"),
            d("Q2", "no_buy", "no_decision"),
        ]
    );
    assert_eq!(row_of(&fx.conn, "Q0"), q0, "Q0's row is not rewritten");
    assert_eq!(row_of(&fx.conn, "Q1"), q1, "Q1's row is not rewritten");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 1);
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM searches WHERE candidate_id = 1"
        ),
        1,
        "the Bing request is not repeated"
    );
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=1".into())));
}

#[tokio::test]
async fn existing_trade_is_not_filled_again() {
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    mount_anthropic(&fx).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    let trade = row_of(&fx.conn, "Q0").4;
    assert!(trade.is_some());

    // An attempt that opened Q0's trade but lost its row before recording it: the retry must not buy again.
    fx.conn
        .execute_batch(
            "DELETE FROM policy_decisions WHERE policy = 'Q0';
             UPDATE candidates SET status = 'queued' WHERE id = 1;",
        )
        .unwrap();
    fx.srv.reset().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 0).await;
    mount_anthropic(&fx).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    let q0 = row_of(&fx.conn, "Q0");
    assert_eq!((q0.2.as_str(), q0.4), ("buy", trade));
    assert_eq!(detail_of(&fx.conn, "Q0")["reused_trade"], true);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 1);
}

/// Spec section 10, steady state: a move that keeps scoring (the same event and direction three times over three
/// minutes) is one candidate with its label passes and one decision row per policy.
#[tokio::test]
async fn a_repeating_move_is_one_candidate_three_labels_three_decisions() {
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
    for (i, to_c) in [(0i64, 54u32), (1, 55), (2, 56)] {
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

    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM llm_calls"), 0);
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM policy_decisions WHERE candidate_id = 1"
        ),
        3
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM labels"), 3);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM candidates"), 1);
}
