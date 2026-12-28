//! Run lifecycle, verdict, kill switch and status.json.

use std::collections::BTreeSet;

use std::collections::HashMap;
use std::time::Duration;

use informed_pit::config::Settings;
use informed_pit::db;
use informed_pit::eventlog::EventLog;
use informed_pit::http::Http;
use informed_pit::investigate::Deps;
use informed_pit::kalshi::{Client, Side};
use informed_pit::maker::{self, PlaceOutcome, PlaceRequest};
use informed_pit::news::NewsEndpoints;
use informed_pit::policy::{FillKind, Policy};
use informed_pit::run::{self, Phase, SettledTrade};
use informed_pit::universe::UniverseRules;
use informed_pit::{report, status};
use rusqlite::{params, Connection};
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 2026-11-18 14:00:00 UTC: the run starts here in these tests.
const START: i64 = 1_795_010_400;
const DAY: i64 = 86_400;

struct Fx {
    dir: TempDir,
    conn: Connection,
    log: EventLog,
    settings: Settings,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    let log = EventLog::new(dir.path());
    let data = dir.path().to_string_lossy().into_owned();
    let settings = Settings::from_lookup(|k| (k == "PIT_DATA").then(|| data.clone()));
    Fx {
        dir,
        conn,
        log,
        settings,
    }
}

/// Minimal universe rules (no series tags): every candidate is tagged `news`.
fn rules() -> UniverseRules {
    "allow_categories = []".parse().unwrap()
}

fn started() -> Fx {
    let f = fx();
    run::start(&f.conn, &f.log, START).unwrap();
    f
}

fn candidate(conn: &Connection, id: i64, event: &str, status: &str, created: i64) {
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts, best_to_c, from_c)
         VALUES (?1, ?2, 'yes', ?3, 90, ?4, ?3, ?3, 60, 40)",
        params![id, event, created, status],
    )
    .unwrap();
}

/// An open Q0 paper trade; returns its id.
fn trade(conn: &Connection, candidate_id: i64, event: &str, contracts: i64, opened: i64) -> i64 {
    trade_for(conn, "Q0", candidate_id, event, contracts, opened)
}

/// An open maker-filled paper trade for `policy` (the verdict's kind); returns its id.
fn trade_for(
    conn: &Connection,
    policy: &str,
    candidate_id: i64,
    event: &str,
    contracts: i64,
    opened: i64,
) -> i64 {
    trade_kind(
        conn,
        policy,
        FillKind::Maker,
        candidate_id,
        event,
        contracts,
        opened,
    )
}

/// An open paper trade for `policy` with an explicit fill kind; returns its id.
fn trade_kind(
    conn: &Connection,
    policy: &str,
    kind: FillKind,
    candidate_id: i64,
    event: &str,
    contracts: i64,
    opened: i64,
) -> i64 {
    conn.execute(
        "INSERT INTO paper_trades (candidate_id, policy, event_ticker, ticker, side, contracts, cost_c, fee_c, avg_price_c,
                                   levels_json, close_ts, opened_ts, fill_kind)
         VALUES (?1, ?5, ?2, ?2 || '-M', 'yes', ?3, ?3 * 60, 0, 60, '[]', ?4 + 86400, ?4, ?6)",
        params![candidate_id, event, contracts, opened, policy, kind.as_str()],
    )
    .unwrap();
    conn.last_insert_rowid()
}

/// A pending Q0 maker order (YES at `limit_c` for `size` contracts) placed at `placed`; returns its id.
#[allow(clippy::too_many_arguments)]
fn maker_order(
    conn: &Connection,
    log: &EventLog,
    candidate_id: i64,
    event: &str,
    ticker: &str,
    limit_c: u32,
    size: i64,
    placed: i64,
    close_ts: i64,
) -> i64 {
    let req = PlaceRequest {
        policy: Policy::Q0,
        candidate_id,
        event_ticker: event,
        ticker,
        series_ticker: "KXTEST",
        side: Side::Yes,
        limit_c,
        size,
        close_ts,
        now: placed,
    };
    match maker::place(conn, log, &req).unwrap() {
        PlaceOutcome::Placed(id) => id,
        other => panic!("expected Placed, got {other:?}"),
    }
}

/// One print on the tape, as the watcher stores it.
fn print(conn: &Connection, ticker: &str, ts: i64, yes_price_c: f64, count: f64) {
    conn.execute(
        "INSERT INTO trades (trade_id, ticker, ts, yes_price_c, count, taker_side)
         VALUES ('tr-' || ?1 || '-' || ?2, ?1, ?2, ?3, ?4, 'yes')",
        params![ticker, ts, yes_price_c, count],
    )
    .unwrap();
}

/// `(status, filled, trade_id)` of a maker order.
fn order_state(conn: &Connection, id: i64) -> (String, i64, Option<i64>) {
    conn.query_row(
        "SELECT status, filled, trade_id FROM maker_orders WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A finalized market with `result` at `GET /markets/{ticker}` (the settlement pass reads it).
async fn mock_market(server: &MockServer, ticker: &str, event: &str, close_ts: i64, result: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/markets/{ticker}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"market": {
            "ticker": ticker, "event_ticker": event, "title": "t", "yes_sub_title": "s",
            "close_time": iso(close_ts), "status": "finalized", "result": result,
            "yes_bid_dollars": "0.4000", "yes_ask_dollars": "0.4500", "last_price_dollars": "0.4200",
            "volume_fp": "10.00", "volume_24h_fp": "5.00", "open_interest_fp": "7.00"
        }})))
        .mount(server)
        .await;
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn settle(conn: &Connection, trade_id: i64, pnl_c: i64, ts: i64) {
    settle_as(conn, trade_id, "yes", pnl_c, ts);
}

fn settle_as(conn: &Connection, trade_id: i64, result: &str, pnl_c: i64, ts: i64) {
    conn.execute(
        "INSERT INTO settlements (trade_id, result, payout_c, pnl_c, settled_ts) VALUES (?1, ?2, 0, ?3, ?4)",
        params![trade_id, result, pnl_c, ts],
    )
    .unwrap();
    conn.execute(
        "UPDATE paper_trades SET status = 'settled' WHERE id = ?1",
        [trade_id],
    )
    .unwrap();
}

fn llm_spend(conn: &Connection, usd: f64, ts: i64) {
    conn.execute(
        "INSERT INTO llm_calls (ts, role, model_requested, cost_usd, status) VALUES (?1, 'test', 'claude-haiku-5-5', ?2, 'ok')",
        params![ts, usd],
    )
    .unwrap();
}

fn st(trades: &[(&str, i64, i64)]) -> Vec<SettledTrade> {
    trades
        .iter()
        .map(|(e, contracts, pnl_c)| SettledTrade {
            event_ticker: e.to_string(),
            contracts: *contracts,
            pnl_c: *pnl_c,
            void: false,
            fill_kind: FillKind::Maker,
        })
        .collect()
}

/// A `policy_decisions` row (`prefilter_ok` only matters for Q0's row).
fn pdec(
    conn: &Connection,
    candidate_id: i64,
    policy: &str,
    ts: i64,
    prefilter_ok: Option<i64>,
    decision: &str,
) {
    conn.execute(
        "INSERT INTO policy_decisions (candidate_id, policy, ts, prefilter_ok, decision) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![candidate_id, policy, ts, prefilter_ok, decision],
    )
    .unwrap();
}

/// A `dossiers` row for a candidate (the flags the status feed counts; the rest filled with fixed values).
fn dossier_row(
    conn: &Connection,
    candidate_id: i64,
    already_explained: i64,
    catalyst_before_close: i64,
    expectation: &str,
    sampled: i64,
) {
    conn.execute(
        "INSERT INTO dossiers (candidate_id, ts, already_explained, catalyst_before_close, catalyst_json,
                               public_expectation, expectation_basis, market_type, summary, sources_json,
                               searches_used, sampled)
         VALUES (?1, ?2, ?3, ?4, CASE WHEN ?4 = 1 THEN '{\"what\":\"vote\",\"when_utc\":null,\"source\":null}' END,
                 ?5, 'basis', 'scheduled_decision', 'summary',
                 '{\"explaining\":[{\"url\":\"https://x.test/a\",\"title\":\"A\",\"timing\":\"before\"}],\"expectation\":[]}',
                 2, ?6)",
        params![
            candidate_id,
            START + 20,
            already_explained,
            catalyst_before_close,
            expectation,
            sampled
        ],
    )
    .unwrap();
}

/// A `decisions_llm` row; returns its id.
fn llm_decision(conn: &Connection, candidate_id: i64, policy: &str, decision: &str) -> i64 {
    conn.execute(
        "INSERT INTO decisions_llm (candidate_id, policy, ts, decision, probability, catalyst_used, reason)
         VALUES (?1, ?2, ?3, ?4, 0.5, 1, 'because')",
        params![candidate_id, policy, START + 30, decision],
    )
    .unwrap();
    conn.last_insert_rowid()
}

/// A policy row that reached the model: the `decisions_llm` row and the `policy_decisions` row pointing at it.
fn llm_pdec(conn: &Connection, candidate_id: i64, policy: &str, decision: &str) {
    let id = llm_decision(conn, candidate_id, policy, decision);
    pdec(conn, candidate_id, policy, START + 40, None, decision);
    conn.execute(
        "UPDATE policy_decisions SET llm_decision_id = ?1 WHERE candidate_id = ?2 AND policy = ?3",
        params![id, candidate_id, policy],
    )
    .unwrap();
}

