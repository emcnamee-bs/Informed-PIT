//! Labelling passes: scheduling, the Haiku call with web search, deferral across UTC midnight, expiry and the
//! derived label. Anthropic and Kalshi are mocked.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use informed_pit::config::Settings;
use informed_pit::db;
use informed_pit::eventlog::EventLog;
use informed_pit::http::Http;
use informed_pit::investigate::Deps;
use informed_pit::labels::{
    computed_timing, derive, label_of, parse_published, run_due, schedule, user_prompt, Label,
    LabelContext, LabelReply, PassRow, MAX_ATTEMPTS, OVERDUE_EXPIRE_S, PASS_OFFSETS_S,
    PASS_SEARCHES, RETRY_S, SYSTEM_PROMPT,
};
use informed_pit::news::NewsEndpoints;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Move started 2026-11-18 14:00 UTC.
const MOVE_START: i64 = 1_795_010_400;
const CAND: i64 = 1;
const DAY: i64 = 86_400;
/// The one pass is due at move start + 48 h.
const DUE: i64 = MOVE_START + 48 * 3600;

fn day_start(ts: i64) -> i64 {
    ts - ts.rem_euclid(DAY)
}

struct Fx {
    _dir: TempDir,
    conn: Connection,
    http: Http,
    log: EventLog,
    settings: Settings,
    srv: MockServer,
    ep: NewsEndpoints,
}

async fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts, best_to_c, from_c, series_tag)
         VALUES (?1, 'EV', 'yes', ?2, 92, 'decided', ?2, ?2, 62, 40, 'politics')",
        params![CAND, MOVE_START],
    )
    .unwrap();
    for (ticker, total) in [("M-1", 92.0), ("M-2", 85.0)] {
        conn.execute(
            "INSERT INTO candidate_markets (candidate_id, ticker, score_json) VALUES (?1, ?2, ?3)",
            params![
                CAND,
                ticker,
                json!({"ticker": ticker, "total": total, "window_min": 30}).to_string()
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO markets (ticker, event_ticker, title, first_seen_ts, last_seen_ts, active)
         VALUES ('M-1', 'EV', 'Will the Fed cut rates?', 0, 0, 1)",
        [],
    )
    .unwrap();
    // The investigator schedules outside a transaction: a plain `&Connection`.
    assert_eq!(schedule(&conn, CAND, MOVE_START).unwrap(), 1);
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
    }
}

async fn run(f: &Fx, now: i64, run_cap_hit: bool) -> informed_pit::labels::LabelPass {
    let base = f.srv.uri();
    let deps = Deps {
        http: &f.http,
        conn: &f.conn,
        log: &f.log,
        settings: &f.settings,
        news: &f.ep,
        kalshi_base: &base,
        anthropic_base: &base,
        search_allowed: true,
    };
    run_due(&deps, now, true, run_cap_hit).await.unwrap()
}

fn haiku_reply(v: &Value) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [
            {"type": "text", "text": "Let me check."},
            {"type": "text", "text": v.to_string()}
        ],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 900, "output_tokens": 120,
                  "server_tool_use": {"web_search_requests": 1}}
    })
}

async fn mount_haiku(f: &Fx, v: &Value) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(haiku_reply(v)))
        .mount(&f.srv)
        .await;
}

async fn anthropic_requests(f: &Fx) -> Vec<Value> {
    f.srv
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path() == "/v1/messages")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

type Row = (String, Option<String>, Option<i64>, Option<i64>);

fn row(f: &Fx, pass: i64) -> Row {
    f.conn
        .query_row(
            "SELECT status, reason, attempts, retry_after_ts FROM labels WHERE candidate_id = ?1 AND pass = ?2",
            params![CAND, pass],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
}

fn label_events(f: &Fx) -> Vec<Value> {
    let mut stmt = f
        .conn
        .prepare("SELECT payload FROM events WHERE kind = 'label_pass' ORDER BY id")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|p| serde_json::from_str(&p.unwrap()).unwrap())
        .collect()
}

