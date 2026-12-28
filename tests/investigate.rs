//! The investigator as a policy runner, end to end, every external service mocked: Kalshi (markets, market,
//! order book), Bing RSS (one request, not read) and Anthropic (answered by request shape: a body with `tools`
//! is the dossier call, a Sonnet body the Q1 decision, a Haiku body without tools the Q2 decision). Each policy
//! writes exactly one `policy_decisions` row per candidate; a buy places a maker order and a taker shadow fill.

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
use informed_pit::kalshi::Side;
use informed_pit::labels::PASS_OFFSETS_S;
use informed_pit::maker::{self, PlaceOutcome, PlaceRequest};
use informed_pit::news::NewsEndpoints;
use informed_pit::policy::{
    fixed_risk_contracts, limit_maker_c, limit_taker_c, probability_clears, Policy,
    MAX_OPEN_PER_EVENT,
};
use informed_pit::review::buy_threshold;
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

/// A queued candidate `id` on event `event` (YES, move 40 -> 56 c, tag news) with two member markets: M-1
/// (best, print 50) and M-2 (a late joiner with a lower score and a print that would fail R5).
fn insert_candidate(conn: &Connection, id: i64, event: &str) {
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts,
             best_to_c, from_c, series_tag, features_json)
         VALUES (?1, ?2, 'yes', ?3, 92, 'queued', ?4, ?4, 56, 40, 'news', ?5)",
        params![
            id,
            event,
            MOVE_START,
            CREATED,
            // Only the first member's flow: the investigator must read the best member's instead.
            json!({"max_print": 5000, "n_prints": 1, "top_share": 1.0}).to_string()
        ],
    )
    .unwrap();
    for (ticker, total, from_c, to_c, max_print) in
        [("M-2", 85.0, 30, 45, 5000), ("M-1", 92.0, 40, 56, 50)]
    {
        conn.execute(
            "INSERT INTO candidate_markets (candidate_id, ticker, score_json) VALUES (?1, ?2, ?3)",
            params![
                id,
                ticker,
                json!({"ticker": ticker, "total": total, "from_c": from_c, "to_c": to_c, "window_min": 30,
                       "direction": "yes", "move_start_ts": MOVE_START, "max_print": max_print,
                       "n_prints": 12, "top_share": 0.3})
                .to_string()
            ],
        )
        .unwrap();
    }
}

async fn fx() -> Fx {
    fx_with("0").await
}

/// [`fx`] under another name, for a test whose first fixture shadows it.
async fn fresh() -> Fx {
    fx_with("0").await
}

/// The fixture with `PIT_SAMPLE_NON_R5` set to `sample_non_r5`.
async fn fx_with(sample_non_r5: &str) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    insert_candidate(&conn, CAND, "EV");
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
    let sample = sample_non_r5.to_string();
    let settings = Settings::from_lookup(move |k| match k {
        "ANTHROPIC_API_KEY" => Some("sk-ant-test".to_string()),
        "PIT_DATA" => Some(data.clone()),
        "PIT_SAMPLE_NON_R5" => Some(sample.clone()),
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

async fn run_id(fx: &Fx, id: i64, search_allowed: bool) -> FinalStatus {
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
    run_one(&deps, id, &now_fn).await.unwrap()
}

async fn run_with(fx: &Fx, search_allowed: bool) -> FinalStatus {
    run_id(fx, CAND, search_allowed).await
}

async fn run(fx: &Fx) -> FinalStatus {
    run_with(fx, true).await
}

// ---------------------------------------------------------------------------------------------------------
// Anthropic mock
// ---------------------------------------------------------------------------------------------------------

/// What the mock answers one kind of request with.
#[derive(Clone)]
enum Reply {
    Ok(Value),
    /// An error status (retried by the client for 5xx: three attempts).
    Status(u16),
}

/// The three answers plus an optional hook run when the Q1 (Sonnet) request arrives, before it is answered.
#[derive(Clone)]
struct Mocks {
    dossier: Reply,
    q1: Reply,
    q2: Reply,
    on_q1: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for Mocks {
    /// A clean dossier; Q1 buys at 0.70 and Q2 at 0.40 (at side mid 56 the maker limit is 58 and 0.61
    /// clears, so Q1 buys and Q2 is `probability`).
    fn default() -> Mocks {
        Mocks {
            dossier: Reply::Ok(dossier_reply()),
            q1: decision("claude-sonnet-5-6", "buy", 0.70),
            q2: decision("claude-haiku-5-5", "buy", 0.40),
            on_q1: None,
        }
    }
}

/// A well-formed dossier as Haiku would write it: nothing found.
fn dossier_json() -> Value {
    json!({
        "already_explained": false,
        "explaining_sources": [],
        "catalyst_before_close": true,
        "catalyst": {"what": "A scheduled decision", "when_utc": "2026-11-19T19:00:00Z", "source": null},
        "public_expectation": "silent",
        "expectation_basis": "No preview coverage found.",
        "expectation_sources": [],
        "market_type": "scheduled_decision",
        "summary": "Nothing public explains the move; a decision is scheduled before close.",
        "searches_used": 2
    })
}

fn dossier_reply() -> Value {
    json!({
        "id": "msg_d", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [
            {"type": "text", "text": "Searching."},
            {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "the decision"}},
            {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []},
            {"type": "text", "text": dossier_json().to_string()}
        ],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 20_000, "output_tokens": 400,
                  "server_tool_use": {"web_search_requests": 2}}
    })
}

fn decision_reply(model: &str, text: &str) -> Value {
    json!({
        "id": "msg_q", "type": "message", "role": "assistant", "model": model,
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1_000, "output_tokens": 50}
    })
}