/// A maker order in a given state, inserted directly; returns its id.
fn maker_order_row(
    conn: &Connection,
    candidate_id: i64,
    policy: &str,
    event: &str,
    limit_c: u32,
    status: &str,
    placed: i64,
) -> i64 {
    conn.execute(
        "INSERT INTO maker_orders (candidate_id, policy, event_ticker, ticker, series_ticker, side, limit_c, size,
                                   filled, placed_ts, expires_ts, close_ts, last_checked_ts, status, resolved_ts)
         VALUES (?1, ?2, ?3, ?3 || '-M', 'KXTEST', 'yes', ?4, 20,
                 CASE ?5 WHEN 'filled' THEN 20 WHEN 'partial' THEN 7 ELSE 0 END,
                 ?6, ?6 + 14400, ?6 + 86400, ?6, ?5, CASE WHEN ?5 = 'pending' THEN NULL ELSE ?6 + 3600 END)",
        params![candidate_id, policy, event, limit_c, status, placed],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[test]
fn funnel_counts_r5_dossiers_fills_and_refusals() {
    let f = started();
    let c = &f.conn;
    // Before the run: not counted anywhere in the funnel.
    candidate(c, 99, "EV0", "decided", START - DAY);
    pdec(c, 99, "Q0", START - DAY + 10, Some(1), "buy");
    dossier_row(c, 99, 0, 0, "silent", 0);
    maker_order_row(c, 99, "Q0", "EV0", 50, "filled", START - DAY + 20);
    // Five decided candidates in the window: Q0's prefilter (R5) passes for 3 of them, Q0 buys one (with its
    // trade), Q1 and Q2 one each.
    for (id, ok) in [(1, 0), (2, 0), (3, 1), (4, 1), (5, 1)] {
        candidate(c, id, &format!("EV{id}"), "decided", START + 100 * id);
        pdec(c, id, "Q0", START + 100 * id + 10, Some(ok), "no_buy");
        pdec(c, id, "Q2", START + 100 * id + 20, None, "no_buy");
    }
    // A queued, a stale and a failed candidate.
    candidate(c, 6, "EV6", "queued", START + 600);
    candidate(c, 7, "EV7", "stale", START + 700);
    candidate(c, 8, "EV8", "failed", START + 800);
    // Q2 bought candidate 3 but the taker shadow was refused (the maker order rests).
    c.execute(
        "UPDATE policy_decisions SET decision = 'buy', reason = 'taker_refused:no_liquidity'
         WHERE candidate_id = 3 AND policy = 'Q2'",
        [],
    )
    .unwrap();
    c.execute(
        "UPDATE policy_decisions SET decision = 'buy', reason = 'ok' WHERE candidate_id = 4 AND policy = 'Q0'",
        [],
    )
    .unwrap();
    pdec(c, 1, "Q1", START + 130, None, "buy");
    trade_for(c, "Q0", 4, "EV4", 25, START + 460);
    trade_for(c, "Q1", 1, "EV1", 25, START + 140);
    // Dossiers: two real ones and a sampled shadow (not counted).
    dossier_row(c, 3, 0, 1, "favours_move", 0);
    dossier_row(c, 4, 1, 0, "silent", 0);
    dossier_row(c, 5, 0, 0, "silent", 1);
    // Maker orders: one filled, one partial (a fill), one unfilled, one still pending.
    maker_order_row(c, 4, "Q0", "EV4", 48, "filled", START + 450);
    maker_order_row(c, 1, "Q1", "EV1", 48, "partial", START + 135);
    maker_order_row(c, 3, "Q2", "EV3", 48, "unfilled", START + 330);
    maker_order_row(c, 5, "Q0", "EV5", 48, "pending", START + 530);

    let s = status::build(c, &f.settings, START + 3600).unwrap();
    let expected = serde_json::json!({
        "math_pit": 8,
        "prefilter_passed": 3,
        "r5_passed": 3,
        "dossiers": 2,
        "buys": {"Q0": 1, "Q1": 1, "Q2": 1},
        "maker_fills": 2,
        "maker_unfilled": 1,
        "taker_refused": 1
    });
    assert_eq!(s["funnel"], expected);
    assert!(s["funnel"].get("p3_buys").is_none());
    let day = &s["series"]["days"][0];
    for key in [
        "math_pit",
        "prefilter_passed",
        "r5_passed",
        "dossiers",
        "maker_fills",
        "maker_unfilled",
        "taker_refused",
    ] {
        assert_eq!(day[key], expected[key], "{key}");
    }
    assert_eq!(day["buys_by_policy"], expected["buys"]);
    assert!(day.get("to_sonnet").is_none() && day.get("p3_buys").is_none());
    // Nothing reached both models: no agreement figure yet.
    assert!(day["agreement_cum"].is_null());
    assert!(s["dossier"]["q1_q2_agreement"].is_null());
    assert_eq!(
        s["dossier"],
        serde_json::json!({
            "already_explained": 1,
            "catalyst_before_close": 1,
            "clean": 0,
            "q1_q2_agreement": Value::Null
        })
    );
    // One pending order on Q0, none on the others.
    let p = s["policies"].as_array().unwrap();
    assert_eq!(p[0]["pending_orders"], 1);
    assert_eq!(p[1]["pending_orders"], 0);
    assert_eq!(p[2]["pending_orders"], 0);
    assert_eq!(
        s["today"],
        serde_json::json!({
            "candidates": 8,
            "decided": 5,
            "stale": 1,
            "failed": 1,
            "queued": 1,
            "bought_by_policy": {"Q0": 1, "Q1": 1, "Q2": 1},
            "dedup_suppressed": 0
        })
    );
}

#[test]
fn spend_counts_searches() {
    let f = started();
    let c = &f.conn;
    let call = |ts: i64, searches: i64| {
        c.execute(
            "INSERT INTO llm_calls (ts, role, model_requested, status, search_count) VALUES (?1, 'r', 'claude-sonnet-5-6', 'ok', ?2)",
            params![ts, searches],
        )
        .unwrap();
    };
    call(START - 100, 4); // before the run (and on the previous UTC day): in neither sum
    call(START + 100, 2);
    call(START + 200, 0);
    call(START + DAY + 100, 3); // next UTC day
    let s = status::build(c, &f.settings, START + DAY + 600).unwrap();
    assert_eq!(s["spend"]["searches_today"], 3);
    assert_eq!(s["spend"]["searches_run"], 5);
    assert_eq!(s["search_allowed"], true);
}

#[test]
fn labels_counts_by_label_and_pass_status() {
    let f = started();
    let c = &f.conn;
    let pass = |cand: i64, n: i64, status: &str, explained: Option<i64>| {
        c.execute(
            "INSERT INTO labels (candidate_id, pass, due_ts, status, explained) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![cand, n, START + n * 3600, status, explained],
        )
        .unwrap();
    };
    // 1: the dossier explained it. 2: the one pass answered, nothing explains. 3: passes outstanding.
    // 4: a pass explains it (timing unknown -> explained_later). 99: before the run, not counted.
    for id in [1, 2, 3, 4] {
        candidate(c, id, &format!("EV{id}"), "decided", START + 100 * id);
    }
    candidate(c, 99, "EV99", "decided", START - DAY);
    // Explained at review counts only with a URL-bearing explaining source in the dossier.
    c.execute(
        "INSERT INTO dossiers (candidate_id, ts, already_explained, catalyst_before_close, public_expectation, market_type, sources_json)
         VALUES (1, ?1, 1, 0, 'silent', 'other', ?2)",
        params![
            START + 150,
            serde_json::json!({"explaining": [{"url": "https://news.example/1", "title": "One"}], "expectation": []})
                .to_string()
        ],
    )
    .unwrap();
    pass(2, 1, "ok", Some(0));
    pass(3, 1, "pending", None);
    pass(3, 2, "cap_deferred", None);
    pass(3, 3, "pending", None);
    pass(4, 1, "ok", Some(1));
    pass(99, 1, "pending", None);

    let s = status::build(c, &f.settings, START + 3600).unwrap();
    assert_eq!(
        s["labels"],
        serde_json::json!({
            "explained_at_review": 1,
            "explained_before_move": 0,
            "explained_later": 1,
            "never_explained": 1,
            "incomplete": 1,
            "passes_pending": 2,
            "passes_deferred": 1
        })
    );
}

#[test]
fn policies_series_sums_per_policy() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 100);
    candidate(c, 2, "EV2", "decided", START + 200);
    let t1 = trade_for(c, "Q1", 1, "EV1", 25, START + 300);
    let t2 = trade_for(c, "Q2", 2, "EV2", 10, START + 400);
    trade_for(c, "Q0", 1, "EV1", 5, START + 500); // stays open
                                                  // Q1's taker shadow of the same buy: settled for much more, but a taker fill is not in the maker series.
    let t1_taker = trade_kind(c, "Q1", FillKind::Taker, 1, "EV1", 25, START + 300);
    settle(c, t1, 100, START + 3600);
    settle(c, t1_taker, 999, START + 3600);
    settle(c, t2, -50, START + DAY + 60);
    maker_order_row(c, 2, "Q2", "EV2", 48, "pending", START + 390);

    let s = status::build(c, &f.settings, START + DAY + 600).unwrap();
    let days = s["series"]["days"].as_array().unwrap();
    assert_eq!(days.len(), 2);
    assert_eq!(
        days[0]["pnl_cum_c_by_policy"],
        serde_json::json!({"Q0": 0, "Q1": 100, "Q2": 0})
    );
    assert_eq!(
        days[1]["pnl_cum_c_by_policy"],
        serde_json::json!({"Q0": 0, "Q1": 100, "Q2": -50})
    );
    // The single-policy fields are Q0's (no settled Q0 trade here).
    assert_eq!(days[1]["pnl_cum_c"], 0);

    let p = s["policies"].as_array().unwrap();
    let names: Vec<_> = p.iter().map(|x| x["policy"].as_str().unwrap()).collect();
    assert_eq!(names, ["Q0", "Q1", "Q2"]);
    let row = |i: usize, kind: &str| {
        let k = &p[i][kind];
        (
            k["settled"].as_i64().unwrap(),
            k["open"].as_i64().unwrap(),
            k["voids"].as_i64().unwrap(),
            k["pnl_c"].as_i64().unwrap(),
        )
    };
    assert_eq!(row(0, "maker"), (0, 1, 0, 0));
    assert_eq!(row(1, "maker"), (1, 0, 0, 100));
    assert_eq!(row(2, "maker"), (1, 0, 0, -50));
    assert_eq!(row(0, "taker"), (0, 0, 0, 0));
    assert_eq!(row(1, "taker"), (1, 0, 0, 999));
    assert_eq!(row(2, "taker"), (0, 0, 0, 0));
    assert_eq!(p[1]["maker"]["verdict"]["pnl_c"], 100);
    assert_eq!(p[1]["taker"]["verdict"]["pnl_c"], 999);
    assert_eq!(p[1]["taker"]["verdict"]["n"], 1);
    assert_eq!(p[2]["pending_orders"], 1);
    assert_eq!(p[1]["pending_orders"], 0);
    assert_eq!(s["verdicts"]["Q2"]["pnl_c"], -50);
    assert_eq!(s["verdicts"]["Q1"], p[1]["maker"]["verdict"]);
    assert_eq!(s["verdict"], s["verdicts"]["Q0"]);
    // Totals stay all-policy and all-kind.
    assert_eq!(s["trades"]["settled"], 3);
    assert_eq!(s["trades"]["pnl_c"], 1049);
    assert_eq!(s["trades"]["open"], 1);
}

