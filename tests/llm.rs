use std::time::Duration;

use informed_pit::config::Settings;
use informed_pit::db;
use informed_pit::eventlog::EventLog;
use informed_pit::http::Http;
use informed_pit::llm::{web_fetch_tool, web_search_tool, CallOpts, Llm, LlmError, Model};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-ant-test-secret-1234";

struct Fx {
    dir: TempDir,
    conn: Connection,
    http: Http,
    log: EventLog,
    settings: Settings,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    let http = Http::new(EventLog::new(dir.path())).with_backoff_base(Duration::from_millis(1));
    let log = EventLog::new(dir.path());
    let settings = Settings::from_lookup(|k| match k {
        "ANTHROPIC_API_KEY" => Some(KEY.to_string()),
        "PIT_DATA" => Some("/unused".to_string()),
        _ => None,
    });
    Fx {
        dir,
        conn,
        http,
        log,
        settings,
    }
}

fn llm<'a>(f: &'a Fx, server: &MockServer) -> Llm<'a> {
    Llm::new(&f.http, &f.conn, &f.log, &f.settings, &server.uri())
}

fn schema() -> Value {
    json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],
           "additionalProperties":false})
}

fn reply(model: &str, text: &str, stop: &str, i: u64, o: u64) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": model,
        "content": [{"type": "text", "text": text}],
        "stop_reason": stop,
        "usage": {"input_tokens": i, "output_tokens": o}
    })
}

async fn mount(server: &MockServer, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

async fn call(
    l: &Llm<'_>,
    model: Model,
    max_tokens: u32,
) -> Result<(Value, informed_pit::llm::CallMeta), LlmError> {
    l.json_call(
        model,
        "test",
        Some(5),
        "sys prompt",
        "user prompt",
        schema(),
        max_tokens,
    )
    .await
}

fn seed_spend(conn: &Connection, ts: i64, usd: f64) {
    conn.execute(
        "INSERT INTO llm_calls (ts, role, model_requested, cost_usd, status) VALUES (?1, 'seed', 'x', ?2, 'ok')",
        params![ts, usd],
    )
    .unwrap();
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn rows(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM llm_calls WHERE role != 'seed'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

fn log_text(dir: &std::path::Path) -> String {
    let mut out = String::new();
    for e in std::fs::read_dir(dir.join("logs")).unwrap() {
        out += &std::fs::read_to_string(e.unwrap().path()).unwrap();
    }
    out
}

async fn only_request(server: &MockServer) -> wiremock::Request {
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    reqs.into_iter().next().unwrap()
}

#[tokio::test]
async fn haiku_body_has_thinking_disabled_and_schema() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-haiku-5-5", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let (v, meta) = call(&llm(&f, &server), Model::Haiku, 300).await.unwrap();
    assert_eq!(v, json!({"answer":"hi"}));
    assert_eq!(meta.model_used, "claude-haiku-5-5");

    let req = only_request(&server).await;
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["model"], "claude-haiku-5-5");
    assert_eq!(body["max_tokens"], 300);
    // The system prompt is one cached text block (one `cache_control` breakpoint) for both models.
    assert_eq!(
        body["system"],
        json!([{"type":"text","text":"sys prompt","cache_control":{"type":"ephemeral"}}])
    );
    assert_eq!(
        body["messages"],
        json!([{"role":"user","content":"user prompt"}])
    );
    assert_eq!(body["thinking"], json!({"type":"disabled"}));
    assert_eq!(
        body["output_config"],
        json!({"format":{"type":"json_schema","schema":schema()}})
    );
    assert!(body.get("fallbacks").is_none());
    let h = |n: &str| req.headers.get(n).map(|v| v.to_str().unwrap().to_string());
    assert_eq!(h("x-api-key").as_deref(), Some(KEY));
    assert_eq!(h("anthropic-version").as_deref(), Some("2026-10-21"));
    assert!(h("content-type").unwrap().starts_with("application/json"));
    assert!(h("anthropic-beta").is_none());
}

#[tokio::test]
async fn sonnet_body_has_adaptive_medium_and_fallback_header() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-sonnet-5-6", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    call(&llm(&f, &server), Model::Sonnet, 300).await.unwrap();

    let req = only_request(&server).await;
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["model"], "claude-sonnet-5-6");
    assert_eq!(body["thinking"], json!({"type":"adaptive"}));
    assert_eq!(
        body["output_config"],
        json!({"format":{"type":"json_schema","schema":schema()},"effort":"medium"})
    );
    assert_eq!(body["fallbacks"], "default");
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        req.headers.get("anthropic-beta").unwrap().to_str().unwrap(),
        "server-side-fallback-2026-07-01"
    );
    assert_eq!(
        req.headers
            .get("anthropic-version")
            .unwrap()
            .to_str()
            .unwrap(),
        "2026-10-21"
    );
}