fn label_rows(f: &Fx, candidate_id: i64) -> Vec<(i64, i64, String)> {
    let mut stmt = f
        .conn
        .prepare("SELECT pass, due_ts, status FROM labels WHERE candidate_id = ?1 ORDER BY pass")
        .unwrap();
    stmt.query_map([candidate_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// The dossier row `label_of` reads: `already_explained` and its sources.
fn upsert_dossier(f: &Fx, already_explained: i64, sources: &Value) {
    f.conn
        .execute(
            "INSERT INTO dossiers (candidate_id, ts, already_explained, catalyst_before_close, public_expectation, market_type, sources_json)
             VALUES (?1, 0, ?2, 0, 'silent', 'other', ?3)
             ON CONFLICT(candidate_id) DO UPDATE SET already_explained = excluded.already_explained,
                                                    sources_json = excluded.sources_json",
            params![CAND, already_explained, sources.to_string()],
        )
        .unwrap();
}

// ---------------------------------------------------------------------------------------------------------

/// REVIEW FOCUS 7: one pass at move start + 48 h; scheduling again changes nothing.
#[tokio::test]
async fn schedule_creates_one_pending_pass_at_48h_and_is_idempotent() {
    let f = fx().await;
    assert_eq!(PASS_OFFSETS_S, [48 * 3600]);
    assert_eq!(PASS_SEARCHES, [3]);
    assert_eq!(label_rows(&f, CAND), vec![(1, DUE, "pending".to_string())]);
    // A repeat (the investigator retrying a candidate) inserts nothing, also from inside a transaction.
    assert_eq!(schedule(&f.conn, CAND, MOVE_START).unwrap(), 0);
    let tx = f.conn.unchecked_transaction().unwrap();
    assert_eq!(schedule(&tx, CAND, MOVE_START + 999).unwrap(), 0);
    tx.commit().unwrap();
    assert_eq!(label_rows(&f, CAND), vec![(1, DUE, "pending".to_string())]);
    // A row already answered is not reset either.
    f.conn
        .execute(
            "UPDATE labels SET status = 'ok', explained = 0 WHERE candidate_id = ?1",
            [CAND],
        )
        .unwrap();
    assert_eq!(schedule(&f.conn, CAND, MOVE_START).unwrap(), 0);
    assert_eq!(label_rows(&f, CAND), vec![(1, DUE, "ok".to_string())]);
}

fn p(status: &str, explained: Option<bool>, timing: Option<&str>) -> PassRow {
    PassRow {
        status: status.to_string(),
        explained,
        timing: timing.map(str::to_string),
    }
}

#[test]
fn derive_rules_with_one_pass() {
    let ok_no = || p("ok", Some(false), None);
    // The dossier found a public explanation: that wins over everything.
    assert_eq!(derive(Some(true), &[ok_no()]), Label::ExplainedAtReview);
    assert_eq!(
        derive(Some(true), &[p("ok", Some(true), Some("before"))]),
        Label::ExplainedAtReview
    );
    assert_eq!(derive(Some(true), &[]), Label::ExplainedAtReview);
    // The ok pass explained with timing "before".
    assert_eq!(
        derive(Some(false), &[p("ok", Some(true), Some("before"))]),
        Label::ExplainedBeforeMove
    );
    // Explained during, after or with unknown timing: explained later.
    for timing in [Some("during"), Some("after"), Some("unknown"), None] {
        assert_eq!(
            derive(None, &[p("ok", Some(true), timing)]),
            Label::ExplainedLater,
            "{timing:?}"
        );
    }
    // The one pass ok and nothing explained.
    assert_eq!(derive(Some(false), &[ok_no()]), Label::NeverExplained);
    assert_eq!(derive(None, &[ok_no()]), Label::NeverExplained);
    // No answer without an explanation is incomplete: no row, pending, cap_deferred, expired, failed, error.
    assert_eq!(derive(None, &[]), Label::Incomplete);
    for status in ["pending", "cap_deferred", "expired", "failed", "error"] {
        assert_eq!(
            derive(Some(false), &[p(status, None, None)]),
            Label::Incomplete,
            "{status}"
        );
    }
    // A pass that is not ok does not count as an explanation even if it carries one.
    assert_eq!(
        derive(None, &[p("expired", Some(true), Some("before"))]),
        Label::Incomplete
    );
    assert_eq!(Label::NeverExplained.as_str(), "never_explained");
    assert_eq!(Label::ExplainedAtReview.as_str(), "explained_at_review");
}

#[tokio::test]
async fn label_of_reads_the_dossier_and_the_pass() {
    let f = fx().await;
    assert_eq!(label_of(&f.conn, CAND).unwrap(), Label::Incomplete);
    f.conn
        .execute(
            "UPDATE labels SET status = 'ok', explained = 0 WHERE candidate_id = ?1",
            [CAND],
        )
        .unwrap();
    assert_eq!(label_of(&f.conn, CAND).unwrap(), Label::NeverExplained);
    // A dossier that says already explained but names no explaining source with a URL does not count:
    // the pass decides.
    upsert_dossier(
        &f,
        1,
        &json!({"explaining": [{"url": "", "title": "no link"}], "expectation": [
            {"url": "https://other.example/x", "title": "unrelated"}]}),
    );
    assert_eq!(label_of(&f.conn, CAND).unwrap(), Label::NeverExplained);
    // An explaining source with a URL under already_explained = 0 does not count either.
    upsert_dossier(
        &f,
        0,
        &json!({"explaining": [{"url": "https://news.example/fed", "title": "Fed"}], "expectation": []}),
    );
    assert_eq!(label_of(&f.conn, CAND).unwrap(), Label::NeverExplained);
    // already_explained = 1 with a URL-bearing explaining source: explained at review, whatever the pass says.
    upsert_dossier(
        &f,
        1,
        &json!({"explaining": [{"url": "https://news.example/fed", "title": "Fed",
                                "published_at": "2026-11-18T10:00:00Z", "timing": "before"}],
                "expectation": []}),
    );
    assert_eq!(label_of(&f.conn, CAND).unwrap(), Label::ExplainedAtReview);
    f.conn
        .execute(
            "UPDATE labels SET status = 'pending', explained = NULL WHERE candidate_id = ?1",
            [CAND],
        )
        .unwrap();
    assert_eq!(label_of(&f.conn, CAND).unwrap(), Label::ExplainedAtReview);
}

/// Mount the market read a pass makes (title, subtitle, rules).
async fn mount_market(f: &Fx) {
    Mock::given(method("GET"))
        .and(path("/markets/M-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"market": {
            "ticker": "M-1", "event_ticker": "EV", "title": "Fed decision", "yes_sub_title": "Cut by 25bp",
            "rules_primary": "Resolves yes if the Fed cuts.", "close_time": "2026-12-01T00:00:00Z",
            "status": "active", "result": "", "yes_bid_dollars": "0.6000", "yes_ask_dollars": "0.6400",
            "last_price_dollars": "0.6200", "volume_fp": "10.00", "volume_24h_fp": "5.00",
            "open_interest_fp": "7.00"}})))
        .mount(&f.srv)
        .await;
}