fn decision(model: &str, decision: &str, probability: f64) -> Reply {
    Reply::Ok(decision_reply(
        model,
        &json!({"decision": decision, "probability": probability, "catalyst_used": true,
                "reason": "The flow is concentrated and nothing public explains it."})
        .to_string(),
    ))
}

fn q1(decision_word: &str, probability: f64) -> Reply {
    decision("claude-sonnet-5-6", decision_word, probability)
}

fn q2(decision_word: &str, probability: f64) -> Reply {
    decision("claude-haiku-5-5", decision_word, probability)
}

/// Every Anthropic request is counted and answered by its shape.
struct Anthropic {
    seen: Arc<AtomicUsize>,
    mocks: Mocks,
}

impl Respond for Anthropic {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        self.seen.fetch_add(1, Ordering::SeqCst);
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let reply = if body.get("tools").is_some() {
            assert_eq!(body["model"], "claude-haiku-5-5", "the dossier is Haiku's");
            &self.mocks.dossier
        } else if body["model"] == "claude-sonnet-5-6" {
            if let Some(hook) = &self.mocks.on_q1 {
                hook();
            }
            &self.mocks.q1
        } else {
            assert_eq!(body["model"], "claude-haiku-5-5", "{body}");
            &self.mocks.q2
        };
        match reply {
            Reply::Ok(v) => ResponseTemplate::new(200).set_body_json(v.clone()),
            Reply::Status(s) => ResponseTemplate::new(*s).set_body_json(
                json!({"type": "error", "error": {"type": "api_error", "message": "down"}}),
            ),
        }
    }
}

async fn mount_anthropic_with(fx: &Fx, mocks: Mocks) -> Arc<AtomicUsize> {
    let seen = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(Anthropic {
            seen: seen.clone(),
            mocks,
        })
        .mount(&fx.srv)
        .await;
    seen
}

async fn mount_anthropic(fx: &Fx) -> Arc<AtomicUsize> {
    mount_anthropic_with(fx, Mocks::default()).await
}

// ---------------------------------------------------------------------------------------------------------
// Kalshi and RSS mocks
// ---------------------------------------------------------------------------------------------------------

fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The market closes two days after `NOW`.
const CLOSE: i64 = NOW + 2 * 86_400;

