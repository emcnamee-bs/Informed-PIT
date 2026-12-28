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

    // Funnel: three in the window (D is before it), all decided; Q0's prefilter passed for A only.
    let fun = &v["funnel"];
    assert_eq!(fun["candidates"], 3);
    assert_eq!(fun["decided"], 3);
    assert_eq!(fun["prefilter_passed"], 1);
    assert_eq!(fun["buys"]["Q0"], 1);
    assert_eq!(fun["buys"]["Q2"], 0);

    // Slippage: Q0's one settled trade made 830 against 908 at the candidate price, filled 3 c above it.
    let slip = &v["slippage"]["Q0"];
    assert_eq!(slip["n"], 1);
    assert_eq!(slip["actual_pnl_c"], 830);
    assert_eq!(slip["counterfactual_pnl_c"], pnl_a);
    assert_eq!(slip["avg_slip_c"], 3.0);
    assert_eq!(v["slippage"]["Q2"]["n"], 0);

    // Policies: the verdict plus win rate and average win / loss over settled trades.
    let q0 = &v["policies"]["Q0"];
    assert_eq!(q0["verdict"]["n"], 1);
    assert_eq!(q0["verdict"]["pnl_c"], 830);
    assert_eq!(q0["win_rate"], 1.0);
    assert_eq!(q0["avg_win_c"], 830.0);
    assert_eq!(q0["avg_loss_c"], Value::Null);
    assert_eq!(v["policies"]["Q2"]["win_rate"], Value::Null);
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
        "LABELS",
        "SLIPPAGE",
    ] {
        assert!(text.contains(header), "{header} missing from:\n{text}");
    }
    for bucket in ["Q0 buy", "[60,75)", "[200,1000)", "sports", "incomplete"] {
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
