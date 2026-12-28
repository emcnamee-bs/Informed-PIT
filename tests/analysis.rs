//! `informed-pit analysis`: counterfactual tables, result caching and the text rendering.

use std::collections::HashMap;
use std::time::Duration;

use informed_pit::eventlog::EventLog;
use informed_pit::http::Http;
use informed_pit::kalshi::{taker_fee_cents, Client};
use informed_pit::{analysis, db, run};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 2026-11-18 14:00:00 UTC: the run starts here.
const START: i64 = 1_795_010_400;
const DAY: i64 = 86_400;

struct Fx {
    dir: TempDir,
    conn: Connection,
}

fn started() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    run::start(&conn, &EventLog::new(dir.path()), START).unwrap();
    Fx { dir, conn }
}

fn http(dir: &std::path::Path) -> Http {
    Http::with_spacing(EventLog::new(dir), HashMap::new())
        .with_backoff_base(Duration::from_millis(1))
}

/// A candidate with one member market whose score says `from_c` -> `to_c` with a biggest print of `max_print`.
#[allow(clippy::too_many_arguments)]
fn candidate(
    conn: &Connection,
    id: i64,
    direction: &str,
    series_tag: &str,
    ticker: &str,
    from_c: f64,
    to_c: f64,
    max_print: i64,
    created: i64,
) {
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts,
                                 best_to_c, from_c, series_tag)
         VALUES (?1, ?2, ?3, ?4, 90, 'decided', ?5, ?5, ?6, ?7, ?8)",
        params![
            id,
            format!("EV{id}"),
            direction,
            created - 600,
            created,
            to_c,
            from_c,
            series_tag
        ],
    )
    .unwrap();
    let score = json!({
        "ticker": ticker, "total": 90.0, "from_c": from_c, "to_c": to_c,
        "max_print": max_print, "n_prints": 5, "top_share": 0.5
    });
    conn.execute(
        "INSERT INTO candidate_markets (candidate_id, ticker, score_json) VALUES (?1, ?2, ?3)",
        params![id, ticker, score.to_string()],
    )
    .unwrap();
}

fn decision(conn: &Connection, id: i64, policy: &str, prefilter_ok: Option<i64>, decision: &str) {
    conn.execute(
        "INSERT INTO policy_decisions (candidate_id, policy, ts, prefilter_ok, decision) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, policy, START + 10, prefilter_ok, decision],
    )
    .unwrap();
}

fn cache_result(conn: &Connection, ticker: &str, result: &str) {
    run::kv_set(conn, &format!("result:{ticker}"), result).unwrap();
}

fn bucket<'a>(table: &'a Value, name: &str) -> &'a Value {
    table
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["bucket"] == name)
        .unwrap_or_else(|| panic!("no bucket {name} in {table}"))
}

fn offline_client(http: &Http) -> Client<'_> {
    Client::with_base(http, "http://127.0.0.1:1")
}

/// Seeds the two hand-checked candidates and an unresolved one:
/// A: direction no, 80 -> 38 (side price 62), market resolved no: a win.
/// B: direction yes, 20 -> 31 (side price 31), market resolved no: a loss.
/// C: no cached result (unresolved). D: created before the run (ignored).
fn seed(c: &Connection) {
    candidate(c, 1, "no", "news", "TA", 80.0, 38.0, 300, START + 100);
    candidate(c, 2, "yes", "sports", "TB", 20.0, 31.0, 20, START + 200);
    candidate(c, 3, "yes", "sports", "TC", 10.0, 50.0, 5000, START + 300);
    candidate(c, 4, "yes", "news", "TD", 10.0, 50.0, 5000, START - DAY);
    cache_result(c, "TA", "no");
    cache_result(c, "TB", "no");
    cache_result(c, "TD", "yes");
    decision(c, 1, "Q0", Some(1), "buy");
    decision(c, 1, "Q1", None, "no_buy");
    decision(c, 1, "Q2", None, "no_buy");
    decision(c, 2, "Q0", Some(0), "no_buy");
    decision(c, 2, "Q1", None, "no_buy");
    decision(c, 3, "Q0", None, "buy");
}