fn market(ticker: &str, bid: f64, ask: f64) -> Value {
    json!({
        "ticker": ticker, "event_ticker": "EV", "series_ticker": "KXEV",
        "title": format!("Will the Fed cut ({ticker})?"),
        "yes_sub_title": "Dec 2026", "rules_primary": "Resolves Yes if the target rate is lowered.",
        "close_time": iso(CLOSE), "status": "active", "result": "",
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

/// The paper ledger's market (M-1 at `bid`/`ask`) and book reads; `no_levels` are the NO bids (price, qty)
/// as the API quotes them (YES asks at 100 - price); `expect` is how many book reads the test expects.
async fn mount_paper_book(fx: &Fx, (bid, ask): (f64, f64), no_levels: Value, expect: u64) {
    Mock::given(method("GET"))
        .and(path("/markets/M-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"market": market("M-1", bid, ask)})),
        )
        .mount(&fx.srv)
        .await;
    Mock::given(method("GET"))
        .and(path("/markets/M-1/orderbook"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"orderbook_fp": {"yes_dollars": [], "no_dollars": no_levels}}),
            ),
        )
        .expect(expect)
        .named("order book")
        .mount(&fx.srv)
        .await;
}

/// [`mount_paper_book`] for a YES mid of 56 (54/58): YES asks 10 at 56 c and 20 at 58 c.
async fn mount_paper(fx: &Fx, expect: u64) {
    mount_paper_book(
        fx,
        (54.0, 58.0),
        json!([["0.4200", "20.00"], ["0.4400", "10.00"]]),
        expect,
    )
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

/// `(policy, decision, reason)` of every `policy_decisions` row of candidate `id`, by policy.
fn decisions_of(conn: &Connection, id: i64) -> Vec<(String, String, String)> {
    conn.prepare(
        "SELECT policy, decision, COALESCE(reason, '') FROM policy_decisions WHERE candidate_id = ?1 ORDER BY policy",
    )
    .unwrap()
    .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn decisions(conn: &Connection) -> Vec<(String, String, String)> {
    decisions_of(conn, CAND)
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
        "SELECT id, ts, decision, reason, trade_id FROM policy_decisions WHERE candidate_id = ?1 AND policy = ?2",
        params![CAND, policy],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap()
}

/// `(side_mid_c, limit_c, size, prefilter_ok, has llm decision, has trade, probability, sampled)` of a row.
type Numbers = (
    Option<f64>,
    Option<i64>,
    Option<i64>,
    Option<bool>,
    bool,
    bool,
    Option<f64>,
    bool,
);

fn numbers_of(conn: &Connection, policy: &str) -> Numbers {
    conn.query_row(
        "SELECT side_mid_c, limit_c, size, prefilter_ok, llm_decision_id IS NOT NULL, trade_id IS NOT NULL,
                probability, sampled
         FROM policy_decisions WHERE candidate_id = ?1 AND policy = ?2",
        params![CAND, policy],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        },
    )
    .unwrap()
}

/// `(policy, contracts, cost_c, fill_kind)` of every paper trade, by policy.
fn trades(conn: &Connection) -> Vec<(String, i64, i64, String)> {
    conn.prepare(
        "SELECT policy, contracts, cost_c, fill_kind FROM paper_trades ORDER BY policy, id",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// `(policy, limit_c, size, status)` of every maker order, by policy.
fn orders(conn: &Connection) -> Vec<(String, i64, i64, String)> {
    conn.prepare("SELECT policy, limit_c, size, status FROM maker_orders ORDER BY policy, id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// `(policy, decision, probability)` of every `decisions_llm` row, by policy.
fn llm_decisions(conn: &Connection) -> Vec<(String, String, Option<f64>)> {
    conn.prepare("SELECT policy, decision, probability FROM decisions_llm ORDER BY policy")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// `(due_ts, status)` of every label row of candidate 1.
fn labels(conn: &Connection) -> Vec<(i64, String)> {
    conn.prepare("SELECT due_ts, status FROM labels WHERE candidate_id = 1 ORDER BY pass")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn wall_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

// ---------------------------------------------------------------------------------------------------------
// Policy tests (Task 6)
// ---------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn r5_pass_runs_q0_dossier_q1_q2_and_opens_two_shadow_fills_per_buy() {
    let fx = fx().await;
    // YES mid 45 (44/46): inside the 25..60 band, two days to close, tag news, print 50.
    let side_mid = 45.0;
    let (maker, taker, size) = (
        limit_maker_c(side_mid),
        limit_taker_c(side_mid),
        fixed_risk_contracts(side_mid),
    );
    assert_eq!((maker, taker, size), (47, 48, 33));
    // The threshold the models are told: the maker limit plus the 3-point margin.
    let (limit_shown, min_p) = buy_threshold(Side::Yes, Some(side_mid)).unwrap();
    assert_eq!((limit_shown, min_p), (maker, 0.50));
    assert!(probability_clears(0.50, maker) && !probability_clears(0.40, maker));
    mount_markets(&fx, Some((44.0, 46.0))).await;
    // YES asks: 20 at 45 c and 20 at 47 c (NO bids 55 and 53); the taker walk to 48 c takes 20 + 13.
    mount_paper_book(
        &fx,
        (44.0, 46.0),
        json!([["0.5500", "20.00"], ["0.5300", "20.00"]]),
        2,
    )
    .await;
    mount_rss(&fx).await;
    let seen = mount_anthropic_with(
        &fx,
        Mocks {
            q1: q1("buy", 0.50),
            q2: q2("buy", 0.40),
            ..Mocks::default()
        },
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "buy", "ok"),
            d("Q2", "no_buy", "probability"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 3, "dossier, Q1, Q2");
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=2".into())));
    assert_eq!(
        transitions(&fx.conn),
        vec![
            t("queued", "investigating", "start"),
            t("investigating", "decided", "buys=2")
        ]
    );

    // Two maker orders rest at the maker limit; two taker shadow fills walked the book to the taker limit.
    let expect_orders = |p: &str| (p.to_string(), maker as i64, size, "pending".to_string());
    assert_eq!(
        orders(&fx.conn),
        vec![expect_orders("Q0"), expect_orders("Q1")]
    );
    let cost = 20 * 45 + (size - 20) * 47;
    let expect_trade = |p: &str| (p.to_string(), size, cost, "taker".to_string());
    assert_eq!(
        trades(&fx.conn),
        vec![expect_trade("Q0"), expect_trade("Q1")]
    );

    // One dossier (not sampled) and one decision row per LLM policy.
    assert_eq!(
        count(&fx.conn, "SELECT COUNT(*) FROM dossiers WHERE sampled = 0"),
        1
    );
    assert_eq!(
        llm_decisions(&fx.conn),
        vec![
            ("Q1".into(), "buy".into(), Some(0.50)),
            ("Q2".into(), "buy".into(), Some(0.40)),
        ]
    );

    // The rows: the maker limit is the row's limit, the taker limit, the maker order and the size are in the
    // detail, the probability is the model's.
    assert_eq!(
        numbers_of(&fx.conn, "Q0"),
        (
            Some(side_mid),
            Some(maker as i64),
            Some(size),
            Some(true),
            false,
            true,
            None,
            false
        )
    );
    assert_eq!(
        numbers_of(&fx.conn, "Q1"),
        (
            Some(side_mid),
            Some(maker as i64),
            Some(size),
            Some(true),
            true,
            true,
            Some(0.50),
            false
        )
    );
    assert_eq!(
        numbers_of(&fx.conn, "Q2"),
        (
            Some(side_mid),
            None,
            None,
            Some(true),
            true,
            false,
            Some(0.40),
            false
        )
    );
    let order_ids: Vec<i64> = fx
        .conn
        .prepare("SELECT id FROM maker_orders ORDER BY policy")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (policy, order_id) in ["Q0", "Q1"].into_iter().zip(order_ids) {
        let detail = detail_of(&fx.conn, policy);
        assert_eq!(detail["limit_taker_c"], taker, "{policy}: {detail}");
        assert_eq!(detail["maker_order_id"], order_id, "{policy}: {detail}");
        assert_eq!(detail["size"], size, "{policy}: {detail}");
        assert_eq!(
            detail["max_open_per_event"], MAX_OPEN_PER_EVENT,
            "{policy}: {detail}"
        );
    }
    let q1_detail = detail_of(&fx.conn, "Q1");
    assert_eq!(q1_detail["decision"], "buy", "{q1_detail}");
    assert_eq!(q1_detail["catalyst_used"], true, "{q1_detail}");
    assert_eq!(q1_detail["min_probability"], min_p, "{q1_detail}");
    let q2_detail = detail_of(&fx.conn, "Q2");
    assert_eq!(q2_detail["decision"], "buy", "{q2_detail}");
    assert!(q2_detail.get("maker_order_id").is_none(), "{q2_detail}");

    // One label pass at move start + 48 h (REVIEW FOCUS 7); one event per decision; the Bing request.
    assert_eq!(
        labels(&fx.conn),
        vec![(MOVE_START + PASS_OFFSETS_S[0], "pending".to_string())]
    );
    assert_eq!(PASS_OFFSETS_S[0], 48 * 3600);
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
async fn r5_failure_makes_no_model_call_and_no_label() {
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
    assert_eq!(seen.load(Ordering::SeqCst), 0, "no model call");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM llm_calls"), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM dossiers"), 0);
    assert_eq!(labels(&fx.conn), vec![], "no label row on an R5 failure");
    let (ok, why, mid, sampled): (bool, String, f64, bool) = fx
        .conn
        .query_row(
            "SELECT prefilter_ok, prefilter_reason, side_mid_c, sampled FROM policy_decisions WHERE policy = 'Q0'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (ok, why.as_str(), mid, sampled),
        (false, "side_price", 70.0, false)
    );
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=0".into())));
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM maker_orders"), 0);
}

#[tokio::test]
async fn sampled_r5_failure_runs_dossier_and_shadow_decisions_without_buying() {
    // Every candidate is in the shadow sample.
    let fx = fx_with("1.0").await;
    assert_eq!(fx.settings.sample_non_r5, 1.0);
    // YES mid 70 fails R5; the maker limit would be 72, so 0.80 clears and 0.40 does not.
    let maker = limit_maker_c(70.0);
    assert!(probability_clears(0.80, maker) && !probability_clears(0.40, maker));
    mount_markets(&fx, Some((69.0, 71.0))).await;
    mount_paper(&fx, 0).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic_with(
        &fx,
        Mocks {
            q1: q1("buy", 0.80),
            q2: q2("buy", 0.40),
            ..Mocks::default()
        },
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "no_buy", "prefilter:side_price"),
            d("Q1", "no_buy", "prefilter:side_price"),
            d("Q2", "no_buy", "prefilter:side_price"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 3, "dossier, Q1, Q2");
    assert_eq!(
        count(&fx.conn, "SELECT COUNT(*) FROM dossiers WHERE sampled = 1"),
        1
    );
    assert_eq!(
        llm_decisions(&fx.conn),
        vec![
            ("Q1".into(), "buy".into(), Some(0.80)),
            ("Q2".into(), "buy".into(), Some(0.40)),
        ]
    );
    for policy in ["Q0", "Q1", "Q2"] {
        let n = numbers_of(&fx.conn, policy);
        assert!(n.7, "{policy} is sampled");
        assert!(!n.5, "{policy} never buys");
        assert_eq!(n.3, Some(false), "{policy} failed R5");
    }
    assert_eq!(numbers_of(&fx.conn, "Q1").6, Some(0.80));
    assert_eq!(numbers_of(&fx.conn, "Q2").6, Some(0.40));
    assert_eq!(detail_of(&fx.conn, "Q1")["shadow_decision"], "shadow_buy");
    assert_eq!(
        detail_of(&fx.conn, "Q2")["shadow_decision"],
        "shadow_no_buy"
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM maker_orders"), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 0);
    assert_eq!(
        labels(&fx.conn),
        vec![(MOVE_START + PASS_OFFSETS_S[0], "pending".to_string())]
    );
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=0".into())));
}

#[tokio::test]
async fn sampled_candidate_never_buys_even_when_r5_passes_on_a_later_view() {
    // Spec 8: a sampled policy never buys. Q0's view fails R5 (YES mid 70); by Q1's and Q2's own reads the
    // mid is 45 and R5 passes, but the candidate is still sampled, so both stay shadow decisions.
    let fx = fx_with("1.0").await;
    mount_markets_times(&fx, Some((69.0, 71.0)), Some(1)).await;
    mount_markets(&fx, Some((44.0, 46.0))).await;
    mount_paper(&fx, 0).await;
    mount_rss(&fx).await;
    // At side mid 45 the maker limit is 47: 0.80 clears, 0.40 does not.
    let maker = limit_maker_c(45.0);
    assert!(probability_clears(0.80, maker) && !probability_clears(0.40, maker));
    let seen = mount_anthropic_with(
        &fx,
        Mocks {
            q1: q1("buy", 0.80),
            q2: q2("buy", 0.40),
            ..Mocks::default()
        },
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "no_buy", "prefilter:side_price"),
            d("Q1", "no_buy", "sampled"),
            d("Q2", "no_buy", "sampled"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 3, "dossier, Q1, Q2");
    assert_eq!(
        count(&fx.conn, "SELECT COUNT(*) FROM dossiers WHERE sampled = 1"),
        1
    );
    assert_eq!(numbers_of(&fx.conn, "Q0").3, Some(false), "Q0 failed R5");
    for policy in ["Q1", "Q2"] {
        let n = numbers_of(&fx.conn, policy);
        assert_eq!(n.3, Some(true), "{policy}: R5 passed on its own view");
        assert!(n.7, "{policy} is sampled");
        assert!(n.4, "{policy} has its model decision");
        assert!(!n.5, "{policy} never buys");
    }
    assert_eq!(numbers_of(&fx.conn, "Q1").6, Some(0.80));
    assert_eq!(detail_of(&fx.conn, "Q1")["shadow_decision"], "shadow_buy");
    assert_eq!(
        detail_of(&fx.conn, "Q2")["shadow_decision"],
        "shadow_no_buy"
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM maker_orders"), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 0);
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=0".into())));
}

/// REVIEW FOCUS 2: under search pressure no dossier is built, but a dossier already stored still decides.
#[tokio::test]
async fn search_pressure_skips_the_dossier_but_a_stored_dossier_still_decides() {
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    // Book reads: candidate 1's Q0, then candidate 2's Q0 and Q1.
    mount_paper(&fx, 3).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;

    assert_eq!(run_with(&fx, false).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "cap_skipped:search_pressure"),
            d("Q2", "no_buy", "cap_skipped:search_pressure"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM dossiers"), 0);
    assert_eq!(detail_of(&fx.conn, "Q1")["stage"], "dossier");
    assert_eq!(
        labels(&fx.conn).len(),
        1,
        "R5 passed: the label is scheduled"
    );

    // A second candidate whose dossier was built earlier (before the pressure): Q1 and Q2 decide on it.
    insert_candidate(&fx.conn, 2, "EV");
    fx.conn
        .execute(
            "INSERT INTO dossiers (candidate_id, ts, already_explained, catalyst_before_close, public_expectation,
                 expectation_basis, market_type, summary, sources_json, searches_used, sampled)
             VALUES (2, ?1, 0, 0, 'silent', 'Nothing found.', 'other', 'Nothing public explains it.',
                     '{\"explaining\":[],\"expectation\":[]}', 1, 0)",
            [NOW - 60],
        )
        .unwrap();
    assert_eq!(run_id(&fx, 2, false).await, FinalStatus::Decided);
    assert_eq!(
        decisions_of(&fx.conn, 2),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "buy", "ok"),
            d("Q2", "no_buy", "probability"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 2, "Q1 and Q2, no dossier");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM dossiers"), 1);
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM decisions_llm WHERE candidate_id = 2"
        ),
        2
    );
}

/// REVIEW FOCUS 2: at the daily cap the governor refuses the dossier; Q0 spends nothing and still buys.
#[tokio::test]
async fn spend_at_the_cap_refuses_every_call() {
    let fx = fx().await;
    assert_eq!(fx.settings.daily_usd_cap, 1.50);
    // The governor sums today's spend by the wall clock.
    fx.conn
        .execute(
            "INSERT INTO llm_calls (ts, role, model_requested, cost_usd, status)
             VALUES (?1, 'dossier', 'claude-haiku-5-5', 1.50, 'ok')",
            [wall_now()],
        )
        .unwrap();
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "cap_skipped:day"),
            d("Q2", "no_buy", "cap_skipped:day"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 0, "refused before any request");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM dossiers"), 0);
    assert_eq!(
        count(&fx.conn, "SELECT COUNT(*) FROM llm_calls"),
        1,
        "only the seeded spend"
    );
    assert_eq!(labels(&fx.conn).len(), 1);
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=1".into())));
}

/// REVIEW FOCUS 3: a probability outside 0..1 is `bad_output` on the policy row, the `decisions_llm` row and
/// the raw reply in `llm_calls`; the other policy is unaffected.
#[tokio::test]
async fn bad_decision_output_is_bad_output_with_raw_kept() {
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    // Q0 and Q2 buy.
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic_with(
        &fx,
        Mocks {
            q1: q1("buy", 1.2),
            q2: q2("buy", 0.70),
            ..Mocks::default()
        },
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "bad_output"),
            d("Q2", "buy", "ok"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 3);
    assert_eq!(
        llm_decisions(&fx.conn),
        vec![
            ("Q1".into(), "bad_output".into(), Some(1.2)),
            ("Q2".into(), "buy".into(), Some(0.70)),
        ]
    );
    let n = numbers_of(&fx.conn, "Q1");
    assert!(n.4, "the row points at its decisions_llm row");
    assert_eq!(n.6, Some(1.2), "the number the model gave is kept");
    assert!(!n.5);
    let detail = detail_of(&fx.conn, "Q1");
    assert_eq!(detail["decision"], "bad_output", "{detail}");
    assert!(
        detail["bad_output"]
            .as_str()
            .is_some_and(|s| s.contains("probability")),
        "{detail}"
    );
    let raw: String = fx
        .conn
        .query_row(
            "SELECT response_json FROM llm_calls WHERE role = 'decide_q1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(raw.contains("1.2"), "{raw}");
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=2".into())));
}

/// A refused taker fill does not undo the buy: the maker order rests and the row says `taker_refused:<why>`.
#[tokio::test]
async fn taker_refusal_keeps_the_maker_order() {
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    // An empty book: nothing to walk.
    mount_paper_book(&fx, (54.0, 58.0), json!([]), 1).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic_with(
        &fx,
        Mocks {
            q1: q1("no_buy", 0.30),
            ..Mocks::default()
        },
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "taker_refused:no_liquidity"),
            d("Q1", "no_buy", "llm_no_buy"),
            d("Q2", "no_buy", "probability"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 3);
    let (side_mid, maker, size) = (56.0, limit_maker_c(56.0), fixed_risk_contracts(56.0));
    assert_eq!((maker, size), (58, 26));
    assert_eq!(
        orders(&fx.conn),
        vec![("Q0".into(), maker as i64, size, "pending".into())]
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 0);
    let q0 = row_of(&fx.conn, "Q0");
    assert_eq!(q0.4, None, "no taker trade");
    assert_eq!(numbers_of(&fx.conn, "Q0").0, Some(side_mid));
    let detail = detail_of(&fx.conn, "Q0");
    assert_eq!(detail["best_ask_c"], Value::Null, "{detail}");
    assert_eq!(detail["depth_at_or_under_limit"], 0, "{detail}");
    assert_eq!(detail["top_levels"], json!([]), "{detail}");
    assert_eq!(detail["limit_taker_c"], limit_taker_c(side_mid), "{detail}");
    assert_eq!(detail["size"], size, "{detail}");
    assert!(detail["maker_order_id"].is_i64(), "{detail}");
    assert_eq!(
        status(&fx.conn),
        ("decided".into(), Some("buys=1".into())),
        "the buy counts"
    );
}

#[tokio::test]
async fn dossier_error_and_decision_error_are_per_policy() {
    // The dossier call fails on every attempt: Q1 and Q2 record it, Q0 is unaffected.
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic_with(
        &fx,
        Mocks {
            dossier: Reply::Status(500),
            ..Mocks::default()
        },
    )
    .await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "dossier_error"),
            d("Q2", "no_buy", "dossier_error"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 3, "three attempts, one call");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM dossiers"), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM decisions_llm"), 0);
    for policy in ["Q1", "Q2"] {
        let detail = detail_of(&fx.conn, policy);
        assert!(
            detail["error"].as_str().is_some_and(|s| !s.is_empty()),
            "{policy}: {detail}"
        );
    }
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=1".into())));

    // The dossier is fine, Sonnet fails and Haiku answers: Q1 is `review_error`, Q2 decides.
    let fx = fresh().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic_with(
        &fx,
        Mocks {
            q1: Reply::Status(500),
            q2: q2("buy", 0.70),
            ..Mocks::default()
        },
    )
    .await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "review_error"),
            d("Q2", "buy", "ok"),
        ]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 5, "dossier, Sonnet x3, Haiku");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM dossiers"), 1);
    assert_eq!(
        llm_decisions(&fx.conn),
        vec![("Q2".into(), "buy".into(), Some(0.70))]
    );
    let detail = detail_of(&fx.conn, "Q1");
    assert!(
        detail["error"].as_str().is_some_and(|s| !s.is_empty()),
        "{detail}"
    );
    assert!(detail["dossier_id"].is_i64(), "{detail}");
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=2".into())));
}

/// Staleness is per policy: the clock passes the deadline while Sonnet answers, so Q1 is stale after its call
/// (its decision row stored) and Q2 is stale before its call; Q0 bought.
#[tokio::test]
async fn stale_is_per_policy_after_the_dossier() {
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let clock = fx.clock.clone();
    let seen = mount_anthropic_with(
        &fx,
        Mocks {
            on_q1: Some(Arc::new(move || {
                clock.store(CREATED + MAX_ELAPSED_S + 60, Ordering::SeqCst);
            })),
            ..Mocks::default()
        },
    )
    .await;

    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "stale"),
            d("Q2", "no_buy", "stale"),
        ]
    );
    assert_eq!(
        seen.load(Ordering::SeqCst),
        2,
        "the dossier and Q1; Q2 never calls"
    );
    let q1 = detail_of(&fx.conn, "Q1");
    assert_eq!(q1["stale"], "elapsed_20min", "{q1}");
    assert_eq!(q1["review_s"], MAX_ELAPSED_S + 60 - 300, "{q1}");
    assert!(numbers_of(&fx.conn, "Q1").4, "Q1's decision row is kept");
    let q2 = detail_of(&fx.conn, "Q2");
    assert_eq!(q2["stale"], "elapsed_20min", "{q2}");
    assert!(!numbers_of(&fx.conn, "Q2").4);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM decisions_llm"), 1);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 1);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM maker_orders"), 1);
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=1".into())));
}

