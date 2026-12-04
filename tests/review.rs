//! v2 Sonnet reviews (bars-only and search) beside the run-1 prompt.

use std::time::Duration;

use informed_pit::config::Settings;
use informed_pit::db;
use informed_pit::eventlog::EventLog;
use informed_pit::features::OrderFlow;
use informed_pit::http::Http;
use informed_pit::kalshi::Side;
use informed_pit::llm::Llm;
use informed_pit::policy::{decide, limit_c, Policy, Reason, ReviewKind, PROB_MARGIN};
use informed_pit::review::{
    buy_threshold, outcome_v2, review_v2, user_prompt_v2, ReviewBar, ReviewInputV2, ReviewMarket,
    SonnetReviewV2, BASE_RATES, MAX_RULES_CHARS, SYSTEM_PROMPT_V2_BARS, SYSTEM_PROMPT_V2_SEARCH,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MOVE_START: i64 = 1_764_806_400; // 2025-12-04T00:00:00Z
const NOW: i64 = MOVE_START + 360;

struct Fx {
    _dir: TempDir,
    conn: Connection,
    http: Http,
    log: EventLog,
    settings: Settings,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts) \
         VALUES (1, 'EV', 'yes', ?1, 90, 'investigating', ?1, ?1)",
        [MOVE_START],
    )
    .unwrap();
    let http = Http::new(EventLog::new(dir.path())).with_backoff_base(Duration::from_millis(1));
    let log = EventLog::new(dir.path());
    let settings = Settings::from_lookup(|k| match k {
        "ANTHROPIC_API_KEY" => Some("sk-ant-test-secret-1234".to_string()),
        "PIT_DATA" => Some("/unused".to_string()),
        _ => None,
    });
    Fx {
        _dir: dir,
        conn,
        http,
        log,
        settings,
    }
}

fn llm<'a>(f: &'a Fx, server: &MockServer) -> Llm<'a> {
    Llm::new(&f.http, &f.conn, &f.log, &f.settings, &server.uri())
}

fn input() -> ReviewInputV2 {
    ReviewInputV2 {
        direction: Side::Yes,
        move_start_ts: MOVE_START,
        now: NOW,
        markets: vec![ReviewMarket {
            ticker: "M-1".into(),
            title: "Will X announce Y?".into(),
            subtitle: "s".into(),
            rules: "r".repeat(MAX_RULES_CHARS + 50),
            from_c: 40,
            to_c: 62,
            window_min: 30,
            current_mid_c: Some(61.5),
        }],
        bars_ticker: "M-1".into(),
        bars: vec![ReviewBar {
            ts: MOVE_START,
            minute: 0,
            mid_c: 41,
            volume: 300,
            taker_yes: 250,
            taker_no: 50,
        }],
        flow: OrderFlow {
            max_print: 450,
            n_prints: 12,
            top_share: 0.4,
        },
        series_tag: "politics_people".into(),
    }
}

fn answer() -> Value {
    json!({
        "explained_by_public_info": false,
        "explaining_sources": [],
        "other_sources": [
            {"url": "https://a.example/1", "title": "One", "published_at": "2025-12-03T20:00:00Z",
             "timing": "before"},
            {"url": "https://b.example/2", "title": "Two"}
        ],
        "decision": "buy",
        "side": "yes",
        "ticker": "M-1",
        "probability": 0.8,
        "reason": "Nothing public explains it."
    })
}

fn reply(text: &str, searches: u64) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1000, "output_tokens": 200,
                  "server_tool_use": {"web_search_requests": searches}}
    })
}