#[tokio::test]
async fn counterfactual_buckets_from_seeded_results() {
    let f = started();
    let c = &f.conn;
    seed(c);
    // A real Q0 maker trade on candidate 1: filled at 65 (3 above the candidate price), settled for 830.
    c.execute(
        "INSERT INTO paper_trades (id, candidate_id, policy, event_ticker, ticker, side, contracts, cost_c, fee_c,
                                   avg_price_c, levels_json, close_ts, opened_ts, status, fill_kind)
         VALUES (1, 1, 'Q0', 'EV1', 'TA', 'no', 25, 1625, 45, 65, '[]', ?1, ?2, 'settled', 'maker')",
        params![START + DAY, START + 150],
    )
    .unwrap();
    c.execute(
        "INSERT INTO settlements (trade_id, result, payout_c, pnl_c, settled_ts) VALUES (1, 'no', 2500, 830, ?1)",
        [START + DAY],
    )
    .unwrap();

    let h = http(f.dir.path());
    let v = analysis::build(&offline_client(&h), c, START + 2 * DAY, false)
        .await
        .unwrap();

    // By hand: A wins 2500 - 25*62 - fee(25, 62); B loses 25*31 + fee(25, 31).
    let fee_a = taker_fee_cents(25, 62);
    let fee_b = taker_fee_cents(25, 31);
    assert_eq!((fee_a, fee_b), (42, 38));
    let pnl_a = 2500 - 25 * 62 - fee_a;
    let pnl_b = -25 * 31 - fee_b;
    assert_eq!((pnl_a, pnl_b), (908, -813));
    let cf = &v["counterfactual"];
    assert_eq!(cf["resolved"], 2);
    assert_eq!(cf["unresolved"], 1);
    assert_eq!(v["unresolved"], 1);
    let all = &cf["all"];
    assert_eq!((&all["n"], &all["wins"]), (&json!(2), &json!(1)));
    assert_eq!(all["win_rate"], 0.5);
    assert_eq!(all["pnl_c"], pnl_a + pnl_b);
    assert_eq!(all["per_contract_c"], 1.9); // 95 / 50
    assert_eq!(all["avg_px"], 46.5);

    let by_dir = &cf["by_direction"];
    assert_eq!(bucket(by_dir, "no")["wins"], 1);
    assert_eq!(bucket(by_dir, "no")["pnl_c"], pnl_a);
    assert_eq!(bucket(by_dir, "yes")["wins"], 0);
    assert_eq!(bucket(by_dir, "yes")["per_contract_c"], -32.52); // -813 / 25

    let by_dec = &cf["by_policy_decision"];
    assert_eq!(bucket(by_dec, "Q0 buy")["n"], 1);
    assert_eq!(bucket(by_dec, "Q0 buy")["wins"], 1);
    assert_eq!(bucket(by_dec, "Q0 no_buy")["n"], 1);
    assert_eq!(bucket(by_dec, "Q0 no_buy")["wins"], 0);
    assert_eq!(bucket(by_dec, "Q1 no_buy")["n"], 2);
    assert_eq!(bucket(by_dec, "Q1 buy")["n"], 0);
    assert_eq!(bucket(by_dec, "Q2 no_buy")["n"], 1);
    assert_eq!(bucket(by_dec, "Q2 buy")["n"], 0);

    let by_tag = &cf["by_series_tag"];
    assert_eq!(bucket(by_tag, "news")["pnl_c"], pnl_a);
    assert_eq!(bucket(by_tag, "sports")["pnl_c"], pnl_b);

    let by_px = &cf["by_side_price"];
    assert_eq!(by_px.as_array().unwrap().len(), 5);
    assert_eq!(bucket(by_px, "[60,75)")["wins"], 1);
    assert_eq!(bucket(by_px, "[0,40)")["n"], 1);
    assert_eq!(bucket(by_px, "[40,60)")["n"], 0);
    assert_eq!(bucket(by_px, "[85,101)")["n"], 0);

    let by_print = &cf["by_max_print"];
    assert_eq!(by_print.as_array().unwrap().len(), 4);
    assert_eq!(bucket(by_print, "[200,1000)")["wins"], 1);
    assert_eq!(bucket(by_print, "[0,50)")["n"], 1);
    assert_eq!(bucket(by_print, "[1000,inf)")["n"], 0);

    // No labels stored: every in-window candidate (resolved or not) is incomplete.
    assert_eq!(v["labels"]["incomplete"], 3);
    assert_eq!(bucket(&cf["by_label"], "incomplete")["n"], 2);

    // Funnel: three in the window (D is before it), all decided; Q0's prefilter passed for A only; Q0 bought
    // A and C (one maker fill, no taker fill, nothing unfilled).
    let fun = &v["funnel"];
    assert_eq!(fun["candidates"], 3);
    assert_eq!(fun["decided"], 3);
    assert_eq!(fun["prefilter_passed"], 1);
    assert_eq!(fun["dossiers"], 0);
    assert_eq!(
        fun["buys"]["Q0"],
        json!({"buys": 2, "maker": 1, "taker": 0, "maker_unfilled": 0})
    );
    assert_eq!(
        fun["buys"]["Q2"],
        json!({"buys": 0, "maker": 0, "taker": 0, "maker_unfilled": 0})
    );

    // Slippage: Q0's one settled maker trade made 830 against 908 at the candidate price, filled 3 c above it.
    let slip = &v["slippage"]["Q0 maker"];
    assert_eq!(slip["n"], 1);
    assert_eq!(slip["actual_pnl_c"], 830);
    assert_eq!(slip["counterfactual_pnl_c"], pnl_a);
    assert_eq!(slip["avg_slip_c"], 3.0);
    assert_eq!(v["slippage"]["Q0 taker"]["n"], 0);
    assert_eq!(v["slippage"]["Q2 maker"]["n"], 0);
    assert_eq!(v["slippage"].as_object().unwrap().len(), 6);

    // Policies: the verdict plus win rate and average win / loss over settled trades, per policy and fill kind.
    let q0 = &v["policies"]["Q0 maker"];
    assert_eq!(q0["verdict"]["n"], 1);
    assert_eq!(q0["verdict"]["pnl_c"], 830);
    assert_eq!(q0["win_rate"], 1.0);
    assert_eq!(q0["avg_win_c"], 830.0);
    assert_eq!(q0["avg_loss_c"], Value::Null);
    assert_eq!(v["policies"]["Q0 taker"]["verdict"]["n"], 0);
    assert_eq!(v["policies"]["Q2 maker"]["win_rate"], Value::Null);
    assert_eq!(v["policies"].as_object().unwrap().len(), 6);

    // No dossiers, no model decisions, no maker orders: the new sections are empty but present.
    assert_eq!(
        bucket(&v["dossier"]["by_catalyst"], "catalyst_before_close")["n"],
        0
    );
    assert_eq!(v["agreement"]["n"], 0);
    assert_eq!(v["agreement"]["rate"], Value::Null);
    assert_eq!(v["selection"]["Q1"]["n"], 0);
    assert_eq!(v["maker_fills"]["resolved"], 0);
}