// ---------------------------------------------------------------------------------------------------------
// Candidate-level tests (Task 2)
// ---------------------------------------------------------------------------------------------------------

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
    assert_eq!(labels(&fx.conn), vec![]);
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
    let seen = mount_anthropic(&fx).await;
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
    assert_eq!(
        seen.load(Ordering::SeqCst),
        0,
        "no paid research past the deadline"
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 0);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM maker_orders"), 0);
    // R5 passed on Q0's view, so the label is still scheduled.
    assert_eq!(labels(&fx.conn).len(), 1);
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
async fn recover_on_boot_cancels_orphan_maker_orders() {
    // `open_fills` places the maker order before the row is recorded, so a crash in between leaves a pending
    // order for a policy whose row will say `error`. Recovery cancels it; an order whose policy did record
    // its row stays pending.
    let fx = fx().await;
    fx.conn
        .execute(
            "UPDATE candidates SET status = 'investigating' WHERE id = 1",
            [],
        )
        .unwrap();
    let place = |policy: Policy| -> i64 {
        let req = PlaceRequest {
            policy,
            candidate_id: CAND,
            event_ticker: "EV",
            ticker: "M-1",
            series_ticker: "KXEV",
            side: Side::Yes,
            limit_c: 47,
            size: 33,
            close_ts: CLOSE,
            now: NOW,
        };
        match maker::place(&fx.conn, &fx.log, &req).unwrap() {
            PlaceOutcome::Placed(id) => id,
            other => panic!("expected Placed, got {other:?}"),
        }
    };
    // Q0 bought and recorded its row; Q1 placed its order and crashed before its row.
    let q0_order = place(Policy::Q0);
    let q1_order = place(Policy::Q1);
    fx.conn
        .execute(
            "INSERT INTO policy_decisions (candidate_id, policy, ts, decision, reason, detail_json)
             VALUES (1, 'Q0', ?1, 'buy', 'ok', ?2)",
            params![NOW, json!({"maker_order_id": q0_order}).to_string()],
        )
        .unwrap();

    assert_eq!(recover_on_boot(&fx.conn, &fx.log).unwrap(), 1);
    let order = |id: i64| -> (String, Option<String>, Option<i64>) {
        fx.conn
            .query_row(
                "SELECT status, reason, trade_id FROM maker_orders WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    assert_eq!(
        order(q1_order),
        ("unfilled".into(), Some("restart".into()), None)
    );
    assert_eq!(order(q0_order), ("pending".into(), None, None));
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "no_buy", "error"),
            d("Q2", "no_buy", "error"),
        ]
    );
    let cancelled: Vec<(i64, String)> = fx
        .conn
        .prepare(
            "SELECT json_extract(payload, '$.order_id'), json_extract(payload, '$.reason') FROM events
             WHERE kind = 'maker_order' AND json_extract(payload, '$.to') = 'unfilled'",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(cancelled, vec![(q1_order, "restart".to_string())]);
    let log = std::fs::read_dir(fx._dir.path().join("logs"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect::<String>();
    assert!(
        log.contains("\"to\":\"unfilled\"") && log.contains("\"reason\":\"restart\""),
        "{log}"
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 0);
    assert_eq!(status(&fx.conn), ("failed".into(), Some("restart".into())));
    // Nothing left: a second boot cancels nothing.
    assert_eq!(recover_on_boot(&fx.conn, &fx.log).unwrap(), 0);
    assert_eq!(order(q0_order).0, "pending");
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
    // /markets reads: the start (Q0's snapshot) and Q1's before its call; the third (Q1's fresh view after the
    // call) fails, after Q1's decision was stored.
    mount_markets_times(&fx, Some((54.0, 58.0)), Some(2)).await;
    Mock::given(method("GET"))
        .and(path("/markets"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&fx.srv)
        .await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;

    assert_eq!(run(&fx).await, FinalStatus::Requeued);
    assert_eq!(decisions(&fx.conn), vec![d("Q0", "buy", "ok")]);
    assert_eq!(seen.load(Ordering::SeqCst), 2, "the dossier and Q1");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM dossiers"), 1);
    assert_eq!(
        llm_decisions(&fx.conn),
        vec![("Q1".into(), "buy".into(), Some(0.70))]
    );
    let q0 = row_of(&fx.conn, "Q0");

    // Kalshi is back; the retry reuses the dossier and Q1's stored decision and calls Haiku for Q2 only.
    fx.srv.reset().await;
    fx.clock.store(NOW + 60, Ordering::SeqCst);
    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 1).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(seen.load(Ordering::SeqCst), 1, "Q2's call only");
    assert_eq!(
        decisions(&fx.conn),
        vec![
            d("Q0", "buy", "ok"),
            d("Q1", "buy", "ok"),
            d("Q2", "no_buy", "probability"),
        ]
    );
    assert_eq!(row_of(&fx.conn, "Q0"), q0, "Q0's row is not rewritten");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM dossiers"), 1);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM decisions_llm"), 2);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 2);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM maker_orders"), 2);
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM searches WHERE candidate_id = 1"
        ),
        1,
        "the Bing request is not repeated"
    );
    assert_eq!(labels(&fx.conn).len(), 1, "scheduled once");
    assert_eq!(status(&fx.conn), ("decided".into(), Some("buys=2".into())));
}