async fn mount(server: &MockServer, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

async fn only_body(server: &MockServer) -> Value {
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    serde_json::from_slice(&reqs[0].body).unwrap()
}

#[test]
fn v2_search_prompt_mentions_last_24_hours_and_timing() {
    let s = SYSTEM_PROMPT_V2_SEARCH;
    for needle in [
        "last 24 hours",
        "plain words",
        "before",
        "during",
        "after",
        "URL",
        "probability",
        "noise",
        "public tracker",
        "<investigation>",
        "JSON object only",
    ] {
        assert!(s.contains(needle), "search prompt lacks {needle:?}");
    }
    let b = SYSTEM_PROMPT_V2_BARS;
    for needle in [
        "probability",
        "<investigation>",
        "JSON object only",
        "noise",
    ] {
        assert!(b.contains(needle), "bars prompt lacks {needle:?}");
    }
    assert!(!b.contains("last 24 hours"));
    assert!(!b.contains("web_search"));
    // Shared rules, identical in both prompts; no hard-coded threshold numbers.
    for rule in [
        "\"during\" = from the move start to the move end",
        "can explain it only if it reports something that happened before or during the move",
        "needs no insider; weigh that in your probability, but do not report it as a public explanation",
        "buy_threshold.min_probability",
    ] {
        assert!(s.contains(rule) && b.contains(rule), "{rule:?}");
    }
    for p in [s, b] {
        assert!(!p.contains("0.08") && !p.contains("3 c over"));
    }
}

#[test]
fn v2_user_prompt_states_buy_threshold_from_policy_constants() {
    // YES move, current YES mid 61.5: limit = ceil(61.5) + 3 = 65, threshold 0.65 + 0.05.
    let limit = limit_c(61.5);
    let expected = limit as f64 / 100.0 + PROB_MARGIN;
    assert_eq!(limit, 65);
    let (l, p) = buy_threshold(Side::Yes, Some(61.5)).unwrap();
    assert_eq!(l, limit);
    assert!(
        (p - expected).abs() < 1e-9 && (p - 0.70).abs() < 1e-9,
        "{p}"
    );
    let text = user_prompt_v2(&input());
    assert!(
        text.contains(
            "To buy, your probability must be at least 0.70: the limit price 65 c plus 5 points."
        ),
        "{text}"
    );
    let doc = doc_of(&text);
    assert_eq!(doc["buy_threshold"]["limit_price_c"], 65);
    assert!((doc["buy_threshold"]["min_probability"].as_f64().unwrap() - expected).abs() < 1e-9);
    // NO move: the side mid is 100 - 61.5 = 38.5 -> limit 42.
    assert_eq!(
        buy_threshold(Side::No, Some(61.5)).unwrap().0,
        limit_c(38.5)
    );
    // No current mid: no object, the text says unknown.
    let mut i = input();
    i.markets[0].current_mid_c = None;
    let text = user_prompt_v2(&i);
    assert!(text.contains("The buy threshold is unknown"));
    assert!(doc_of(&text).get("buy_threshold").is_none());
}

fn doc_of(p: &str) -> Value {
    let start = p
        .find(
            "<investigation>
",
        )
        .unwrap()
        + "<investigation>
"
        .len();
    let end = p
        .rfind(
            "
</investigation>",
        )
        .unwrap();
    serde_json::from_str(&p[start..end]).unwrap()
}

#[test]
fn v2_user_prompt_carries_base_rates_flow_and_tag() {
    assert!(BASE_RATES.len() <= 1_200, "{}", BASE_RATES.len());
    let p = user_prompt_v2(&input());
    assert!(p.contains("Allowed tickers: M-1"));
    assert!(p.contains(&"r".repeat(MAX_RULES_CHARS)));
    assert!(!p.contains(&"r".repeat(MAX_RULES_CHARS + 1)));
    let start = p.find("<investigation>\n").unwrap() + "<investigation>\n".len();
    let end = p.rfind("\n</investigation>").unwrap();
    let doc: Value = serde_json::from_str(&p[start..end]).unwrap();
    assert_eq!(doc["run_1_base_rates"], BASE_RATES);
    assert_eq!(doc["order_flow"]["max_print"], 450);
    assert_eq!(doc["order_flow"]["n_prints"], 12);
    assert_eq!(doc["series_tag"], "politics_people");
    assert_eq!(doc["move"]["direction"], "yes");
    assert_eq!(doc["move"]["move_start_ts"], MOVE_START);
    assert_eq!(doc["move"]["move_start_utc"], "2025-12-04T00:00:00Z");
    assert_eq!(doc["move"]["now_ts"], NOW);
    assert_eq!(doc["move"]["now_utc"], "2025-12-04T00:06:00Z");
    assert_eq!(doc["move"]["move_end_ts"], MOVE_START + 30 * 60);
    assert_eq!(doc["move"]["move_end_utc"], "2025-12-04T00:30:00Z");
    assert_eq!(doc["minute_bars"]["ticker"], "M-1");
    assert_eq!(doc["minute_bars"]["bars"][0]["taker_yes"], 250);
}

#[tokio::test]
async fn v2_bars_call_sends_schema_and_effort_high() {
    let server = MockServer::start().await;
    mount(&server, reply(&answer().to_string(), 0)).await;
    let f = fx();
    review_v2(&llm(&f, &server), &f.conn, 1, ReviewKind::BarsV2, &input())
        .await
        .unwrap();
    let body = only_body(&server).await;
    assert_eq!(body["output_config"]["effort"], "high");
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert!(body["output_config"]["format"]["schema"]["properties"]["probability"].is_object());
    assert!(body.get("tools").is_none());
    assert_eq!(body["system"], SYSTEM_PROMPT_V2_BARS);
}

#[tokio::test]
async fn v2_search_call_sends_two_tools_no_format() {
    let server = MockServer::start().await;
    mount(&server, reply(&answer().to_string(), 1)).await;
    let f = fx();
    review_v2(&llm(&f, &server), &f.conn, 1, ReviewKind::Search, &input())
        .await
        .unwrap();
    let body = only_body(&server).await;
    assert_eq!(body["output_config"]["effort"], "high");
    assert!(body["output_config"].get("format").is_none());
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "web_search");
    assert_eq!(tools[0]["max_uses"], 4);
    assert_eq!(tools[1]["name"], "web_fetch");
    assert_eq!(tools[1]["max_uses"], 4);
    assert_eq!(tools[1]["max_content_tokens"], 20_000);
    assert_eq!(body["max_tokens"], 16_000);
    assert_eq!(body["system"], SYSTEM_PROMPT_V2_SEARCH);
}