/// A `dossiers` row with the three fields the cross-tabs read.
fn dossier_row(
    conn: &Connection,
    candidate_id: i64,
    already_explained: i64,
    catalyst_before_close: i64,
    expectation: &str,
) {
    conn.execute(
        "INSERT INTO dossiers (candidate_id, ts, already_explained, catalyst_before_close, public_expectation,
                               market_type, summary, searches_used)
         VALUES (?1, ?2, ?3, ?4, ?5, 'other', 's', 1)",
        params![
            candidate_id,
            START + 20,
            already_explained,
            catalyst_before_close,
            expectation
        ],
    )
    .unwrap();
}

/// Sets a policy row's decision and marks it as one that reached the model (a `decisions_llm` row behind it).
fn llm_decided(conn: &Connection, candidate_id: i64, policy: &str, decision: &str) {
    conn.execute(
        "INSERT INTO decisions_llm (candidate_id, policy, ts, decision, probability) VALUES (?1, ?2, ?3, ?4, 0.5)",
        params![candidate_id, policy, START + 30, decision],
    )
    .unwrap();
    let id = conn.last_insert_rowid();
    let n = conn
        .execute(
            "UPDATE policy_decisions SET decision = ?1, llm_decision_id = ?2 WHERE candidate_id = ?3 AND policy = ?4",
            params![decision, id, candidate_id, policy],
        )
        .unwrap();
    if n == 0 {
        conn.execute(
            "INSERT INTO policy_decisions (candidate_id, policy, ts, decision, llm_decision_id) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![candidate_id, policy, START + 40, decision, id],
        )
        .unwrap();
    }
}