#[tokio::test]
async fn sonnet_requests_claude_sonnet_5_6() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-sonnet-5-6", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let (_, meta) = call(&llm(&f, &server), Model::Sonnet, 300).await.unwrap();
    assert_eq!(Model::Sonnet.id(), "claude-sonnet-5-6");
    assert_eq!(meta.model_used, "claude-sonnet-5-6");
    let req = only_request(&server).await;
    let body = body_of(&req);
    assert_eq!(body["model"], "claude-sonnet-5-6");
    assert!(req.headers.get("anthropic-beta").is_some());
    let (requested, used): (String, String) = f
        .conn
        .query_row(
            "SELECT model_requested, model_used FROM llm_calls",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (requested.as_str(), used.as_str()),
        ("claude-sonnet-5-6", "claude-sonnet-5-6")
    );
    // A served Sonnet 5.5 is no longer a known id: priced at Sonnet rates and logged.
    assert!(!log_text(f.dir.path()).contains("llm_unknown_model"));
}

#[tokio::test]
async fn per_call_timeout_is_applied() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(reply(
                    "claude-haiku-5-5",
                    r#"{"answer":"late"}"#,
                    "end_turn",
                    10,
                    5,
                ))
                .set_delay(Duration::from_millis(300)),
        )
        .mount(&server)
        .await;
    let f = fx();
    let opts = CallOpts {
        timeout: Some(Duration::from_millis(50)),
        ..CallOpts::default()
    };
    let err = llm(&f, &server)
        .json_call_with_opts(
            Model::Haiku,
            "test",
            Some(5),
            "sys prompt",
            "user prompt",
            schema(),
            300,
            &opts,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Http(_)), "{err:?}");
    let statuses: Vec<String> = f
        .conn
        .prepare("SELECT status FROM llm_calls ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(statuses, ["http_error"], "one request, not retried");
}

#[tokio::test]
async fn records_cost_from_usage() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply(
            "claude-haiku-5-5",
            r#"{"answer":"hi"}"#,
            "end_turn",
            1_000,
            200,
        ),
    )
    .await;
    let f = fx();
    let (_, meta) = call(&llm(&f, &server), Model::Haiku, 300).await.unwrap();
    assert!((meta.cost_usd - 0.0002).abs() < 1e-9, "{}", meta.cost_usd);

    let row: String = f
        .conn
        .query_row(
            "SELECT json_object('id', id, 'cand', candidate_id, 'role', role, 'req', model_requested,
                    'used', model_used, 'in', input_tokens, 'out', output_tokens, 'cost', cost_usd,
                    'status', status, 'error', error, 'request', request_json, 'response', response_json)
             FROM llm_calls",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let row: Value = serde_json::from_str(&row).unwrap();
    assert_eq!(row["id"], meta.call_id);
    assert_eq!(row["cand"], 5);
    assert_eq!(row["role"], "test");
    assert_eq!(row["req"], "claude-haiku-5-5");
    assert_eq!(row["used"], "claude-haiku-5-5");
    assert_eq!(
        (&row["in"], &row["out"], &row["status"]),
        (&json!(1_000), &json!(200), &json!("ok"))
    );
    assert!(row["error"].is_null());
    assert!((row["cost"].as_f64().unwrap() - 0.0002).abs() < 1e-9);
    assert!(row["request"].as_str().unwrap().contains("user prompt"));
    assert!(row["response"].as_str().unwrap().contains("end_turn"));
    assert!((informed_pit::llm::spend_today(&f.conn) - 0.0002).abs() < 1e-9);
    assert!((informed_pit::llm::spend_run(&f.conn) - 0.0002).abs() < 1e-9);
}