/// The request shape is v2's proven Haiku shape: three searches, two fetches, thinking disabled, no
/// `output_config` at all (no effort, no format), 800 output tokens, the cached system block.
#[tokio::test]
async fn run_due_sends_three_searches_and_no_effort() {
    let f = fx().await;
    mount_market(&f).await;
    mount_haiku(
        &f,
        &json!({"explained": false, "explanation": "nothing", "source_url": null,
                "source_title": null, "published_at": null, "timing": null, "confidence": 0.3}),
    )
    .await;
    let out = run(&f, DUE + 60, false).await;
    assert_eq!(out.done, 1);
    let reqs = anthropic_requests(&f).await;
    assert_eq!(reqs.len(), 1);
    let body = &reqs[0];
    assert_eq!(body["model"], "claude-haiku-5-5");
    assert_eq!(body["max_tokens"], 800);
    assert_eq!(
        body["tools"],
        json!([
            {"type": "web_search_20260209", "name": "web_search", "max_uses": 3},
            {"type": "web_fetch_20260209", "name": "web_fetch", "max_uses": 2, "max_content_tokens": 8000}
        ])
    );
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
    assert!(body.get("output_config").is_none(), "{body}");
    assert!(body.get("tool_choice").is_none());
    assert_eq!(body["system"][0]["text"], SYSTEM_PROMPT);
    // One pass: there is never a previous answer to show.
    let user = body["messages"][0]["content"].to_string();
    assert!(!user.contains("<previous>"), "{user}");
    assert!(user.contains("Hours since the move: 48"), "{user}");
}