#[tokio::test]
async fn dossier_cross_tabs_and_agreement_from_seeded_rows() {
    let f = started();
    let c = &f.conn;
    seed(c);
    // A (a win): no explanation, a catalyst, the public favours the move. B (a loss): explained, no
    // catalyst, silent. C (unresolved): a dossier too, left out of the outcome tables.
    dossier_row(c, 1, 0, 1, "favours_move");
    dossier_row(c, 2, 1, 0, "silent");
    dossier_row(c, 3, 0, 0, "against_move");
    // Q1 and Q2 both decided A (agree: both buy) and B (Q1 buy, Q2 no_buy); C reached Q1 only.
    llm_decided(c, 1, "Q1", "buy");
    llm_decided(c, 1, "Q2", "buy");
    llm_decided(c, 2, "Q1", "buy");
    llm_decided(c, 2, "Q2", "no_buy");
    llm_decided(c, 3, "Q1", "no_buy");

    let h = http(f.dir.path());
    let v = analysis::build(&offline_client(&h), c, START + 2 * DAY, false)
        .await
        .unwrap();
    let d = &v["dossier"];
    let cat = &d["by_catalyst"];
    assert_eq!(cat.as_array().unwrap().len(), 2);
    assert_eq!(bucket(cat, "catalyst_before_close")["n"], 1);
    assert_eq!(bucket(cat, "catalyst_before_close")["wins"], 1);
    assert_eq!(bucket(cat, "catalyst_before_close")["pnl_c"], 908);
    assert_eq!(bucket(cat, "no_catalyst")["n"], 1);
    assert_eq!(bucket(cat, "no_catalyst")["wins"], 0);
    let exp = &d["by_expectation"];
    assert_eq!(exp.as_array().unwrap().len(), 3);
    assert_eq!(bucket(exp, "favours_move")["wins"], 1);
    assert_eq!(bucket(exp, "silent")["n"], 1);
    assert_eq!(bucket(exp, "silent")["win_rate"], 0.0);
    assert_eq!(bucket(exp, "against_move")["n"], 0);
    let ae = &d["by_already_explained"];
    assert_eq!(bucket(ae, "already_explained")["n"], 1);
    assert_eq!(bucket(ae, "already_explained")["pnl_c"], -813);
    assert_eq!(bucket(ae, "not_explained")["n"], 1);
    assert_eq!(bucket(ae, "not_explained")["wins"], 1);

    assert_eq!(
        v["agreement"],
        json!({"n": 2, "agree": 1, "rate": 0.5, "q1_only_buys": 1, "q2_only_buys": 0})
    );
}

#[tokio::test]
async fn selection_value_pairs_llm_buys_with_q0() {
    let f = started();
    let c = &f.conn;
    seed(c);
    // Q0 bought both resolved candidates (A at +36.32 c/contract, B at -32.52); Q1 picked A only; Q2 nothing.
    c.execute(
        "UPDATE policy_decisions SET decision = 'buy' WHERE candidate_id = 2 AND policy = 'Q0'",
        [],
    )
    .unwrap();
    llm_decided(c, 1, "Q1", "buy");
    llm_decided(c, 2, "Q1", "no_buy");
    llm_decided(c, 1, "Q2", "no_buy");
    llm_decided(c, 2, "Q2", "no_buy");

    let h = http(f.dir.path());
    let v = analysis::build(&offline_client(&h), c, START + 2 * DAY, false)
        .await
        .unwrap();
    let q1 = &v["selection"]["Q1"];
    assert_eq!(q1["n"], 1);
    assert_eq!(q1["policy_c_per_contract"], 36.32);
    assert_eq!(q1["q0_n"], 2);
    assert_eq!(q1["q0_c_per_contract"], 1.9);
    assert_eq!(q1["diff_c"], 34.42);
    let q2 = &v["selection"]["Q2"];
    assert_eq!(q2["n"], 0);
    assert_eq!(q2["policy_c_per_contract"], Value::Null);
    assert_eq!(q2["q0_n"], 2);
    assert_eq!(q2["diff_c"], Value::Null);
    assert!(v["selection"].get("Q0").is_none());
}