#[tokio::test]
async fn api_key_never_stored_or_logged() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-haiku-5-5", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    call(&llm(&f, &server), Model::Haiku, 300).await.unwrap();
    let stored: String = f
        .conn
        .query_row(
            "SELECT request_json || response_json || COALESCE(error,'') FROM llm_calls",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!stored.contains(KEY));
    assert!(!log_text(f.dir.path()).contains(KEY));
}

#[tokio::test]
async fn refusal_maps_to_error_and_is_logged() {
    let server = MockServer::start().await;
    let mut body = reply("claude-haiku-5-5", "", "refusal", 50, 0);
    body["content"] = json!([]);
    body["stop_details"] = json!({"category": "cyber"});
    mount(&server, body).await;
    let f = fx();
    let err = call(&llm(&f, &server), Model::Haiku, 300)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, LlmError::Refusal { category } if category == "cyber"),
        "{err:?}"
    );
    // Not retried; billed input is still recorded.
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let (status, error, cost): (String, String, f64) = f
        .conn
        .query_row("SELECT status, error, cost_usd FROM llm_calls", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!((status.as_str(), error.as_str()), ("refusal", "cyber"));
    assert!((cost - 50.0 * 0.10 / 1e6).abs() < 1e-12);
}

#[tokio::test]
async fn truncated_maps_to_error() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply(
            "claude-haiku-5-5",
            r#"{"answer":"cut"#,
            "max_tokens",
            10,
            300,
        ),
    )
    .await;
    let f = fx();
    let err = call(&llm(&f, &server), Model::Haiku, 300)
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Truncated), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let status: String = f
        .conn
        .query_row("SELECT status FROM llm_calls", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "truncated");
}

#[tokio::test]
async fn bad_json_retried_once() {
    // First reply is not JSON, second is: success after exactly two calls, both recorded.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply(
            "claude-haiku-5-5",
            "not json",
            "end_turn",
            10,
            5,
        )))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply(
            "claude-haiku-5-5",
            r#"{"answer":"ok"}"#,
            "end_turn",
            10,
            5,
        )))
        .mount(&server)
        .await;
    let f = fx();
    let (v, _) = call(&llm(&f, &server), Model::Haiku, 300).await.unwrap();
    assert_eq!(v, json!({"answer":"ok"}));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    let statuses: Vec<String> = f
        .conn
        .prepare("SELECT status FROM llm_calls ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(statuses, ["bad_json", "ok"]);
}

#[tokio::test]
async fn schema_enforcement_failed_is_retried_once() {
    // A 200 with stop_reason schema_enforcement_failed: its content is discarded (even though it would parse),
    // the call is resent once, and the second reply is used.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply(
            "claude-haiku-5-5",
            r#"{"answer":"junk from the failed attempt"}"#,
            "schema_enforcement_failed",
            10,
            5,
        )))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply(
            "claude-haiku-5-5",
            r#"{"answer":"ok"}"#,
            "end_turn",
            10,
            5,
        )))
        .mount(&server)
        .await;
    let f = fx();
    let (v, _) = call(&llm(&f, &server), Model::Haiku, 300).await.unwrap();
    assert_eq!(v, json!({"answer":"ok"}));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    let rows: Vec<(String, Option<String>)> = f
        .conn
        .prepare("SELECT status, error FROM llm_calls ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [
            (
                "schema_failed".to_string(),
                Some("stop_reason schema_enforcement_failed".to_string())
            ),
            ("ok".to_string(), None),
        ]
    );
    assert!(log_text(f.dir.path()).contains("\"llm_retry\""));
}