#[test]
fn agreement_rate_counts_matching_q1_q2_rows() {
    let f = started();
    let c = &f.conn;
    for id in 1..=5 {
        candidate(c, id, &format!("EV{id}"), "decided", START + 100 * id);
        pdec(c, id, "Q0", START + 100 * id + 10, Some(1), "buy");
    }
    // 1: both buy (agree). 2: Q1 buy, Q2 no_buy (disagree). 3: Q1 only. 4: both no_buy without a model
    // decision (R5 failed: not a call either made). 5: Q1 buy, Q2 buy but on day 2.
    llm_pdec(c, 1, "Q1", "buy");
    llm_pdec(c, 1, "Q2", "buy");
    llm_pdec(c, 2, "Q1", "buy");
    llm_pdec(c, 2, "Q2", "no_buy");
    llm_pdec(c, 3, "Q1", "buy");
    pdec(c, 4, "Q1", START + 450, None, "no_buy");
    pdec(c, 4, "Q2", START + 460, None, "no_buy");
    c.execute(
        "UPDATE candidates SET created_ts = ?1 WHERE id = 5",
        [START + DAY + 100],
    )
    .unwrap();
    llm_pdec(c, 5, "Q1", "no_buy");
    llm_pdec(c, 5, "Q2", "no_buy");
    dossier_row(c, 1, 1, 1, "favours_move", 0);
    dossier_row(c, 2, 0, 1, "against_move", 0);
    dossier_row(c, 3, 0, 0, "silent", 0);

    let s = status::build(c, &f.settings, START + DAY + 600).unwrap();
    assert_eq!(s["dossier"]["q1_q2_agreement"], 2.0 / 3.0);
    assert_eq!(s["dossier"]["already_explained"], 1);
    assert_eq!(s["dossier"]["catalyst_before_close"], 2);
    assert_eq!(s["dossier"]["clean"], 1);
    let days = s["series"]["days"].as_array().unwrap();
    assert_eq!(days.len(), 2);
    assert_eq!(days[0]["agreement_cum"], 0.5);
    assert_eq!(days[1]["agreement_cum"], 2.0 / 3.0);
    assert_eq!(
        days[0]["buys_by_policy"],
        serde_json::json!({"Q0": 4, "Q1": 3, "Q2": 1})
    );
    assert_eq!(
        days[1]["buys_by_policy"],
        serde_json::json!({"Q0": 1, "Q1": 0, "Q2": 0})
    );
    assert_eq!(
        s["funnel"]["buys"],
        serde_json::json!({"Q0": 5, "Q1": 3, "Q2": 1})
    );
}

#[test]
fn verdict_json_shape_by_kind() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 100);
    let m = trade_kind(c, "Q1", FillKind::Maker, 1, "EV1", 10, START + 200);
    let t = trade_kind(c, "Q1", FillKind::Taker, 1, "EV1", 12, START + 200);
    settle(c, m, 100, START + 300);
    settle(c, t, -40, START + 301);
    let now = START + 400;
    let v = status::verdict_json(c, now).unwrap();
    assert_eq!(keys(&v), set(&["Q0", "Q1", "Q2"]));
    for p in ["Q0", "Q1", "Q2"] {
        assert_eq!(keys(&v[p]), set(&["maker", "taker"]), "{p}");
    }
    assert_eq!(
        v["Q1"]["maker"],
        serde_json::to_value(run::load_verdict(c, Policy::Q1, FillKind::Maker, now).unwrap())
            .unwrap()
    );
    assert_eq!(v["Q1"]["maker"]["pnl_c"], 100);
    assert_eq!(v["Q1"]["taker"]["pnl_c"], -40);
    assert_eq!(v["Q0"]["maker"]["label"], "NOT ENOUGH TRADES");
    assert_eq!(v["Q1"]["taker"]["provisional"], true);
}

#[test]
fn series_net_after_costs() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 100);
    let t = trade_for(c, "Q0", 1, "EV1", 25, START + 200);
    settle(c, t, 500, START + 3600);
    llm_spend(c, 1.25, START + 50);
    llm_spend(c, 0.75, START + 60);
    llm_spend(c, 9.0, START - 50); // before the run: not run spend

    let s = status::build(c, &f.settings, START + 2 * DAY).unwrap();
    let days = s["series"]["days"].as_array().unwrap();
    assert_eq!(days.len(), 3);
    let last = days.last().unwrap();
    assert_eq!(last["pnl_cum_c"], 500);
    assert!((last["spend_cum_usd"].as_f64().unwrap() - 2.0).abs() < 1e-9);
    assert_eq!(last["net_after_costs_cum_c"], 300);
    assert_eq!(last["win_rate_cum"], 1.0);
    assert!((s["spend"]["run_usd"].as_f64().unwrap() - 2.0).abs() < 1e-9);
}

#[test]
fn open_position_marked_to_mid() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 100);
    // 25 yes at 60c (cost 1500c); the market's mid is 70 later that day.
    trade(c, 1, "EV1", 25, START + 200);
    c.execute(
        "INSERT INTO snapshots (ticker, ts, mid_c) VALUES ('EV1-M', ?1, 70)",
        [START + 600],
    )
    .unwrap();
    let s = status::build(c, &f.settings, START + 3600).unwrap();
    assert_eq!(s["series"]["days"][0]["open_mtm_c"], 250);
    assert_eq!(s["trades"]["open"], 1);
}

#[test]
fn phase_transitions() {
    let f = fx();
    let c = &f.conn;
    assert_eq!(run::phase(c, START).unwrap(), Phase::NotStarted);
    run::start(c, &f.log, START).unwrap();
    assert!(
        run::start(c, &f.log, START + 10).is_err(),
        "second start refused"
    );
    assert_eq!(run::run_window(c).unwrap(), Some((START, START + 30 * DAY)));
    assert_eq!(run::phase(c, START - 1).unwrap(), Phase::NotStarted);
    assert_eq!(run::phase(c, START).unwrap(), Phase::Active { day: 1 });
    assert_eq!(
        run::phase(c, START + 2 * DAY + 5).unwrap(),
        Phase::Active { day: 3 }
    );
    assert_eq!(
        run::phase(c, START + 30 * DAY - 1).unwrap(),
        Phase::Active { day: 30 }
    );
    candidate(c, 1, "EV1", "decided", START + 100);
    let t = trade(c, 1, "EV1", 10, START + 200);
    assert_eq!(
        run::phase(c, START + 30 * DAY).unwrap(),
        Phase::SettlementOnly
    );
    settle(c, t, -100, START + 31 * DAY);
    assert_eq!(run::phase(c, START + 31 * DAY).unwrap(), Phase::Finished);
    // The verdict is final only once finished.
    assert!(
        run::load_verdict(c, Policy::Q0, FillKind::Maker, START + 29 * DAY)
            .unwrap()
            .provisional
    );
    assert!(
        !run::load_verdict(c, Policy::Q0, FillKind::Maker, START + 32 * DAY)
            .unwrap()
            .provisional
    );
}