/// A resolved (or pending) maker order; a filled or partial one gets its maker trade opened `fill_after_s`
/// after placement.
fn order(
    conn: &Connection,
    candidate_id: i64,
    policy: &str,
    limit_c: u32,
    status: &str,
    fill_after_s: i64,
) {
    let placed = START + 1000;
    let trade_id = if matches!(status, "filled" | "partial") {
        conn.execute(
            "INSERT INTO paper_trades (candidate_id, policy, event_ticker, ticker, side, contracts, cost_c, fee_c,
                                       avg_price_c, levels_json, close_ts, opened_ts, status, fill_kind)
             VALUES (?1, ?2, 'EV', 'T', 'yes', 10, ?3, 0, ?3 / 10, '[]', ?4, ?5, 'open', 'maker')",
            params![
                candidate_id,
                policy,
                10 * i64::from(limit_c),
                placed + 86_400,
                placed + fill_after_s
            ],
        )
        .unwrap();
        Some(conn.last_insert_rowid())
    } else {
        None
    };
    conn.execute(
        "INSERT INTO maker_orders (candidate_id, policy, event_ticker, ticker, series_ticker, side, limit_c, size,
                                   filled, placed_ts, expires_ts, close_ts, last_checked_ts, status, trade_id, resolved_ts)
         VALUES (?1, ?2, 'EV', 'T', 'KX', 'yes', ?3, 10, 0, ?4, ?4 + 14400, ?4 + 86400, ?4, ?5, ?6,
                 CASE WHEN ?5 = 'pending' THEN NULL ELSE ?4 + 14400 END)",
        params![candidate_id, policy, limit_c, placed, status, trade_id],
    )
    .unwrap();
}

#[tokio::test]
async fn maker_fill_rate_by_band_and_time_to_fill() {
    let f = started();
    let c = &f.conn;
    for id in 1..=5 {
        candidate(
            c,
            id,
            "yes",
            "news",
            &format!("T{id}"),
            40.0,
            50.0,
            10,
            START + 100,
        );
    }
    // Before the run: never counted.
    candidate(c, 9, "yes", "news", "T9", 40.0, 50.0, 10, START - DAY);
    order(c, 9, "Q0", 45, "filled", 60);
    order(c, 1, "Q0", 45, "filled", 600); // 10 min
    order(c, 2, "Q1", 45, "partial", 5400); // 90 min
    order(c, 3, "Q0", 65, "unfilled", 0);
    order(c, 4, "Q2", 30, "pending", 0);
    order(c, 5, "Q1", 50, "filled", 14_000); // 233 min

    let h = http(f.dir.path());
    let v = analysis::build(&offline_client(&h), c, START + 2 * DAY, false)
        .await
        .unwrap();
    let m = &v["maker_fills"];
    assert_eq!(m["orders"], 5);
    assert_eq!(m["resolved"], 4);
    assert_eq!(m["pending"], 1);
    assert_eq!(m["filled"], 3);
    assert_eq!(m["fill_rate"], 0.75);
    let band = &m["by_band"];
    assert_eq!(band.as_array().unwrap().len(), 5);
    assert_eq!(
        bucket(band, "[40,60)"),
        &json!({"bucket": "[40,60)", "orders": 3, "resolved": 3, "filled": 3, "unfilled": 0, "fill_rate": 1.0})
    );
    assert_eq!(
        bucket(band, "[60,75)"),
        &json!({"bucket": "[60,75)", "orders": 1, "resolved": 1, "filled": 0, "unfilled": 1, "fill_rate": 0.0})
    );
    assert_eq!(
        bucket(band, "[0,40)"),
        &json!({"bucket": "[0,40)", "orders": 1, "resolved": 0, "filled": 0, "unfilled": 0, "fill_rate": Value::Null})
    );
    let ttf = &m["by_time_to_fill"];
    let rows: Vec<(String, i64)> = ttf
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["bucket"].as_str().unwrap().to_string(),
                r["n"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("<15 min".to_string(), 1),
            ("15-60".to_string(), 0),
            ("60-240".to_string(), 2),
            ("unfilled".to_string(), 1)
        ]
    );
}