#[tokio::test]
async fn schema_enforcement_failed_twice_is_bad_json() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply(
            "claude-haiku-5-5",
            "whatever",
            "schema_enforcement_failed",
            10,
            5,
        ),
    )
    .await;
    let f = fx();
    let err = call(&llm(&f, &server), Model::Haiku, 300)
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::BadJson(_)), "{err:?}");
    assert!(
        err.to_string().contains("schema_enforcement_failed"),
        "{err}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert_eq!(rows(&f.conn), 2);
    let statuses: Vec<String> = f
        .conn
        .prepare("SELECT status FROM llm_calls ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(statuses, ["schema_failed", "schema_failed"]);
}

#[tokio::test]
async fn bad_json_twice_gives_up_after_one_retry() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-haiku-5-5", "still not json", "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let err = call(&llm(&f, &server), Model::Haiku, 300)
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::BadJson(_)), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert_eq!(rows(&f.conn), 2);
}

#[tokio::test]
async fn day_cap_blocks_call_before_http() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-sonnet-5-6", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    seed_spend(&f.conn, now(), 4.99);
    // Sonnet reserve with max_tokens 2000 is about $0.02, which passes $5.
    let err = call(&llm(&f, &server), Model::Sonnet, 2_000)
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::CapHit { scope: "day" }), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert_eq!(rows(&f.conn), 0);
    assert!(log_text(f.dir.path()).contains("llm_cap_hit"));
}

#[tokio::test]
async fn yesterdays_spend_does_not_count_against_the_day_cap() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-haiku-5-5", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let today_start = now() - now().rem_euclid(86_400);
    seed_spend(&f.conn, today_start - 1, 4.99);
    call(&llm(&f, &server), Model::Haiku, 300).await.unwrap();
}

#[tokio::test]
async fn run_cap_counts_only_since_run_start() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-haiku-5-5", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let t = now();
    // $99.99 spent before the run started does not count; the same amount after it does.
    // (The day cap is raised so only the run cap is in play.)
    let settings = Settings::from_lookup(|k| match k {
        "ANTHROPIC_API_KEY" => Some(KEY.to_string()),
        "PIT_DAILY_USD_CAP" => Some("1000".to_string()),
        _ => None,
    });
    let l = Llm::new(&f.http, &f.conn, &f.log, &settings, &server.uri());
    seed_spend(&f.conn, t - 10_000, 99.99);
    f.conn
        .execute(
            "INSERT INTO kv (key, value) VALUES ('run_start_ts', ?1)",
            [(t - 5_000).to_string()],
        )
        .unwrap();
    call(&l, Model::Sonnet, 2_000).await.unwrap();
    seed_spend(&f.conn, t - 1, 99.99);
    let err = call(&l, Model::Sonnet, 2_000).await.unwrap_err();
    assert!(matches!(err, LlmError::CapHit { scope: "run" }), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn thinking_block_skipped_and_fallback_model_priced() {
    // A fallback served the call from Haiku: price at the model that answered, not the one requested.
    let server = MockServer::start().await;
    let mut body = reply(
        "claude-haiku-5-5",
        r#"{"answer":"fb"}"#,
        "end_turn",
        1_000_000,
        0,
    );
    body["content"] = json!([
        {"type": "thinking", "thinking": "hmm", "signature": "s"},
        {"type": "text", "text": r#"{"answer":"fb"}"#}
    ]);
    mount(&server, body).await;
    let f = fx();
    let (v, meta) = call(&llm(&f, &server), Model::Sonnet, 300).await.unwrap();
    assert_eq!(v, json!({"answer":"fb"}));
    assert_eq!(meta.model_used, "claude-haiku-5-5");
    // 1M tokens is above the 100K Haiku tier: $0.50, not Sonnet's $2.
    assert!((meta.cost_usd - 0.50).abs() < 1e-9, "{}", meta.cost_usd);
    let (req_m, used_m): (String, String) = f
        .conn
        .query_row(
            "SELECT model_requested, model_used FROM llm_calls",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (req_m.as_str(), used_m.as_str()),
        ("claude-sonnet-5-6", "claude-haiku-5-5")
    );
}

#[tokio::test]
async fn unknown_model_priced_at_sonnet_and_logged() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply(
            "claude-mystery-1",
            r#"{"answer":"x"}"#,
            "end_turn",
            1_000_000,
            0,
        ),
    )
    .await;
    let f = fx();
    let (_, meta) = call(&llm(&f, &server), Model::Haiku, 300).await.unwrap();
    assert!((meta.cost_usd - 2.0).abs() < 1e-9, "{}", meta.cost_usd);
    assert!(log_text(f.dir.path()).contains("llm_unknown_model"));
}