#[test]
fn verdict_not_enough_under_30() {
    let trades: Vec<_> = (0..29).map(|i| (format!("E{i}"), 25, 100)).collect();
    let t: Vec<_> = trades
        .iter()
        .map(|(e, c, p)| (e.as_str(), *c, *p))
        .collect();
    let v = run::verdict(&st(&t));
    assert_eq!(v.label, "NOT ENOUGH TRADES");
    assert_eq!(v.n, 29);
    assert_eq!(v.pnl_c, 2900);
    let empty = run::verdict(&[]);
    assert_eq!(empty.label, "NOT ENOUGH TRADES");
    assert_eq!(
        (empty.mean_c_per_contract, empty.ci_lo, empty.ci_hi),
        (None, None, None)
    );
}

#[test]
fn verdict_keep_positive_with_30() {
    // 30 trades over 10 events: wins of +500 and losses of -300 per 25 contracts, 18 wins.
    let trades: Vec<(String, i64, i64)> = (0..30)
        .map(|i| (format!("E{}", i % 10), 25, if i < 18 { 500 } else { -300 }))
        .collect();
    let t: Vec<_> = trades
        .iter()
        .map(|(e, c, p)| (e.as_str(), *c, *p))
        .collect();
    let v = run::verdict(&st(&t));
    assert_eq!(v.label, "KEEP");
    assert_eq!((v.n, v.events), (30, 10));
    assert_eq!(v.pnl_c, 18 * 500 - 12 * 300);
    let mean = v.mean_c_per_contract.unwrap();
    assert!((mean - 5400.0 / 750.0).abs() < 1e-9);
    let (lo, hi) = (v.ci_lo.unwrap(), v.ci_hi.unwrap());
    assert!(lo < mean && mean < hi, "{lo} < {mean} < {hi}");
}

#[test]
fn verdict_shut_off_negative() {
    let trades: Vec<(String, i64, i64)> = (0..30)
        .map(|i| (format!("E{i}"), 10, if i < 10 { 200 } else { -150 }))
        .collect();
    let t: Vec<_> = trades
        .iter()
        .map(|(e, c, p)| (e.as_str(), *c, *p))
        .collect();
    let v = run::verdict(&st(&t));
    assert_eq!(v.label, "SHUT OFF");
    assert!(v.pnl_c < 0);
    // Exactly zero is not "> 0": shut off too.
    let zero: Vec<(String, i64, i64)> = (0..30)
        .map(|i| (format!("E{i}"), 10, if i % 2 == 0 { 100 } else { -100 }))
        .collect();
    let t: Vec<_> = zero.iter().map(|(e, c, p)| (e.as_str(), *c, *p)).collect();
    assert_eq!(run::verdict(&st(&t)).label, "SHUT OFF");
}