#[tokio::test]
async fn existing_trade_is_not_filled_again() {
    let fx = fx().await;
    mount_markets(&fx, Some((54.0, 58.0))).await;
    // Q0 and Q1 buy.
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    mount_anthropic(&fx).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    let trade = row_of(&fx.conn, "Q0").4;
    assert!(trade.is_some());
    let order_id: i64 = fx
        .conn
        .query_row("SELECT id FROM maker_orders WHERE policy = 'Q0'", [], |r| {
            r.get(0)
        })
        .unwrap();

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
    let seen = mount_anthropic(&fx).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(seen.load(Ordering::SeqCst), 0, "Q1 and Q2 are done");
    let q0 = row_of(&fx.conn, "Q0");
    assert_eq!((q0.2.as_str(), q0.4), ("buy", trade));
    let detail = detail_of(&fx.conn, "Q0");
    assert_eq!(detail["reused_trade"], true, "{detail}");
    assert_eq!(detail["maker_order_id"], order_id, "{detail}");
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM paper_trades"), 2);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM maker_orders"), 2);
}

/// Spec section 10, steady state: a move that keeps scoring (the same event and direction three times over three
/// minutes) is one candidate with one decision row per policy and, once R5 passed, its one label pass.
#[tokio::test]
async fn a_repeating_move_is_one_candidate_one_label_three_decisions() {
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
        labels(&fx.conn),
        vec![],
        "candidate creation no longer schedules the label"
    );

    mount_markets(&fx, Some((54.0, 58.0))).await;
    mount_paper(&fx, 2).await;
    mount_rss(&fx).await;
    let seen = mount_anthropic(&fx).await;
    assert_eq!(run(&fx).await, FinalStatus::Decided);
    assert_eq!(seen.load(Ordering::SeqCst), 3);
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM llm_calls"), 3);
    assert_eq!(
        count(
            &fx.conn,
            "SELECT COUNT(*) FROM policy_decisions WHERE candidate_id = 1"
        ),
        3
    );
    assert_eq!(
        labels(&fx.conn),
        vec![(MOVE_START + PASS_OFFSETS_S[0], "pending".to_string())]
    );
    assert_eq!(count(&fx.conn, "SELECT COUNT(*) FROM candidates"), 1);
}