#[tokio::test]
async fn api_4xx_is_recorded_with_message_and_not_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"type":"error","error":{"type":"invalid_request_error","message":"bad field"}}),
        ))
        .mount(&server)
        .await;
    let f = fx();
    let err = call(&llm(&f, &server), Model::Haiku, 300)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, LlmError::Api { status: 400, message } if message == "bad field"),
        "{err:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let (status, cost): (String, f64) = f
        .conn
        .query_row("SELECT status, cost_usd FROM llm_calls", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((status.as_str(), cost), ("api_error", 0.0));
}

#[tokio::test]
async fn missing_key_fails_before_http() {
    let server = MockServer::start().await;
    let f = fx();
    let settings = Settings::from_lookup(|_| None);
    let l = Llm::new(&f.http, &f.conn, &f.log, &settings, &server.uri());
    let err = call(&l, Model::Haiku, 300).await.unwrap_err();
    assert!(matches!(err, LlmError::MissingKey));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn network_failure_is_not_retried_and_records_the_estimate() {
    // Ruling R24: nothing listens on port 1; the call is sent once and its reservation estimate is recorded
    // as spent (fail closed).
    let f = fx();
    let l = Llm::new(&f.http, &f.conn, &f.log, &f.settings, "http://127.0.0.1:1");
    let err = call(&l, Model::Haiku, 300).await.unwrap_err();
    assert!(matches!(err, LlmError::Http(_)), "{err:?}");
    let (status, cost): (String, f64) = f
        .conn
        .query_row("SELECT status, cost_usd FROM llm_calls", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(status, "http_error");
    // "sys prompt" + "user prompt" = 21 chars / 3.5 = 6 input tokens at $0.10/MTok, 300 output at $0.50/MTok.
    let estimate = (6.0 * 0.10 + 300.0 * 0.50) / 1e6;
    assert!((cost - estimate).abs() < 1e-12, "{cost}");
    let attempts = log_text(f.dir.path())
        .lines()
        .filter(|l| l.contains("\"kind\":\"http\""))
        .count();
    assert_eq!(attempts, 1);
}

// ---- server tools, effort, pause_turn, search metering ----

fn tool_opts(max_uses: u32) -> CallOpts {
    CallOpts {
        tools: vec![web_search_tool(max_uses), web_fetch_tool(3, 20_000)],
        effort: Some("high"),
        search_max_uses: max_uses,
        deadline_ts: None,
        timeout: None,
    }
}

async fn tool_call(
    l: &Llm<'_>,
    model: Model,
    max_tokens: u32,
    opts: &CallOpts,
) -> Result<(Value, informed_pit::llm::CallMeta), LlmError> {
    l.tool_json_call(
        model,
        "test",
        Some(5),
        "sys prompt",
        "user prompt",
        max_tokens,
        opts,
    )
    .await
}

fn body_of(req: &wiremock::Request) -> Value {
    serde_json::from_slice(&req.body).unwrap()
}

#[tokio::test]
async fn tool_call_sends_tools_effort_and_no_format() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-sonnet-5-6", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let (v, _) = tool_call(&llm(&f, &server), Model::Sonnet, 500, &tool_opts(4))
        .await
        .unwrap();
    assert_eq!(v, json!({"answer":"hi"}));

    let req = only_request(&server).await;
    let body = body_of(&req);
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(
        tools[0],
        json!({"type":"web_search_20260209","name":"web_search","max_uses":4})
    );
    assert_eq!(
        tools[1],
        json!({"type":"web_fetch_20260209","name":"web_fetch","max_uses":3,"max_content_tokens":20000})
    );
    assert_eq!(body["output_config"]["effort"], "high");
    assert!(body["output_config"].get("format").is_none());
    assert!(body.get("tool_choice").is_none());
    assert_eq!(body["thinking"], json!({"type":"adaptive"}));
    assert_eq!(body["fallbacks"], "default");
    assert_eq!(
        req.headers.get("anthropic-beta").unwrap().to_str().unwrap(),
        "server-side-fallback-2026-07-01"
    );
}

#[tokio::test]
async fn tool_call_prices_searches_from_usage() {
    let server = MockServer::start().await;
    let mut body = reply(
        "claude-sonnet-5-6",
        r#"{"answer":"hi"}"#,
        "end_turn",
        1_000,
        200,
    );
    body["usage"]["server_tool_use"] = json!({"web_search_requests": 3});
    mount(&server, body).await;
    let f = fx();
    let (_, meta) = tool_call(&llm(&f, &server), Model::Sonnet, 500, &tool_opts(4))
        .await
        .unwrap();
    // 1000 in at $2/MTok + 200 out at $10/MTok, plus 3 searches at $0.01.
    let expected = 0.002 + 0.002 + 0.03;
    assert!((meta.cost_usd - expected).abs() < 1e-9, "{}", meta.cost_usd);
    assert_eq!(meta.search_count, 3);
    let (searches, resume, cost): (i64, i64, f64) = f
        .conn
        .query_row(
            "SELECT search_count, resume_index, cost_usd FROM llm_calls",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((searches, resume), (3, 0));
    assert!((cost - expected).abs() < 1e-9, "{cost}");
}

#[tokio::test]
async fn tool_call_parses_last_text_block() {
    let server = MockServer::start().await;
    let mut body = reply("claude-sonnet-5-6", "unused", "end_turn", 10, 5);
    body["content"] = json!([
        {"type": "text", "text": "Searching..."},
        {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
         "input": {"query": "q"}},
        {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1",
         "content": {"type": "web_search_tool_result_error", "error_code": "max_uses_exceeded"}},
        {"type": "text", "text": r#"{"answer":"final"}"#}
    ]);
    mount(&server, body).await;
    let f = fx();
    let (v, meta) = tool_call(&llm(&f, &server), Model::Sonnet, 500, &tool_opts(4))
        .await
        .unwrap();
    assert_eq!(v, json!({"answer":"final"}));
    // No usage.server_tool_use: nothing billed for searches.
    assert_eq!(meta.search_count, 0);
}

#[tokio::test]
async fn tool_call_joins_cited_text_blocks() {
    let server = MockServer::start().await;
    let mut body = reply("claude-sonnet-5-6", "unused", "end_turn", 10, 5);
    body["content"] = json!([
        {"type": "text", "text": "Searching"},
        {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
         "input": {"query": "q"}},
        {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []},
        {"type": "text", "text": "{\"a\":1,"},
        {"type": "text", "text": "\"b\":2}",
         "citations": [{"type": "web_search_result_location", "url": "https://example.com/x",
                        "title": "X", "encrypted_index": "abc", "cited_text": "b is 2"}]}
    ]);
    mount(&server, body).await;
    let f = fx();
    let (v, _) = tool_call(&llm(&f, &server), Model::Sonnet, 500, &tool_opts(4))
        .await
        .unwrap();
    assert_eq!(v, json!({"a": 1, "b": 2}));
}

#[tokio::test]
async fn tool_call_strips_a_json_fence() {
    let server = MockServer::start().await;
    let mut body = reply("claude-sonnet-5-6", "unused", "end_turn", 10, 5);
    body["content"] = json!([
        {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_fetch",
         "input": {"url": "https://example.com"}},
        {"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_1", "content": {}},
        {"type": "text", "text": "```json
{\"answer\": \"fenced\"}
```"}
    ]);
    mount(&server, body).await;
    let f = fx();
    let (v, _) = tool_call(&llm(&f, &server), Model::Sonnet, 500, &tool_opts(4))
        .await
        .unwrap();
    assert_eq!(v, json!({"answer": "fenced"}));
}

#[tokio::test]
async fn pause_turn_after_the_deadline_is_not_resumed() {
    let server = MockServer::start().await;
    let mut paused = reply("claude-sonnet-5-6", "unused", "pause_turn", 100, 10);
    paused["content"] = json!([
        {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
         "input": {"query": "q"}}
    ]);
    mount(&server, paused).await;
    let f = fx();
    let opts = CallOpts {
        deadline_ts: Some(now() - 1),
        ..tool_opts(4)
    };
    let err = tool_call(&llm(&f, &server), Model::Sonnet, 500, &opts)
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Deadline), "{err:?}");
    assert_eq!(
        err.to_string(),
        "candidate deadline passed before the tool loop finished"
    );
    // The first request is always sent; no resume follows it.
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert_eq!(rows(&f.conn), 1);
}

#[tokio::test]
async fn bad_json_after_the_deadline_is_not_retried() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-sonnet-5-6", "no json here", "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let opts = CallOpts {
        deadline_ts: Some(now() - 1),
        ..tool_opts(4)
    };
    let err = tool_call(&llm(&f, &server), Model::Sonnet, 500, &opts)
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Deadline), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn tool_call_resumes_pause_turn_once() {
    let server = MockServer::start().await;
    let mut paused = reply("claude-sonnet-5-6", "unused", "pause_turn", 100, 10);
    paused["content"] = json!([
        {"type": "text", "text": "Looking."},
        {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
         "input": {"query": "q"}}
    ]);
    paused["usage"]["server_tool_use"] = json!({"web_search_requests": 1});
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(paused.clone()))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let mut done = reply(
        "claude-sonnet-5-6",
        r#"{"answer":"done"}"#,
        "end_turn",
        200,
        20,
    );
    done["usage"]["server_tool_use"] = json!({"web_search_requests": 2});
    mount(&server, done).await;

    let f = fx();
    let (v, meta) = tool_call(&llm(&f, &server), Model::Sonnet, 500, &tool_opts(4))
        .await
        .unwrap();
    assert_eq!(v, json!({"answer":"done"}));

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2);
    let first = body_of(&reqs[0]);
    let second = body_of(&reqs[1]);
    assert_eq!(first["messages"].as_array().unwrap().len(), 1);
    // The resume is the same request plus the assistant's full content; no extra user text.
    let msgs = second["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0], first["messages"][0]);
    assert_eq!(
        msgs[1],
        json!({"role":"assistant","content": paused["content"]})
    );
    assert_eq!(second["tools"], first["tools"]);

    assert_eq!(meta.call_ids.len(), 2);
    assert_eq!(meta.call_id, meta.call_ids[1]);
    assert_eq!(meta.search_count, 3);
    assert_eq!(meta.usage.input_tokens, 300);
    let mut stmt = f
        .conn
        .prepare("SELECT id, resume_index, search_count, status FROM llm_calls ORDER BY id")
        .unwrap();
    let got: Vec<(i64, i64, i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        got,
        vec![
            (meta.call_ids[0], 0, 1, "pause_turn".to_string()),
            (meta.call_ids[1], 1, 2, "ok".to_string()),
        ]
    );
    let total: f64 = f
        .conn
        .query_row("SELECT SUM(cost_usd) FROM llm_calls", [], |r| r.get(0))
        .unwrap();
    assert!((meta.cost_usd - total).abs() < 1e-12);
}

#[tokio::test]
async fn tool_call_gives_up_after_three_resumes() {
    let server = MockServer::start().await;
    let mut paused = reply("claude-sonnet-5-6", "unused", "pause_turn", 10, 5);
    paused["content"] = json!([{"type": "text", "text": "Still looking."}]);
    mount(&server, paused).await;
    let f = fx();
    let err = tool_call(&llm(&f, &server), Model::Sonnet, 500, &tool_opts(4))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::PauseLimit), "{err:?}");
    assert_eq!(
        err.to_string(),
        "server tool loop did not finish after 3 resumes"
    );
    // One original request plus three resumes, each its own row.
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 4);
    let last = body_of(&reqs[3]);
    assert_eq!(last["messages"].as_array().unwrap().len(), 2);
    let idx: Vec<i64> = f
        .conn
        .prepare("SELECT resume_index FROM llm_calls ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(idx, vec![0, 1, 2, 3]);
}

#[tokio::test]
async fn haiku_tool_call_never_sends_effort() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-haiku-5-5", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    tool_call(&llm(&f, &server), Model::Haiku, 500, &tool_opts(2))
        .await
        .unwrap();
    let body = body_of(&only_request(&server).await);
    assert_eq!(body["thinking"], json!({"type":"disabled"}));
    assert!(body.get("output_config").is_none());
    assert_eq!(body["tools"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn reserve_counts_search_max_uses() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-sonnet-5-6", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let settings = Settings::from_lookup(|k| match k {
        "ANTHROPIC_API_KEY" => Some(KEY.to_string()),
        "PIT_DAILY_USD_CAP" => Some("0.05".to_string()),
        _ => None,
    });
    let l = Llm::new(&f.http, &f.conn, &f.log, &settings, &server.uri());
    // Sonnet at max_tokens 2000 reserves about $0.02: alone it fits under $0.05 ...
    tool_call(&l, Model::Sonnet, 2_000, &CallOpts::default())
        .await
        .unwrap();
    // ... but 4 reserved searches ($0.04) on top pass the cap before any request is sent.
    let before = server.received_requests().await.unwrap().len();
    let err = tool_call(&l, Model::Sonnet, 2_000, &tool_opts(4))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::CapHit { scope: "day" }), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), before);
    assert_eq!(rows(&f.conn), 1);
}

#[tokio::test]
async fn reserve_counts_fetch_and_search_result_tokens() {
    let server = MockServer::start().await;
    mount(
        &server,
        reply("claude-sonnet-5-6", r#"{"answer":"hi"}"#, "end_turn", 10, 5),
    )
    .await;
    let f = fx();
    let settings = Settings::from_lookup(|k| match k {
        "ANTHROPIC_API_KEY" => Some(KEY.to_string()),
        "PIT_DAILY_USD_CAP" => Some("0.1".to_string()),
        _ => None,
    });
    let l = Llm::new(&f.http, &f.conn, &f.log, &settings, &server.uri());
    // Control: 2 searches (about $0.02 + 6k result tokens at $2/MTok + $0.005 output) fit under $0.10.
    let search_only = CallOpts {
        tools: vec![web_search_tool(2)],
        effort: None,
        search_max_uses: 2,
        deadline_ts: None,
        timeout: None,
    };
    tool_call(&l, Model::Sonnet, 500, &search_only)
        .await
        .unwrap();
    let before = server.received_requests().await.unwrap().len();
    // Adding a fetch tool (3 x 20k tokens) plus the searches' 6k result tokens is 66k extra input tokens,
    // about $0.13 at $2/MTok: the reservation passes the cap although searches + output alone would not.
    let with_fetch = CallOpts {
        tools: vec![web_search_tool(2), web_fetch_tool(3, 20_000)],
        effort: None,
        search_max_uses: 2,
        deadline_ts: None,
        timeout: None,
    };
    let err = tool_call(&l, Model::Sonnet, 500, &with_fetch)
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::CapHit { scope: "day" }), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), before);
    assert_eq!(rows(&f.conn), 1);
}