#[test]
fn verdict_bootstrap_deterministic() {
    let trades: Vec<(String, i64, i64)> = (0..40)
        .map(|i| (format!("E{}", i % 13), 5 + i % 7, (i * 37 % 101) - 45))
        .collect();
    let t: Vec<_> = trades
        .iter()
        .map(|(e, c, p)| (e.as_str(), *c, *p))
        .collect();
    let a = run::verdict(&st(&t));
    let b = run::verdict(&st(&t));
    assert_eq!(a, b);
    assert!(a.ci_lo.unwrap() < a.ci_hi.unwrap());
    // Pinned: any change to the RNG, seed, resample count or percentile rule moves these.
    assert!((a.ci_lo.unwrap() - (-0.10299003322259136)).abs() < 1e-12);
    assert!((a.ci_hi.unwrap() - 1.3154761904761905).abs() < 1e-12);
    // One event: every resample is the same cluster, so the range collapses to the mean.
    let one = run::verdict(&st(&[("E", 10, 50), ("E", 15, -20)]));
    assert_eq!(one.events, 1);
    assert_eq!(one.ci_lo, one.mean_c_per_contract);
    assert_eq!(one.ci_hi, one.mean_c_per_contract);
    // Clustering: one event with many trades counts as one draw, so the range is wider than if each trade
    // were its own event.
    let clustered: Vec<(String, i64, i64)> = (0..30)
        .map(|i| (format!("E{}", i / 10), 10, if i < 10 { 300 } else { -50 }))
        .collect();
    let unclustered: Vec<(String, i64, i64)> = clustered
        .iter()
        .enumerate()
        .map(|(i, (_, c, p))| (format!("U{i}"), *c, *p))
        .collect();
    let width = |x: &[(String, i64, i64)]| {
        let t: Vec<_> = x.iter().map(|(e, c, p)| (e.as_str(), *c, *p)).collect();
        let v = run::verdict(&st(&t));
        v.ci_hi.unwrap() - v.ci_lo.unwrap()
    };
    assert!(width(&clustered) > width(&unclustered));
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

#[test]
fn status_has_all_keys() {
    let f = started();
    let s = status::build(&f.conn, &f.settings, START + 600).unwrap();
    assert_eq!(
        keys(&s),
        set(&[
            "phase",
            "day",
            "run_start",
            "run_end",
            "paused",
            "cap_hit",
            "lights",
            "today",
            "trades",
            "verdict",
            "verdicts",
            "policies",
            "dossier",
            "labels",
            "search_allowed",
            "spend",
            "funnel",
            "series",
            "score_hist",
            "current_task",
            "updated_ts"
        ])
    );
    assert_eq!(
        keys(&s["lights"]),
        set(&[
            "watcher",
            "scorer",
            "rss",
            "haiku",
            "sonnet",
            "search",
            "labeller",
            "settlement"
        ])
    );
    assert_eq!(
        keys(&s["today"]),
        set(&[
            "candidates",
            "decided",
            "stale",
            "failed",
            "queued",
            "bought_by_policy",
            "dedup_suppressed"
        ])
    );
    assert_eq!(
        keys(&s["today"]["bought_by_policy"]),
        set(&["Q0", "Q1", "Q2"])
    );
    assert_eq!(
        keys(&s["trades"]),
        set(&["open", "settled", "voids", "pnl_c"])
    );
    let verdict_keys = set(&[
        "label",
        "n",
        "voids",
        "events",
        "pnl_c",
        "mean_c_per_contract",
        "ci_lo",
        "ci_hi",
        "provisional",
    ]);
    assert_eq!(keys(&s["verdict"]), verdict_keys);
    assert_eq!(keys(&s["verdicts"]), set(&["Q0", "Q1", "Q2"]));
    for p in ["Q0", "Q1", "Q2"] {
        assert_eq!(keys(&s["verdicts"][p]), verdict_keys, "{p}");
    }
    let policies = s["policies"].as_array().unwrap();
    assert_eq!(policies.len(), 3);
    for (row, name) in policies.iter().zip(["Q0", "Q1", "Q2"]) {
        assert_eq!(
            keys(row),
            set(&["policy", "pending_orders", "maker", "taker"])
        );
        assert_eq!(row["policy"], name);
        for kind in ["maker", "taker"] {
            assert_eq!(
                keys(&row[kind]),
                set(&["settled", "open", "voids", "pnl_c", "verdict"]),
                "{name} {kind}"
            );
            assert_eq!(keys(&row[kind]["verdict"]), verdict_keys);
        }
    }
    assert_eq!(
        keys(&s["dossier"]),
        set(&[
            "already_explained",
            "catalyst_before_close",
            "clean",
            "q1_q2_agreement"
        ])
    );
    assert!(s["dossier"]["q1_q2_agreement"].is_null());
    assert_eq!(
        keys(&s["labels"]),
        set(&[
            "explained_at_review",
            "explained_before_move",
            "explained_later",
            "never_explained",
            "incomplete",
            "passes_pending",
            "passes_deferred"
        ])
    );
    assert_eq!(
        keys(&s["spend"]),
        set(&[
            "today_usd",
            "run_usd",
            "day_cap",
            "run_cap",
            "searches_today",
            "searches_run"
        ])
    );
    assert!(s["search_allowed"].is_boolean());
    assert_eq!(
        keys(&s["funnel"]),
        set(&[
            "math_pit",
            "prefilter_passed",
            "r5_passed",
            "dossiers",
            "buys",
            "maker_fills",
            "maker_unfilled",
            "taker_refused"
        ])
    );
    assert_eq!(keys(&s["funnel"]["buys"]), set(&["Q0", "Q1", "Q2"]));
    assert_eq!(keys(&s["series"]), set(&["days"]));
    assert_eq!(
        keys(&s["series"]["days"][0]),
        set(&[
            "date",
            "math_pit",
            "prefilter_passed",
            "r5_passed",
            "dossiers",
            "maker_fills",
            "maker_unfilled",
            "taker_refused",
            "buys_by_policy",
            "agreement_cum",
            "pnl_cum_c",
            "pnl_cum_c_by_policy",
            "open_mtm_c",
            "win_rate_cum",
            "pnl_per_contract_cum_c",
            "ci_lo_c",
            "ci_hi_c",
            "spend_cum_usd",
            "net_after_costs_cum_c"
        ])
    );
    assert_eq!(
        keys(&s["series"]["days"][0]["pnl_cum_c_by_policy"]),
        set(&["Q0", "Q1", "Q2"])
    );
    assert_eq!(
        keys(&s["series"]["days"][0]["buys_by_policy"]),
        set(&["Q0", "Q1", "Q2"])
    );
    assert!(s["series"]["days"][0]["agreement_cum"].is_null());
    assert_eq!(s["phase"], "active");
    assert_eq!(s["day"], 1);
    assert_eq!(s["updated_ts"], START + 600);
}

/// An `llm_calls` row for the light tests.
fn llm_row(conn: &Connection, ts: i64, model: &str, status: &str, search_count: i64) {
    conn.execute(
        "INSERT INTO llm_calls (ts, role, model_requested, status, search_count) VALUES (?1, 'r', ?2, ?3, ?4)",
        params![ts, model, status, search_count],
    )
    .unwrap();
}

#[test]
fn search_light_warns_on_failed_tool_call() {
    let f = fx();
    let c = &f.conn;
    let now = START;
    // No tool calls in the last hour: idle is ok.
    let s = status::build(c, &f.settings, now).unwrap();
    assert_eq!(s["lights"]["search"], "ok");
    // One ok tool call and one api_error tool call; a failed call without a search does not count.
    llm_row(c, now - 120, "claude-sonnet-5-6", "ok", 1);
    llm_row(c, now - 60, "claude-sonnet-5-6", "api_error", 2);
    llm_row(c, now - 30, "claude-sonnet-5-6", "api_error", 0);
    llm_row(c, now - 2 * 3600, "claude-sonnet-5-6", "api_error", 1); // an hour or more ago
    let s = status::build(c, &f.settings, now).unwrap();
    assert_eq!(s["lights"]["search"], "warn");
    assert_eq!(s["lights"]["sonnet"], "warn");
}

#[test]
fn pause_turn_is_a_success_for_the_search_and_sonnet_lights() {
    let f = fx();
    let c = &f.conn;
    let now = START;
    llm_row(c, now - 60, "claude-sonnet-5-6", "pause_turn", 1);
    let s = status::build(c, &f.settings, now).unwrap();
    assert_eq!(s["lights"]["search"], "ok");
    assert_eq!(s["lights"]["sonnet"], "ok");
    // Only failures in the last hour: down.
    let g = fx();
    llm_row(&g.conn, now - 60, "claude-sonnet-5-6", "http_error", 1);
    let s = status::build(&g.conn, &g.settings, now).unwrap();
    assert_eq!(s["lights"]["search"], "down");
}

#[test]
fn labeller_light_off_when_paused() {
    let f = started();
    let c = &f.conn;
    let now = START + 3600;
    // Active, no heartbeat yet: down. With a recent heartbeat: ok. Stale beyond 3 periods: warn.
    let light = |at: i64| status::build(c, &f.settings, at).unwrap()["lights"]["labeller"].clone();
    assert_eq!(light(now), "down");
    run::kv_set(c, "hb:labeller", &(now - 30).to_string()).unwrap();
    assert_eq!(light(now), "ok");
    assert_eq!(light(now + 200), "warn");
    // Paused: the labeller writes no heartbeat, but that is not an outage.
    run::set_paused(c, &f.log, f.dir.path(), true, now).unwrap();
    assert_eq!(light(now + 5000), "off");
    run::set_paused(c, &f.log, f.dir.path(), false, now).unwrap();
    // Before the run starts: off.
    let g = fx();
    let s = status::build(&g.conn, &g.settings, START).unwrap();
    assert_eq!(s["lights"]["labeller"], "off");
    // After the run is finished (nothing open): off.
    let s = status::build(c, &f.settings, START + 31 * DAY).unwrap();
    assert_eq!(s["phase"], "finished");
    assert_eq!(s["lights"]["labeller"], "off");
}

#[test]
fn missing_keys_show_on_the_lights_while_active() {
    let f = started();
    let now = START + 600;
    let l = status::build(&f.conn, &f.settings, now).unwrap()["lights"].clone();
    assert_eq!(s2(&l), ("down", "down"), "no keys, run active");

    let data = f.dir.path().to_string_lossy().into_owned();
    let keyed = Settings::from_lookup(|k| match k {
        "PIT_DATA" => Some(data.clone()),
        "ANTHROPIC_API_KEY" => Some("sk-ant-x".into()),
        _ => None,
    });
    let l = status::build(&f.conn, &keyed, now).unwrap()["lights"].clone();
    assert_eq!(s2(&l), ("ok", "ok"), "key set, idle");
}

/// `(haiku, sonnet)` lights.
fn s2(l: &Value) -> (&str, &str) {
    (l["haiku"].as_str().unwrap(), l["sonnet"].as_str().unwrap())
}

#[test]
fn status_lights_and_hist() {
    let f = fx();
    let c = &f.conn;
    let now = START;
    // Watcher beat 30 s ago, scorer 5 minutes ago, settlement never.
    run::kv_set(c, "hb:watcher", &(now - 30).to_string()).unwrap();
    run::kv_set(c, "hb:scorer", &(now - 300).to_string()).unwrap();
    // RSS: one ok and one failure in the last hour -> warn; Sonnet: only failures -> down.
    for ok in [1, 0] {
        c.execute(
            "INSERT INTO searches (ts, source, ok) VALUES (?1, 'rss', ?2)",
            params![now - 60, ok],
        )
        .unwrap();
    }
    c.execute(
        "INSERT INTO llm_calls (ts, role, model_requested, status) VALUES (?1, 'r', 'claude-sonnet-5-6', 'http_error')",
        [now - 60],
    )
    .unwrap();
    for (score, ts) in [
        (45.0, now - 60),
        (47.0, now - 120),
        (99.5, now - 10),
        (85.0, now - 2 * DAY),
    ] {
        c.execute(
            "INSERT INTO scores (ts, ticker, event_ticker, score, parts_json) VALUES (?1, 'T', 'E', ?2, '{}')",
            params![ts, score],
        )
        .unwrap();
    }
    let s = status::build(c, &f.settings, now).unwrap();
    let l = &s["lights"];
    assert_eq!(
        (&l["watcher"], &l["scorer"], &l["settlement"]),
        (
            &Value::from("ok"),
            &Value::from("warn"),
            &Value::from("down")
        )
    );
    // No Anthropic key but the run is not active: judged on activity.
    assert_eq!(
        (&l["rss"], &l["haiku"], &l["sonnet"]),
        (
            &Value::from("warn"),
            &Value::from("ok"),
            &Value::from("down")
        )
    );
    let hist = s["score_hist"].as_array().unwrap();
    assert_eq!(hist.len(), 6);
    assert_eq!(hist[0], serde_json::json!({"from": 40, "to": 50, "n": 2}));
    assert_eq!(hist[5], serde_json::json!({"from": 90, "to": 100, "n": 1}));
    assert_eq!(s["phase"], "not_started");
    assert_eq!(s["series"]["days"], serde_json::json!([]));
    assert_eq!(s["funnel"]["math_pit"], 0);
}

#[test]
fn pause_file_stops_new_investigations() {
    let f = started();
    let c = &f.conn;
    let now = START + 600;
    candidate(c, 1, "EV1", "queued", START + 300);
    assert_eq!(
        run::next_investigation(c, &f.settings, now).unwrap(),
        Some(1)
    );

    let pause = f.dir.path().join("PAUSE");
    std::fs::write(&pause, "").unwrap();
    assert_eq!(run::next_investigation(c, &f.settings, now).unwrap(), None);
    assert_eq!(status::build(c, &f.settings, now).unwrap()["paused"], true);
    std::fs::remove_file(&pause).unwrap();
    assert_eq!(
        run::next_investigation(c, &f.settings, now).unwrap(),
        Some(1)
    );

    // `pause` sets the kv flag and creates the file; `resume` clears both.
    run::set_paused(c, &f.log, f.dir.path(), true, now).unwrap();
    assert!(pause.exists());
    std::fs::remove_file(&pause).unwrap();
    assert_eq!(
        run::next_investigation(c, &f.settings, now).unwrap(),
        None,
        "kv flag alone pauses"
    );
    run::set_paused(c, &f.log, f.dir.path(), false, now).unwrap();
    assert!(!pause.exists());
    assert_eq!(
        run::next_investigation(c, &f.settings, now).unwrap(),
        Some(1)
    );
}

#[test]
fn no_investigation_outside_active_run() {
    let f = fx();
    let c = &f.conn;
    candidate(c, 1, "EV1", "queued", START);
    assert_eq!(
        run::next_investigation(c, &f.settings, START + 60).unwrap(),
        None
    );
}

#[test]
fn search_allowed_false_at_80_percent() {
    let f = started();
    let c = &f.conn;
    let now = START + 3600;
    assert_eq!(f.settings.daily_usd_cap, 1.5);
    assert_eq!(f.settings.run_usd_cap, 48.0);
    llm_spend(c, 1.19, now - 100);
    assert!(run::search_allowed(c, &f.settings, now).unwrap());
    llm_spend(c, 0.02, now - 50);
    assert!(
        !run::search_allowed(c, &f.settings, now).unwrap(),
        "day spend over 1.20 of 1.50 (80 %)"
    );
    // The next UTC day the daily figure starts again.
    assert!(run::search_allowed(c, &f.settings, now + DAY).unwrap());
    // The run cap binds at 80 % as well (spend so far: 1.21 + 37.18 = 38.39 of 48).
    llm_spend(c, 37.18, START + 60);
    assert!(run::search_allowed(c, &f.settings, now + 2 * DAY).unwrap());
    llm_spend(c, 0.02, START + 61);
    assert!(
        !run::search_allowed(c, &f.settings, now + 2 * DAY).unwrap(),
        "run spend over 38.40 of 48 (80 %)"
    );
    assert!(!run::run_cap_hit(c, &f.settings, now + 2 * DAY).unwrap());
    llm_spend(c, 10.0, START + 120);
    assert!(run::run_cap_hit(c, &f.settings, now + 2 * DAY).unwrap());
}

#[test]
fn run_cap_hit_counts_the_smallest_label_estimate() {
    let f = started();
    let c = &f.conn;
    let now = START + 3600;
    assert_eq!(f.settings.run_usd_cap, 48.0);
    assert_eq!(run::MIN_LABEL_ESTIMATE_USD, 0.05);
    llm_spend(c, 47.94, START + 60);
    assert!(
        !run::run_cap_hit(c, &f.settings, now).unwrap(),
        "47.94 + 0.05 is under the cap"
    );
    llm_spend(c, 0.02, START + 120);
    assert!(
        run::run_cap_hit(c, &f.settings, now).unwrap(),
        "47.96 + 0.05 passes the cap although spend is under it"
    );
}

#[test]
fn cap_no_longer_blocks_next_investigation() {
    let f = started();
    let c = &f.conn;
    let now = START + 3600;
    candidate(c, 1, "EV1", "queued", now - 60);
    llm_spend(c, 5.0, now - 100);
    // The feed still reports the cap; the investigator takes the candidate anyway (each policy's own
    // refused call becomes `cap_skipped:<scope>`).
    assert!(run::cap_hit(c, &f.settings, now).unwrap());
    assert_eq!(
        run::next_investigation(c, &f.settings, now).unwrap(),
        Some(1)
    );
    llm_spend(c, 100.0, now - 90);
    assert_eq!(
        run::next_investigation(c, &f.settings, now).unwrap(),
        Some(1)
    );
}

#[test]
fn finished_waits_for_label_passes() {
    let f = started();
    let c = &f.conn;
    let after = START + 30 * DAY + 10;
    candidate(c, 1, "EV1", "decided", START + 100);
    c.execute(
        "INSERT INTO labels (candidate_id, pass, due_ts) VALUES (1, 1, ?1)",
        [START + 3600],
    )
    .unwrap();
    assert_eq!(run::phase(c, after).unwrap(), Phase::SettlementOnly);
    for open in ["error", "cap_deferred"] {
        c.execute("UPDATE labels SET status = ?1", [open]).unwrap();
        assert_eq!(
            run::phase(c, after).unwrap(),
            Phase::SettlementOnly,
            "{open}"
        );
    }
    for closed in ["ok", "failed", "expired"] {
        c.execute("UPDATE labels SET status = ?1", [closed])
            .unwrap();
        assert_eq!(run::phase(c, after).unwrap(), Phase::Finished, "{closed}");
    }
}

#[tokio::test]
async fn labeller_step_skips_when_paused() {
    let f = started();
    let c = &f.conn;
    let h = http(f.dir.path());
    let news = NewsEndpoints::default();
    let deps = Deps {
        http: &h,
        conn: c,
        log: &f.log,
        settings: &f.settings,
        news: &news,
        kalshi_base: "http://127.0.0.1:9",
        anthropic_base: "http://127.0.0.1:9",
        search_allowed: true,
    };
    let now = START + 3600;
    // Active and not paused: the pass runs (nothing is due, so nothing happens and nothing is called).
    let pass = run::labeller_step(&deps, &|| now).await.unwrap();
    assert_eq!(pass, Some(informed_pit::labels::LabelPass::default()));
    run::set_paused(c, &f.log, f.dir.path(), true, now).unwrap();
    assert_eq!(run::labeller_step(&deps, &|| now).await.unwrap(), None);
    run::set_paused(c, &f.log, f.dir.path(), false, now).unwrap();
    // Before the run starts and once it is finished there is nothing to label.
    assert_eq!(
        run::labeller_step(&deps, &|| START - 60).await.unwrap(),
        None
    );
    assert_eq!(
        run::labeller_step(&deps, &|| START + 31 * DAY)
            .await
            .unwrap(),
        None
    );
}

#[test]
fn status_write_is_atomic_file() {
    let f = started();
    status::write(&f.conn, &f.settings, START + 60).unwrap();
    let body = std::fs::read_to_string(f.dir.path().join("status.json")).unwrap();
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["updated_ts"], START + 60);
    assert!(!f.dir.path().join("status.json.tmp").exists());
}