#[tokio::test]
async fn run_due_calls_haiku_and_stores_fields() {
    let f = fx().await;
    mount_market(&f).await;
    mount_haiku(
        &f,
        &json!({"explained": true, "explanation": "The Fed announced a cut.",
                "source_url": "https://example.com/fed-cut", "source_title": "Fed cuts rates",
                "published_at": "2026-11-18 14:20", "timing": "after", "confidence": 0.8}),
    )
    .await;

    let now = DUE + 60;
    let out = run(&f, now, false).await;
    assert_eq!(
        (out.done, out.deferred, out.errors, out.expired),
        (1, 0, 0, 0)
    );

    let reqs = anthropic_requests(&f).await;
    assert_eq!(reqs.len(), 1);
    let body = &reqs[0];
    let user = body["messages"][0]["content"].to_string();
    assert!(
        user.contains("Fed decision") && user.contains("Cut by 25bp"),
        "{user}"
    );
    assert!(user.contains("2026-11-18T14:00:00Z"), "{user}");

    #[allow(clippy::type_complexity)]
    let r: (String, i64, String, String, String, i64, String, f64, Option<i64>) = f
        .conn
        .query_row(
            "SELECT status, explained, source_url, source_title, published_at, published_ts, timing, confidence, llm_call_id
             FROM labels WHERE candidate_id = ?1 AND pass = 1",
            [CAND],
            |r| {
                Ok((
                    r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?,
                    r.get(7)?, r.get(8)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(r.0, "ok");
    assert_eq!(r.1, 1);
    assert_eq!(r.2, "https://example.com/fed-cut");
    assert_eq!(r.3, "Fed cuts rates");
    assert_eq!(r.4, "2026-11-18 14:20");
    assert_eq!(r.5, MOVE_START + 20 * 60);
    // Published 20 minutes into the 30-minute move: computed `during`; the model's `after` is kept aside.
    assert_eq!(r.6, "during");
    let timing_model: String = f
        .conn
        .query_row(
            "SELECT timing_model FROM labels WHERE candidate_id = ?1 AND pass = 1",
            [CAND],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(timing_model, "after");
    assert!((r.7 - 0.8).abs() < 1e-9);
    assert!(r.8.is_some());
    // The event and the cost row.
    let ev = label_events(&f);
    assert_eq!(ev.len(), 1);
    assert_eq!(
        (ev[0]["pass"].as_i64(), ev[0]["status"].as_str()),
        (Some(1), Some("ok"))
    );
    let role: String = f
        .conn
        .query_row("SELECT role FROM llm_calls", [], |r| r.get(0))
        .unwrap();
    assert_eq!(role, "label");
    assert_eq!(label_of(&f.conn, CAND).unwrap(), Label::ExplainedLater);
}

#[tokio::test]
async fn cap_deferred_pass_runs_after_utc_midnight() {
    let f = fx().await;
    // The day the pass fell due; the deferral happened at 23:00 that day.
    let d = day_start(DUE);
    f.conn
        .execute(
            "UPDATE labels SET status = 'cap_deferred', done_ts = ?2 WHERE candidate_id = ?1",
            params![CAND, d + 23 * 3600],
        )
        .unwrap();
    mount_haiku(
        &f,
        &json!({"explained": false, "explanation": "nothing found", "confidence": 0.5}),
    )
    .await;

    // Same UTC day as the deferral: nothing is sent.
    let out = run(&f, d + 23 * 3600 + 1_800, false).await;
    assert_eq!(out, informed_pit::labels::LabelPass::default());
    assert!(anthropic_requests(&f).await.is_empty());
    assert_eq!(row(&f, 1).0, "cap_deferred");

    // 00:05 the next day: it runs.
    let out = run(&f, d + DAY + 300, false).await;
    assert_eq!(out.done, 1);
    assert_eq!(anthropic_requests(&f).await.len(), 1);
    assert_eq!(row(&f, 1).0, "ok");
}

#[tokio::test]
async fn expires_after_seven_days_overdue() {
    let f = fx().await;
    let due = MOVE_START + PASS_OFFSETS_S[0];
    assert_eq!(due, DUE);
    // Exactly at the limit it still runs; one second later it is expired.
    mount_haiku(
        &f,
        &json!({"explained": false, "explanation": "none", "confidence": 0.5}),
    )
    .await;
    let out = run(&f, due + OVERDUE_EXPIRE_S + 1, false).await;
    assert_eq!((out.expired, out.done), (1, 0));
    assert!(anthropic_requests(&f).await.is_empty());
    let r = row(&f, 1);
    assert_eq!((r.0.as_str(), r.1.as_deref()), ("expired", Some("overdue")));
    let ev = label_events(&f);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0]["status"], "expired");
    assert_eq!(ev[0]["reason"], "overdue");
    // An expired pass is not picked up again.
    let out = run(&f, due + OVERDUE_EXPIRE_S + 7_200, false).await;
    assert_eq!(out, informed_pit::labels::LabelPass::default());
}

#[tokio::test]
async fn at_the_overdue_limit_the_pass_still_runs() {
    let f = fx().await;
    mount_haiku(
        &f,
        &json!({"explained": false, "explanation": "none", "confidence": 0.5}),
    )
    .await;
    let out = run(&f, DUE + OVERDUE_EXPIRE_S, false).await;
    assert_eq!((out.done, out.expired), (1, 0));
}

#[tokio::test]
async fn run_cap_expires_with_reason() {
    let f = fx().await;
    let out = run(&f, DUE + 3600, true).await;
    assert_eq!((out.expired, out.done), (1, 0));
    assert!(anthropic_requests(&f).await.is_empty());
    let r = row(&f, 1);
    assert_eq!((r.0.as_str(), r.1.as_deref()), ("expired", Some("run_cap")));
    assert_eq!(label_events(&f)[0]["reason"], "run_cap");
}

/// REVIEW FOCUS 2: at $1.50 spent today (the default day cap) the governor refuses the pass before any
/// request; the pass is `cap_deferred` with reason `day` and the batch stops there.
#[tokio::test]
async fn day_cap_hit_defers_the_pass_and_stops_the_batch_at_1_50() {
    let f = fx().await;
    assert_eq!(f.settings.daily_usd_cap, 1.50);
    // The governor sums today's spend by the wall clock.
    let wall_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    f.conn
        .execute(
            "INSERT INTO llm_calls (ts, role, model_requested, cost_usd, status)
             VALUES (?1, 'dossier', 'claude-haiku-5-5', 1.50, 'ok')",
            [wall_now],
        )
        .unwrap();
    // The passes of two candidates are due.
    f.conn
        .execute(
            "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts)
             VALUES (2, 'EV2', 'no', ?1, 80, 'decided', ?1, ?1)",
            [MOVE_START],
        )
        .unwrap();
    assert_eq!(schedule(&f.conn, 2, MOVE_START).unwrap(), 1);
    mount_haiku(
        &f,
        &json!({"explained": false, "explanation": "none", "confidence": 0.5}),
    )
    .await;
    let now = DUE + 3600;
    let out = run(&f, now, false).await;
    assert_eq!((out.deferred, out.done), (1, 0));
    assert!(anthropic_requests(&f).await.is_empty());
    let r = row(&f, 1);
    assert_eq!(
        (r.0.as_str(), r.1.as_deref()),
        ("cap_deferred", Some("day"))
    );
    let deferred: i64 = f
        .conn
        .query_row(
            "SELECT COUNT(*) FROM labels WHERE status = 'cap_deferred' AND done_ts = ?1",
            [now],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(deferred, 1);
    // The second candidate's pass was never touched.
    assert_eq!(label_rows(&f, 2), vec![(1, DUE, "pending".to_string())]);
    let ev = label_events(&f);
    assert_eq!(ev.len(), 1);
    assert_eq!(
        (ev[0]["status"].as_str(), ev[0]["reason"].as_str()),
        (Some("cap_deferred"), Some("day"))
    );
}

#[tokio::test]
async fn errors_retry_after_a_delay_and_fail_after_max_attempts() {
    let f = fx().await;
    // A reply that is not the JSON object asked for.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(haiku_reply(&json!(["nope"]))))
        .mount(&f.srv)
        .await;
    let mut now = DUE + 3600;
    for attempt in 1..=MAX_ATTEMPTS {
        let out = run(&f, now, false).await;
        assert_eq!((out.errors, out.done), (1, 0), "attempt {attempt}");
        let r = row(&f, 1);
        assert_eq!(r.2, Some(attempt));
        if attempt < MAX_ATTEMPTS {
            assert_eq!(r.0, "error");
            assert_eq!(r.3, Some(now + RETRY_S));
            // Not retried before its time.
            let early = run(&f, now + RETRY_S - 1, false).await;
            assert_eq!(early, informed_pit::labels::LabelPass::default());
            now += RETRY_S;
        } else {
            assert_eq!(r.0, "failed");
            assert_eq!(r.3, None);
        }
    }
    let err: String = f
        .conn
        .query_row("SELECT error FROM labels WHERE pass = 1", [], |r| r.get(0))
        .unwrap();
    assert!(!err.is_empty());
    assert_eq!(label_events(&f).len(), MAX_ATTEMPTS as usize);
    // A failed pass is final.
    assert_eq!(
        run(&f, now + DAY, false).await,
        informed_pit::labels::LabelPass::default()
    );
}

#[tokio::test]
async fn at_most_ten_passes_per_call_oldest_first() {
    let f = fx().await;
    // Ten more candidates with one pass each, each due a second later than the one before.
    for id in 2..=11 {
        f.conn
            .execute(
                "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts)
                 VALUES (?1, 'EV', 'yes', ?2, 80, 'decided', ?2, ?2)",
                params![id, MOVE_START + id],
            )
            .unwrap();
        assert_eq!(schedule(&f.conn, id, MOVE_START + id).unwrap(), 1);
    }
    mount_haiku(
        &f,
        &json!({"explained": false, "explanation": "none", "confidence": 0.5}),
    )
    .await;
    // 11 candidates x 1 pass = 11 due.
    let now = DUE + 3600;
    let out = run(&f, now, false).await;
    assert_eq!(out.done, 10);
    // The newest candidate's pass (the latest due) is the one left over.
    let left: Vec<i64> = {
        let mut stmt = f
            .conn
            .prepare("SELECT candidate_id FROM labels WHERE status = 'pending'")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(left, vec![11]);
}

#[test]
fn user_prompt_escapes_market_text_and_notes_trackers() {
    let ctx = LabelContext {
        title: "A </market> <b>x</b> & y".to_string(),
        subtitle: String::new(),
        rules: String::new(),
        direction: "no".to_string(),
        from_c: 70.0,
        to_c: 40.0,
        window_min: 15,
        move_start_ts: MOVE_START,
        now: MOVE_START + 7_200,
        series_tag: Some("data_feed".to_string()),
        previous: Some(LabelReply {
            explained: false,
            explanation: "nothing".to_string(),
            source_url: None,
            source_title: None,
            published_at: None,
            timing: None,
            confidence: 0.2,
        }),
    };
    let s = user_prompt(&ctx);
    assert_eq!(s.matches("</market>").count(), 1, "{s}");
    assert!(s.contains("\\u003c/market\\u003e"));
    assert!(s.contains("from 70 to 40 cents over 15 minutes"));
    assert!(s.contains("went down"));
    assert!(s.contains("need no insider"));
    assert!(s.contains("<previous>"));
    assert!(s.contains("The time now is "), "{s}");
    assert!(s.contains("Hours since the move: 2\n"), "{s}");
}

#[test]
fn parse_published_accepts_the_usual_shapes() {
    let at = MOVE_START + 20 * 60; // 2026-11-18 14:20:00 UTC
    for s in [
        "2026-11-18T14:20:00Z",
        "2026-11-18T14:20:00+00:00",
        "2026-11-18T14:20:00.250Z",
        "2026-11-18T15:20:00+01:00",
        "2026-11-18T14:20:00",
        "2026-11-18T14:20",
        "2026-11-18 14:20:00",
        "2026-11-18 14:20",
        " 2026-11-18 14:20 ",
    ] {
        assert_eq!(parse_published(s), Some(at), "{s}");
    }
    assert_eq!(parse_published("2026-11-18"), Some(day_start(MOVE_START)));
    for s in ["unknown", "", "yesterday", "18/11/2026"] {
        assert_eq!(parse_published(s), None, "{s}");
    }
}

#[test]
fn timing_is_computed_against_the_move_window() {
    assert_eq!(computed_timing(MOVE_START - 1, MOVE_START, 30), "before");
    assert_eq!(computed_timing(MOVE_START, MOVE_START, 30), "during");
    assert_eq!(
        computed_timing(MOVE_START + 30 * 60, MOVE_START, 30),
        "during"
    );
    assert_eq!(
        computed_timing(MOVE_START + 30 * 60 + 1, MOVE_START, 30),
        "after"
    );
    // No window: 60 minutes.
    assert_eq!(
        computed_timing(MOVE_START + 45 * 60, MOVE_START, 0),
        "during"
    );
    assert_eq!(
        computed_timing(MOVE_START + 61 * 60, MOVE_START, 0),
        "after"
    );
}

#[test]
fn prompt_asks_for_rfc3339_and_unknown() {
    assert!(SYSTEM_PROMPT.contains("RFC 3339 UTC, e.g. 2026-11-18T14:20:00Z"));
    assert!(SYSTEM_PROMPT.contains("write unknown rather than guess"));
}

#[test]
fn prompt_searches_up_to_now_not_just_before_the_move() {
    assert!(SYSTEM_PROMPT.contains(
        "published at any time from 24 hours before the move started up to the time now"
    ));
    assert!(SYSTEM_PROMPT.contains("News published after the move is the most important case"));
    assert!(SYSTEM_PROMPT.contains("Search for the most recent coverage first"));
    assert!(!SYSTEM_PROMPT.contains("since 24 hours"));
    assert!(SYSTEM_PROMPT.contains("even when explained is false"));
    assert!(SYSTEM_PROMPT.contains("explained stays false if it does not justify the move"));
    assert!(SYSTEM_PROMPT.contains("An explanation without a source URL does not count"));
}

type Stored = (
    String,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn stored(f: &Fx, pass: i64) -> Stored {
    f.conn
        .query_row(
            "SELECT status, reason, explained, explanation, timing, timing_model FROM labels
             WHERE candidate_id = ?1 AND pass = ?2",
            params![CAND, pass],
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
        .unwrap()
}

#[tokio::test]
async fn a_source_is_stored_even_when_the_reply_says_not_explained() {
    let f = fx().await;
    mount_market(&f).await;
    mount_haiku(
        &f,
        &json!({"explained": false, "explanation": "Related coverage, but it does not justify the move.",
                "source_url": "https://example.com/fed-preview", "source_title": "Fed preview",
                "published_at": "2026-11-18 14:20", "timing": "after", "confidence": 0.3}),
    )
    .await;
    let out = run(&f, DUE + 60, false).await;
    assert_eq!(out.done, 1);
    let r = stored(&f, 1);
    assert_eq!(r.0, "ok");
    assert_eq!(r.2, 0, "the model said not explained");
    #[allow(clippy::type_complexity)]
    let s: (
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = f
        .conn
        .query_row(
            "SELECT source_url, source_title, published_ts, timing, timing_model FROM labels
             WHERE candidate_id = ?1 AND pass = 1",
            params![CAND],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(s.0.as_deref(), Some("https://example.com/fed-preview"));
    assert_eq!(s.1.as_deref(), Some("Fed preview"));
    assert_eq!(s.2, Some(MOVE_START + 20 * 60));
    assert_eq!(s.3.as_deref(), Some("during"));
    assert_eq!(s.4.as_deref(), Some("after"));
}

#[tokio::test]
async fn explained_without_a_source_url_is_not_explained() {
    let f = fx().await;
    mount_market(&f).await;
    mount_haiku(
        &f,
        &json!({"explained": true, "explanation": "Probably the Fed memo.", "source_url": "  ",
                "source_title": null, "published_at": null, "timing": "before", "confidence": 0.7}),
    )
    .await;
    let out = run(&f, DUE + 60, false).await;
    assert_eq!(out.done, 1);
    let r = stored(&f, 1);
    assert_eq!(r.0, "ok");
    assert_eq!(r.1.as_deref(), Some("explained_no_source"));
    assert_eq!(r.2, 0, "no URL: not explained");
    assert_eq!(r.3.as_deref(), Some("Probably the Fed memo."));
    // No publication time: the model's word stands.
    assert_eq!(
        (r.4.as_deref(), r.5.as_deref()),
        (Some("before"), Some("before"))
    );
    // The one pass answered "not explained" without a source: the candidate is never explained (not "before").
    assert_eq!(label_of(&f.conn, CAND).unwrap(), Label::NeverExplained);
    // An `ok` pass explained without a URL cannot exist.
    let bad: i64 = f
        .conn
        .query_row(
            "SELECT COUNT(*) FROM labels WHERE status = 'ok' AND explained = 1
                 AND COALESCE(source_url, '') = ''",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bad, 0);
}

#[tokio::test]
async fn timing_comes_from_published_at_before_during_after() {
    for (published, model, want) in [
        ("2026-11-18T13:00:00Z", "during", "before"),
        ("2026-11-18T16:00:00Z", "before", "after"),
        ("2026-11-18T14:10:00Z", "unknown", "during"),
    ] {
        let f = fx().await;
        mount_market(&f).await;
        mount_haiku(
            &f,
            &json!({"explained": true, "explanation": "x", "source_url": "https://news.example/a",
                    "source_title": "A", "published_at": published, "timing": model, "confidence": 0.9}),
        )
        .await;
        run(&f, DUE + 60, false).await;
        let r = stored(&f, 1);
        assert_eq!(r.2, 1);
        assert_eq!(
            (r.4.as_deref(), r.5.as_deref()),
            (Some(want), Some(model)),
            "{published}"
        );
    }
}