#[tokio::test]
async fn review_v2_rejects_bars_v1_kind() {
    let server = MockServer::start().await;
    let f = fx();
    assert!(
        review_v2(&llm(&f, &server), &f.conn, 1, ReviewKind::BarsV1, &input())
            .await
            .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[test]
fn outcome_v2_rejects_probability_out_of_range() {
    let members = vec!["M-1".to_string()];
    let mut r: SonnetReviewV2 = serde_json::from_value(answer()).unwrap();
    let ok = outcome_v2(&r, Side::Yes, &members);
    assert_eq!(ok.probability, Some(0.8));
    assert!(ok.decision_buy && ok.side_matches && ok.ticker_ok && !ok.explained);
    assert!(!ok.hallucination);
    r.probability = 1.3;
    let bad = outcome_v2(&r, Side::Yes, &members);
    assert_eq!(bad.probability, None);
    assert_eq!(
        decide(Policy::P3, Ok(()), Some(&bad), 60),
        Err(Reason::BadOutput)
    );
    r.probability = -0.1;
    assert_eq!(outcome_v2(&r, Side::Yes, &members).probability, None);
    r.probability = 0.8;
    r.ticker = Some("X-9".into());
    assert!(!outcome_v2(&r, Side::No, &members).ticker_ok);
    assert!(!outcome_v2(&r, Side::No, &members).side_matches);
}

#[tokio::test]
async fn review_v2_stores_sources_and_search_count() {
    let server = MockServer::start().await;
    // Prose before the JSON in an earlier text block is fine: the text blocks are joined and the outermost
    // object is parsed.
    let mut body = reply(&answer().to_string(), 2);
    body["content"] = json!([
        {"type": "text", "text": "Let me search."},
        {"type": "text", "text": answer().to_string()}
    ]);
    mount(&server, body).await;
    let f = fx();
    let (id, r) = review_v2(&llm(&f, &server), &f.conn, 1, ReviewKind::Search, &input())
        .await
        .unwrap();
    assert_eq!(r.other_sources.len(), 2);
    assert_eq!(r.other_sources[1].published_at, None);
    assert_eq!(r.other_sources[0].timing.as_deref(), Some("before"));
    let row: (
        String,
        f64,
        String,
        i64,
        String,
        String,
        Option<String>,
        bool,
        i64,
        String,
    ) = f
        .conn
        .query_row(
            "SELECT kind, probability, sources_json, searches_used, decision, side, ticker,
                    explained_by_public_info, llm_call_id, detail_json
             FROM sonnet_reviews WHERE id = ?1",
            [id],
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
                    r.get(8)?,
                    r.get(9)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0, "search");
    assert!((row.1 - 0.8).abs() < 1e-9);
    let sources: Value = serde_json::from_str(&row.2).unwrap();
    assert_eq!(sources["explaining"].as_array().unwrap().len(), 0);
    assert_eq!(sources["other"][0]["url"], "https://a.example/1");
    assert_eq!(row.3, 2, "searches_used");
    assert_eq!((row.4.as_str(), row.5.as_str()), ("buy", "yes"));
    assert_eq!(row.6.as_deref(), Some("M-1"));
    assert!(!row.7);
    let call_id: i64 = f
        .conn
        .query_row("SELECT MAX(id) FROM llm_calls", [], |r| r.get(0))
        .unwrap();
    assert_eq!(row.8, call_id);
    let detail: Value = serde_json::from_str(&row.9).unwrap();
    assert_eq!(detail, answer());
}

#[test]
fn outcome_v2_explained_needs_a_source_url() {
    let members = vec!["M-1".to_string()];
    let mut r: SonnetReviewV2 = serde_json::from_value(answer()).unwrap();
    r.decision = "no_buy".into();
    r.explained_by_public_info = true;
    // Explained with a URL-bearing explaining source: explained, probability kept.
    r.explaining_sources =
        vec![
            serde_json::from_value(json!({"url": "https://news.example/a", "title": "A"})).unwrap(),
        ];
    let with_url = outcome_v2(&r, Side::Yes, &members);
    assert!(with_url.explained);
    assert_eq!(with_url.probability, Some(0.8));

    // Explained but the only explaining source has no URL: not explained, and malformed (bad_output).
    r.decision = "buy".into();
    r.explaining_sources = vec![serde_json::from_value(json!({"title": "No link"})).unwrap()];
    let no_url = outcome_v2(&r, Side::Yes, &members);
    assert!(!no_url.explained);
    assert_eq!(no_url.probability, None);
    assert_eq!(
        decide(Policy::P3, Ok(()), Some(&no_url), 60),
        Err(Reason::BadOutput)
    );
    // No explaining source at all: the same.
    r.explaining_sources.clear();
    let none = outcome_v2(&r, Side::Yes, &members);
    assert!(!none.explained);
    assert_eq!(
        decide(Policy::P3, Ok(()), Some(&none), 60),
        Err(Reason::BadOutput)
    );
}

#[test]
fn a_source_without_url_or_title_does_not_drop_the_review() {
    let mut a = answer();
    a["other_sources"] = json!([{"published_at": null}, {"url": "https://c.example/3"}]);
    let r: SonnetReviewV2 = serde_json::from_value(a).unwrap();
    assert_eq!(r.other_sources[0].url, "");
    assert_eq!(r.other_sources[0].title, "");
    assert_eq!(r.other_sources[1].url, "https://c.example/3");
    // A missing decision still rejects the reply.
    let mut b = answer();
    b.as_object_mut().unwrap().remove("decision");
    assert!(serde_json::from_value::<SonnetReviewV2>(b).is_err());
}