#[test]
fn report_has_every_section() {
    let f = started();
    let c = &f.conn;
    candidate(c, 7, "EV7", "decided", START + 100);
    dossier_row(c, 7, 0, 1, "favours_move", 0);
    // Decisions inserted out of order: the report lists Q0..Q2.
    for p in ["Q2", "Q0", "Q1"] {
        pdec(c, 7, p, START + 250, (p == "Q0").then_some(1), "no_buy");
    }
    c.execute(
        "INSERT INTO decisions_llm (candidate_id, policy, ts, decision, probability, reason)
         VALUES (7, 'Q2', ?1, 'no_buy', 0.4, 'nothing found')",
        [START + 240],
    )
    .unwrap();
    let did = c.last_insert_rowid();
    c.execute(
        "UPDATE policy_decisions SET llm_decision_id = ?1 WHERE candidate_id = 7 AND policy = 'Q2'",
        [did],
    )
    .unwrap();
    llm_decision(c, 7, "Q1", "buy");
    // Maker orders inserted Q1 before Q0: listed Q0 first.
    maker_order_row(c, 7, "Q1", "EV7", 48, "pending", START + 260);
    maker_order_row(c, 7, "Q0", "EV7", 48, "filled", START + 255);
    let t = trade_for(c, "Q0", 7, "EV7", 25, START + 300);
    settle(c, t, 1000, START + DAY);
    for (n, status, explained) in [(1, "ok", 0), (2, "ok", 1), (3, "pending", -1)] {
        c.execute(
            "INSERT INTO labels (candidate_id, pass, due_ts, status, explained, timing)
             VALUES (7, ?1, ?2, ?3, CASE WHEN ?4 < 0 THEN NULL ELSE ?4 END, CASE WHEN ?4 = 1 THEN 'after' END)",
            params![n, START + n * 3600, status, explained],
        )
        .unwrap();
    }
    c.execute(
        "INSERT INTO llm_calls (ts, role, model_requested, status, candidate_id, search_count, resume_index)
         VALUES (?1, 'search_review', 'claude-sonnet-5-6', 'pause_turn', 7, 1, 0)",
        [START + 210],
    )
    .unwrap();

    let trail = report::build(c, 7).unwrap();
    assert_eq!(trail["candidate"]["event_ticker"], "EV7");
    assert_eq!(trail["settlements"][0]["pnl_c"], 1000);
    assert!(trail.get("sonnet_reviews").is_none());

    let pd = trail["policy_decisions"].as_array().unwrap();
    let order: Vec<_> = pd.iter().map(|r| r["policy"].as_str().unwrap()).collect();
    assert_eq!(order, ["Q0", "Q1", "Q2"]);
    assert_eq!(pd[0]["prefilter_ok"], 1);
    assert_eq!(pd[2]["llm_decision_id"], did);
    assert!(pd[0].get("review_id").is_none());
    assert!(pd[0].as_object().unwrap().contains_key("detail_json"));

    assert!(trail.get("reviews").is_none());
    let dossiers = trail["dossier"].as_array().unwrap();
    assert_eq!(dossiers.len(), 1);
    let d = &dossiers[0];
    assert_eq!(d["already_explained"], 0);
    assert_eq!(d["catalyst_before_close"], 1);
    assert_eq!(d["public_expectation"], "favours_move");
    assert_eq!(d["market_type"], "scheduled_decision");
    assert_eq!(d["searches_used"], 2);
    assert_eq!(d["sampled"], 0);
    // The JSON columns come parsed.
    assert!(d.get("sources_json").is_none() && d.get("catalyst_json").is_none());
    assert_eq!(d["sources"]["explaining"][0]["url"], "https://x.test/a");
    assert_eq!(d["catalyst"]["what"], "vote");

    let dl = trail["decisions_llm"].as_array().unwrap();
    let order: Vec<_> = dl.iter().map(|r| r["policy"].as_str().unwrap()).collect();
    assert_eq!(order, ["Q1", "Q2"]);
    assert_eq!(dl[0]["decision"], "buy");
    assert_eq!(dl[1]["id"], did);
    assert_eq!(dl[1]["probability"], 0.4);
    assert_eq!(dl[1]["reason"], "nothing found");

    let mo = trail["maker_orders"].as_array().unwrap();
    let order: Vec<_> = mo.iter().map(|r| r["policy"].as_str().unwrap()).collect();
    assert_eq!(order, ["Q0", "Q1"]);
    assert_eq!(mo[0]["status"], "filled");
    assert_eq!(mo[1]["status"], "pending");
    assert_eq!(mo[0]["limit_c"], 48);

    assert_eq!(trail["labels"]["passes"].as_array().unwrap().len(), 3);
    assert_eq!(trail["labels"]["derived_label"], "explained_later");
    let calls = trail["llm_calls"].as_array().unwrap();
    assert_eq!(calls[0]["search_count"], 1);
    assert_eq!(calls[0]["resume_index"], 0);

    let text = report::text(&trail);
    for section in [
        "candidate",
        "members",
        "searches",
        "dossier",
        "decisions_llm",
        "policy_decisions",
        "maker_orders",
        "labels",
        "llm_calls",
        "paper_trades",
        "settlements",
        "events",
        "errors",
    ] {
        assert!(text.contains(&format!("== {section}")), "{section}");
    }
    assert!(text.contains("derived_label=explained_later"), "{text}");
    assert!(text.contains("https://x.test/a"), "{text}");
    assert!(text.contains("nothing found"), "{text}");
    for gone in ["phrases", "articles", "haiku", "sonnet_reviews", "reviews"] {
        assert!(!text.contains(&format!("== {gone}")), "{gone}");
    }
    assert!(report::build(c, 999).is_err());
}