#[tokio::test]
async fn text_render_has_every_table_header() {
    let f = started();
    seed(&f.conn);
    let h = http(f.dir.path());
    let v = analysis::build(&offline_client(&h), &f.conn, START + 2 * DAY, false)
        .await
        .unwrap();
    let text = analysis::text(&v);
    for header in [
        "FUNNEL",
        "POLICIES",
        "COUNTERFACTUAL (25 contracts at the candidate price)",
        "DOSSIER",
        "AGREEMENT",
        "SELECTION",
        "MAKER FILLS",
        "LABELS",
        "SLIPPAGE",
    ] {
        assert!(text.contains(header), "{header} missing from:\n{text}");
    }
    for bucket in [
        "Q0 buy",
        "Q0 maker",
        "Q2 taker",
        "[60,75)",
        "[200,1000)",
        "sports",
        "incomplete",
        "catalyst_before_close",
        "favours_move",
        "already_explained",
        "<15 min",
        "q1_only_buys",
    ] {
        assert!(text.contains(bucket), "{bucket} missing from:\n{text}");
    }
    assert!(text.contains("unresolved: 1"), "{text}");
    assert!(text.contains("cache only"), "{text}");
    // Same output for the same input.
    assert_eq!(text, analysis::text(&v));
}

fn market(ticker: &str, status: &str, result: &str) -> Value {
    json!({
        "ticker": ticker, "event_ticker": "EV-1", "title": "t", "yes_sub_title": "s",
        "close_time": "2026-12-01T00:00:00Z", "status": status, "result": result,
        "yes_bid_dollars": "0.4200", "yes_ask_dollars": "0.4500", "last_price_dollars": "0.4300",
        "volume_fp": "10.00", "volume_24h_fp": "5.00", "open_interest_fp": "7.00"
    })
}

async fn mount_market(server: &MockServer, ticker: &str, status: &str, result: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/markets/{ticker}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"market": market(ticker, status, result)})),
        )
        .mount(server)
        .await;
}

async fn requests_for(server: &MockServer, ticker: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == format!("/markets/{ticker}"))
        .count()
}

#[tokio::test]
async fn fetch_caches_final_results_only() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "yes", "news", "DONE", 40.0, 60.0, 100, START + 100);
    candidate(c, 2, "yes", "news", "LIVE", 40.0, 60.0, 100, START + 200);
    candidate(c, 3, "yes", "news", "ODD", 40.0, 60.0, 100, START + 300);
    let server = MockServer::start().await;
    mount_market(&server, "DONE", "finalized", "yes").await;
    mount_market(&server, "LIVE", "active", "").await;
    mount_market(&server, "ODD", "finalized", "scalar").await;
    let h = http(f.dir.path());
    let client = Client::with_base(&h, &server.uri());

    let v = analysis::build(&client, c, START + 2 * DAY, true)
        .await
        .unwrap();
    assert_eq!(v["counterfactual"]["resolved"], 1);
    assert_eq!(v["counterfactual"]["unresolved"], 2);
    assert_eq!(
        run::kv_get(c, "result:DONE").unwrap().as_deref(),
        Some("yes")
    );
    assert_eq!(run::kv_get(c, "result:LIVE").unwrap(), None);
    // A void-type result is stored as its string so it is not fetched again, and stays out of the tables.
    assert_eq!(
        run::kv_get(c, "result:ODD").unwrap().as_deref(),
        Some("scalar")
    );

    let v2 = analysis::build(&client, c, START + 2 * DAY, true)
        .await
        .unwrap();
    assert_eq!(v2["counterfactual"], v["counterfactual"]);
    assert_eq!(requests_for(&server, "DONE").await, 1);
    assert_eq!(requests_for(&server, "ODD").await, 1);
    assert_eq!(requests_for(&server, "LIVE").await, 2);

    // Without fetch nothing is requested.
    analysis::build(&client, c, START + 2 * DAY, false)
        .await
        .unwrap();
    assert_eq!(requests_for(&server, "LIVE").await, 2);
}