fn http(dir: &std::path::Path) -> Http {
    Http::with_spacing(EventLog::new(dir), HashMap::new())
        .with_backoff_base(Duration::from_millis(1))
}

fn kv_i64(conn: &Connection, key: &str) -> Option<i64> {
    run::kv_i64(conn, key).unwrap()
}

#[tokio::test]
async fn failed_settlement_pass_turns_the_light_warn_then_down() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 100);
    // Closed by START + DAY + 200 (trade close_ts = opened + 1 day).
    trade(c, 1, "EV1", 25, START + 200);
    let now = START + DAY + 600;
    run::kv_set(c, "hb:settlement", &(now - 700).to_string()).unwrap();
    assert_eq!(
        status::build(c, &f.settings, now).unwrap()["lights"]["settlement"],
        "ok"
    );
    let h = http(f.dir.path());
    let broken = MockServer::start().await; // no routes: the market fetch fails
    let pass = run::settlement_pass(&Client::with_base(&h, &broken.uri()), c, &f.log, now).await;
    assert_eq!((pass.settled, pass.failures), (0, 1));
    assert_eq!(
        kv_i64(c, "hb:settlement"),
        Some(now - 700),
        "no heartbeat on failure"
    );
    assert_eq!(
        status::build(c, &f.settings, now).unwrap()["lights"]["settlement"],
        "warn"
    );
    // Still failing more than 10 periods (100 min) after the last good pass: down.
    assert_eq!(
        status::build(c, &f.settings, now + 6000).unwrap()["lights"]["settlement"],
        "down"
    );
    // A pass with nothing due beats again.
    let idle = run::settlement_pass(
        &Client::with_base(&h, &broken.uri()),
        c,
        &f.log,
        START + 300,
    )
    .await;
    assert_eq!(idle.failures, 0);
    assert_eq!(kv_i64(c, "hb:settlement"), Some(START + 300));
}

#[test]
fn paper_buys_bounded_by_run_window() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 100);
    pdec(c, 1, "Q0", START + 150, Some(1), "buy");
    trade_for(c, "Q0", 1, "EV1", 25, START + 200);
    // Created after the window closed: its buy is not a run buy.
    candidate(c, 2, "EV2", "decided", START + 30 * DAY + 5);
    pdec(c, 2, "Q0", START + 30 * DAY + 10, Some(1), "buy");
    trade_for(c, "Q0", 2, "EV2", 25, START + 30 * DAY + 20);
    let s = status::build(c, &f.settings, START + 31 * DAY).unwrap();
    assert_eq!(s["funnel"]["buys"]["Q0"], 1);
    assert_eq!(s["funnel"]["math_pit"], 1);
    assert_eq!(s["today"]["bought_by_policy"]["Q0"], 0);
}

#[test]
fn finished_waits_for_investigations() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "investigating", START + 30 * DAY - 60);
    assert_eq!(
        run::phase(c, START + 30 * DAY + 10).unwrap(),
        Phase::SettlementOnly
    );
    c.execute("UPDATE candidates SET status = 'decided' WHERE id = 1", [])
        .unwrap();
    assert_eq!(
        run::phase(c, START + 30 * DAY + 10).unwrap(),
        Phase::Finished
    );
}

#[test]
fn verdict_is_per_policy_and_fill_kind() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV", "decided", START + 100);
    // 30 settled Q0 trades of each kind on distinct events: the maker fills win, the taker fills lose.
    for i in 0..30 {
        let m = trade_kind(
            c,
            "Q0",
            FillKind::Maker,
            1,
            &format!("A{i}"),
            10,
            START + 200,
        );
        settle(c, m, 100, START + 300 + i);
        let t = trade_kind(
            c,
            "Q0",
            FillKind::Taker,
            1,
            &format!("B{i}"),
            10,
            START + 200,
        );
        settle(c, t, -50, START + 300 + i);
    }
    let now = START + 40 * DAY;
    let q0m = run::load_verdict(c, Policy::Q0, FillKind::Maker, now).unwrap();
    let q0t = run::load_verdict(c, Policy::Q0, FillKind::Taker, now).unwrap();
    assert_eq!((q0m.n, q0m.label.as_str(), q0m.pnl_c), (30, "KEEP", 3000));
    assert_eq!(
        (q0t.n, q0t.label.as_str(), q0t.pnl_c),
        (30, "SHUT OFF", -1500)
    );
    let q1m = run::load_verdict(c, Policy::Q1, FillKind::Maker, now).unwrap();
    assert_eq!((q1m.n, q1m.label.as_str()), (0, "NOT ENOUGH TRADES"));
    // `load_verdicts` is the maker map, one entry per policy.
    let makers = run::load_verdicts(c, now).unwrap();
    assert_eq!(makers.len(), 3);
    assert_eq!(makers[&Policy::Q0], q0m);
    assert_eq!(makers[&Policy::Q1], q1m);
    assert_eq!(
        makers[&Policy::Q2],
        run::load_verdict(c, Policy::Q2, FillKind::Maker, now).unwrap()
    );
    // `load_verdicts_by_kind` holds both kinds of every policy.
    let by_kind = run::load_verdicts_by_kind(c, now).unwrap();
    assert_eq!(by_kind.len(), 6);
    assert_eq!(by_kind[&(Policy::Q0, FillKind::Maker)], q0m);
    assert_eq!(by_kind[&(Policy::Q0, FillKind::Taker)], q0t);
    assert_eq!(by_kind[&(Policy::Q1, FillKind::Maker)], q1m);
    assert_eq!(by_kind[&(Policy::Q2, FillKind::Taker)].n, 0);
    // Ten days after the window with nothing open, pending or due, the run is finished: both are final.
    assert!(!q0m.provisional && !q0t.provisional);
}

#[test]
fn settled_trades_filters_by_kind() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 100);
    candidate(c, 2, "EV2", "decided", START + 100);
    let m = trade_kind(c, "Q0", FillKind::Maker, 1, "EV1", 10, START + 200);
    let t = trade_kind(c, "Q0", FillKind::Taker, 1, "EV1", 12, START + 200);
    let q1 = trade_kind(c, "Q1", FillKind::Taker, 2, "EV2", 7, START + 200);
    settle(c, m, 100, START + 300);
    settle(c, t, -40, START + 301);
    settle(c, q1, 5, START + 302);

    let all = run::settled_trades(c, None, None, i64::MAX).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(
        all.iter().map(|x| x.fill_kind).collect::<Vec<_>>(),
        [FillKind::Maker, FillKind::Taker, FillKind::Taker]
    );
    let makers = run::settled_trades(c, None, Some(FillKind::Maker), i64::MAX).unwrap();
    assert_eq!(makers.len(), 1);
    assert_eq!((makers[0].contracts, makers[0].pnl_c), (10, 100));
    assert_eq!(makers[0].fill_kind, FillKind::Maker);
    let takers = run::settled_trades(c, None, Some(FillKind::Taker), i64::MAX).unwrap();
    assert_eq!(takers.len(), 2);
    assert!(takers.iter().all(|x| x.fill_kind == FillKind::Taker));
    // Policy and kind filters combine; `until` is exclusive on `settled_ts`.
    let q0t = run::settled_trades(c, Some(Policy::Q0), Some(FillKind::Taker), i64::MAX).unwrap();
    assert_eq!(q0t.len(), 1);
    assert_eq!(q0t[0].contracts, 12);
    assert_eq!(
        run::settled_trades(c, Some(Policy::Q0), None, START + 301)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn finished_waits_for_pending_maker_orders() {
    let f = started();
    let c = &f.conn;
    let after = START + 30 * DAY + 10;
    candidate(c, 1, "EV1", "decided", START + 30 * DAY - 3600);
    assert_eq!(run::phase(c, after).unwrap(), Phase::Finished);
    // One pending order placed in the last hour of the run: no open trade, no label pass, yet not finished.
    let id = maker_order(
        c,
        &f.log,
        1,
        "EV1",
        "EV1-M",
        44,
        10,
        START + 30 * DAY - 3600,
        START + 32 * DAY,
    );
    assert_eq!(run::phase(c, after).unwrap(), Phase::SettlementOnly);
    c.execute(
        "UPDATE maker_orders SET status = 'unfilled', reason = 'expired', resolved_ts = ?2 WHERE id = ?1",
        params![id, after],
    )
    .unwrap();
    assert_eq!(run::phase(c, after).unwrap(), Phase::Finished);
}

#[tokio::test]
async fn minute_step_resolves_pending_maker_orders_before_settlement() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 50);
    // A YES order at 44 for 10 placed at +100 on a market that closes at +200; a print at 44 x 10 at +150.
    let placed = START + 100;
    let close_ts = START + 200;
    let id = maker_order(c, &f.log, 1, "EV1", "EV1-M", 44, 10, placed, close_ts);
    print(c, "EV1-M", placed + 50, 44.0, 10.0);
    // The watcher is idle (no active market) and the settlement pass finds the market finalized yes.
    let server = MockServer::start().await;
    mock_market(&server, "EV1-M", "EV1", close_ts, "yes").await;
    let h = http(f.dir.path());
    let now = START + 600;
    let mut last_settle = 0;
    let rules = rules();
    run::minute_step_with(
        &h,
        &server.uri(),
        c,
        &f.log,
        &f.settings,
        now,
        &mut last_settle,
        &|| now,
        &rules,
    )
    .await
    .unwrap();

    let (status, filled, trade_id) = order_state(c, id);
    assert_eq!((status.as_str(), filled), ("filled", 10));
    let trade_id = trade_id.expect("a maker trade was opened");
    let (kind, tstatus, contracts, cost_c): (String, String, i64, i64) = c
        .query_row(
            "SELECT fill_kind, status, contracts, cost_c FROM paper_trades WHERE id = ?1",
            [trade_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((kind.as_str(), contracts, cost_c), ("maker", 10, 440));
    // The same step's settlement pass (after the maker pass) settled the new trade: 10 x 100 - 440 = 560.
    assert_eq!(tstatus, "settled");
    let pnl: i64 = c
        .query_row(
            "SELECT pnl_c FROM settlements WHERE trade_id = ?1",
            [trade_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pnl, 560);
    assert_eq!(last_settle, now);
    assert_eq!(kv_i64(c, "hb:maker"), Some(now));
    assert_eq!(kv_i64(c, "hb:settlement"), Some(now));
    assert_eq!(count(c, "SELECT COUNT(*) FROM errors"), 0);
    assert_eq!(
        count(c, "SELECT COUNT(*) FROM events WHERE kind = 'maker_fill'"),
        1
    );
}

#[tokio::test]
async fn maker_failure_is_an_error_row_not_a_loop_error() {
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 50);
    let placed = START + 100;
    let id = maker_order(
        c,
        &f.log,
        1,
        "EV1",
        "EV1-M",
        44,
        10,
        placed,
        START + 2 * DAY,
    );
    // Corrupt the order: it points at a candidate that does not exist, so the fill cannot open its trade
    // (the foreign key is checked when the trade row is written).
    c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    c.execute(
        "UPDATE maker_orders SET candidate_id = 999 WHERE id = ?1",
        [id],
    )
    .unwrap();
    c.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    print(c, "EV1-M", placed + 30, 44.0, 10.0);
    let h = http(f.dir.path());
    let now = START + 600;
    let mut last_settle = i64::MAX / 2; // no settlement pass in this step
    let rules = rules();
    run::minute_step(
        &h,
        c,
        &f.log,
        &f.settings,
        now,
        &mut last_settle,
        &|| now,
        &rules,
    )
    .await
    .unwrap();

    assert_eq!(
        count(c, "SELECT COUNT(*) FROM errors WHERE source = 'maker'"),
        1
    );
    assert_eq!(
        count(c, "SELECT COUNT(*) FROM events WHERE kind = 'loop_error'"),
        0
    );
    assert_eq!(kv_i64(c, "hb:maker"), None, "no heartbeat on failure");
    // The order is left pending for the next pass; nothing was half-written.
    let (status, filled, trade_id) = order_state(c, id);
    assert_eq!((status.as_str(), filled, trade_id), ("pending", 0, None));
    assert_eq!(count(c, "SELECT COUNT(*) FROM paper_trades"), 0);
}

#[test]
fn voids_excluded_from_verdict_and_win_rate() {
    // 30 decided trades (positive) plus 5 voids: n = 30, voids = 5, label from the 30.
    let mut v: Vec<SettledTrade> = (0..30)
        .map(|i| SettledTrade {
            event_ticker: format!("E{i}"),
            contracts: 10,
            pnl_c: if i < 20 { 100 } else { -50 },
            void: false,
            fill_kind: FillKind::Maker,
        })
        .collect();
    let decided = run::verdict(&v);
    for i in 0..5 {
        v.push(SettledTrade {
            event_ticker: format!("V{i}"),
            contracts: 25,
            pnl_c: 0,
            void: true,
            fill_kind: FillKind::Maker,
        });
    }
    let with_voids = run::verdict(&v);
    assert_eq!((with_voids.n, with_voids.voids), (30, 5));
    assert_eq!(with_voids.label, "KEEP");
    assert_eq!(with_voids.events, 30);
    assert_eq!(with_voids.mean_c_per_contract, decided.mean_c_per_contract);
    assert_eq!(
        (with_voids.ci_lo, with_voids.ci_hi),
        (decided.ci_lo, decided.ci_hi)
    );
    // 29 decided + 1 void is still not enough trades.
    let few: Vec<SettledTrade> = v.iter().skip(1).take(30).cloned().collect();
    assert_eq!(run::verdict(&few).label, "NOT ENOUGH TRADES");

    // Status: the void is counted apart and is not a loss in the win rate.
    let f = started();
    let c = &f.conn;
    candidate(c, 1, "EV1", "decided", START + 100);
    candidate(c, 2, "EV2", "decided", START + 100);
    let t1 = trade_for(c, "Q0", 1, "EV1", 25, START + 200);
    let t2 = trade_for(c, "Q0", 2, "EV2", 25, START + 200);
    settle(c, t1, 400, START + 3600);
    settle_as(c, t2, "void", 0, START + 3600);
    let s = status::build(c, &f.settings, START + 7200).unwrap();
    assert_eq!(s["trades"]["voids"], 1);
    assert_eq!(s["verdict"]["voids"], 1);
    assert_eq!(s["verdict"]["n"], 1);
    assert_eq!(s["series"]["days"][0]["win_rate_cum"], 1.0);
}

#[tokio::test]
async fn expire_old_runs_after_the_run_window() {
    let f = started();
    let c = &f.conn;
    let after = START + 30 * DAY + 3600;
    // An open trade keeps the run in settlement-only; its market closes later, so no settlement request.
    candidate(c, 1, "EV1", "decided", START + 100);
    trade(c, 1, "EV1", 25, after);
    candidate(c, 2, "EV2", "queued", START + 30 * DAY - 120);
    assert_eq!(run::phase(c, after).unwrap(), Phase::SettlementOnly);
    let h = http(f.dir.path());
    let mut last_settle = i64::MAX / 2; // no settlement pass in this step
    let rules = rules();
    run::minute_step(
        &h,
        c,
        &f.log,
        &f.settings,
        after,
        &mut last_settle,
        &|| after,
        &rules,
    )
    .await
    .unwrap();
    let status: String = c
        .query_row("SELECT status FROM candidates WHERE id = 2", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(status, "stale");
}

#[tokio::test]
async fn db_error_in_a_loop_step_is_returned_and_recorded() {
    let f = started();
    let c = &f.conn;
    let h = http(f.dir.path());
    let news = NewsEndpoints::default();
    let deps = Deps {
        http: &h,
        conn: c,
        log: &f.log,
        settings: &f.settings,
        news: &news,
        kalshi_base: "http://127.0.0.1:9",
        anthropic_base: "http://127.0.0.1:9",
        search_allowed: true,
    };
    // Simulated database failure: the kv table (run window) is gone.
    c.execute_batch("ALTER TABLE kv RENAME TO kv_gone").unwrap();
    let now_fn = || START + 60;
    let err = run::investigator_step(&deps, &now_fn).await.unwrap_err();
    run::record_loop_error(c, &f.log, "investigator", &err, START + 60);
    let mut last_settle = 0;
    let err2 = run::minute_step(
        &h,
        c,
        &f.log,
        &f.settings,
        START + 60,
        &mut last_settle,
        &|| START + 60,
        &rules(),
    )
    .await
    .unwrap_err();
    run::record_loop_error(c, &f.log, "minute_loop", &err2, START + 60);
    let (errors, events): (i64, i64) = c
        .query_row(
            "SELECT (SELECT COUNT(*) FROM errors WHERE source IN ('investigator', 'minute_loop')),
                    (SELECT COUNT(*) FROM events WHERE kind = 'loop_error')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((errors, events), (2, 2));
    // Once the database is back, the next step works again.
    c.execute_batch("ALTER TABLE kv_gone RENAME TO kv").unwrap();
    assert_eq!(
        run::investigator_step(&deps, &now_fn).await.unwrap(),
        run::InvestigatorStep::Idle
    );
}
