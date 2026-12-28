use std::io::Read;

use informed_pit::db;
use informed_pit::eventlog::EventLog;

const TABLES: [&str; 25] = [
    "dossiers",
    "decisions_llm",
    "maker_orders",
    "universe_runs",
    "markets",
    "snapshots",
    "trades",
    "scores",
    "candidates",
    "candidate_markets",
    "phrases",
    "searches",
    "articles",
    "wayback_checks",
    "llm_calls",
    "haiku_verdicts",
    "quote_checks",
    "sonnet_reviews",
    "paper_trades",
    "settlements",
    "errors",
    "events",
    "kv",
    "policy_decisions",
    "labels",
];

fn table_names(conn: &rusqlite::Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn expected_tables() -> Vec<String> {
    let mut v: Vec<String> = TABLES.iter().map(|s| s.to_string()).collect();
    v.sort();
    v
}

#[test]
fn migrations_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pit.db");
    {
        let conn = db::open(&path).unwrap();
        assert_eq!(table_names(&conn), expected_tables());
        conn.execute("INSERT INTO kv(key, value) VALUES ('k', 'v')", [])
            .unwrap();
    }
    let conn = db::open(&path).unwrap();
    assert_eq!(table_names(&conn), expected_tables());
    let v: String = conn
        .query_row("SELECT value FROM kv WHERE key='k'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, "v", "reopening must not wipe data");
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
    let fk: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk, 1);
    let busy: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap();
    assert_eq!(busy, 5000);
}

#[test]
fn prune_files_keeps_referenced_raw_and_recent_files() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let conn = db::open(&d.join("pit.db")).unwrap();
    let log = EventLog::new(d);
    // "Now" is 2026-03-01 12:00 UTC.
    let now = chrono::NaiveDate::from_ymd_opt(2026, 3, 1)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    let touch = |rel: &str| {
        let p = d.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    };
    touch("raw/2026-02-01/old-unreferenced.gz");
    touch("raw/2026-02-01/old-article.gz");
    touch("raw/2026-02-10/old-only.gz");
    touch("raw/2026-02-23/recent.gz"); // 6 days old: kept
    touch("logs/2026-01-01.jsonl"); // 59 days: deleted
    touch("logs/2026-02-01.jsonl"); // 28 days: kept
    touch("logs/notes.txt");
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts)
         VALUES (1, 'EV', 'yes', 0, 90, 'queued', 0, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO articles (candidate_id, url, raw_path) VALUES (1, 'u', 'raw/2026-02-01/old-article.gz')",
        [],
    )
    .unwrap();

    let p = log.prune_files(&conn, now).unwrap();
    assert_eq!((p.raw_files, p.log_files), (2, 1));
    assert!(!d.join("raw/2026-02-01/old-unreferenced.gz").exists());
    assert!(d.join("raw/2026-02-01/old-article.gz").exists());
    assert!(!d.join("raw/2026-02-10").exists(), "empty day dir removed");
    assert!(d.join("raw/2026-02-23/recent.gz").exists());
    assert!(!d.join("logs/2026-01-01.jsonl").exists());
    assert!(d.join("logs/2026-02-01.jsonl").exists());
    assert!(d.join("logs/notes.txt").exists());
}

#[test]
fn prune_files_keeps_dossier_and_decision_raw_files() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let conn = db::open(&d.join("pit.db")).unwrap();
    let log = EventLog::new(d);
    // "Now" is 2026-03-01 12:00 UTC; every raw file below is from 2026-02-01 (28 days old).
    let now = chrono::NaiveDate::from_ymd_opt(2026, 3, 1)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    let touch = |rel: &str| {
        let p = d.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    };
    touch("raw/2026-02-01/old-unreferenced.gz");
    touch("raw/2026-02-01/old-dossier.gz");
    touch("raw/2026-02-01/old-decision.gz");
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts)
         VALUES (1, 'EV', 'yes', 0, 90, 'queued', 0, 0)",
        [],
    )
    .unwrap();
    // Referenced only by a dossiers row.
    conn.execute(
        "INSERT INTO dossiers (candidate_id, ts, already_explained, catalyst_before_close, public_expectation,
                               market_type, raw_path)
         VALUES (1, 0, 0, 0, 'silent', 'other', 'raw/2026-02-01/old-dossier.gz')",
        [],
    )
    .unwrap();
    // Referenced only by a decisions_llm row.
    conn.execute(
        "INSERT INTO decisions_llm (candidate_id, policy, ts, decision, raw_path)
         VALUES (1, 'Q1', 0, 'no_buy', 'raw/2026-02-01/old-decision.gz')",
        [],
    )
    .unwrap();

    let p = log.prune_files(&conn, now).unwrap();
    assert_eq!((p.raw_files, p.log_files), (1, 0));
    assert!(!d.join("raw/2026-02-01/old-unreferenced.gz").exists());
    assert!(d.join("raw/2026-02-01/old-dossier.gz").exists());
    assert!(d.join("raw/2026-02-01/old-decision.gz").exists());
}

#[test]
fn scores_ts_index_and_articles_via_exist() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    let idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'scores_ts' AND tbl_name = 'scores'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx, 1);
    let plan: String = conn
        .query_row(
            "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM scores WHERE ts >= 0",
            [],
            |r| r.get(3),
        )
        .unwrap();
    assert!(plan.contains("scores_ts"), "{plan}");
    // `via` takes rss or newsapi only.
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts)
         VALUES (1, 'EV', 'yes', 0, 90, 'queued', 0, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO articles (candidate_id, url, via) VALUES (1, 'u1', 'newsapi')",
        [],
    )
    .unwrap();
    assert!(conn
        .execute(
            "INSERT INTO articles (candidate_id, url, via) VALUES (1, 'u2', 'bing')",
            [],
        )
        .is_err());
}

#[test]
fn with_tx_rolls_back_on_error() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    let res: anyhow::Result<()> = db::with_tx(&conn, |tx| {
        tx.execute("INSERT INTO kv(key, value) VALUES ('a', '1')", [])?;
        anyhow::bail!("boom")
    });
    assert!(res.is_err());
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM kv WHERE key = 'a'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);

    // and it commits on success, returning the closure's value
    let got = db::with_tx(&conn, |tx| {
        tx.execute("INSERT INTO kv(key, value) VALUES ('a', '1')", [])?;
        Ok(42)
    })
    .unwrap();
    assert_eq!(got, 42);
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM kv WHERE key = 'a'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn candidate_status_check_rejects_unknown_values() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    let ins = |status: &str| {
        conn.execute(
            "INSERT INTO candidates(event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts) \
             VALUES ('EV', 'up', 0, 90.0, ?1, 0, 0)",
            [status],
        )
    };
    for ok in ["queued", "investigating", "decided", "stale", "failed"] {
        conn.execute("DELETE FROM candidates", []).unwrap();
        ins(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    assert!(ins("bogus").is_err());
    for retired in [
        "explained",
        "unexplained",
        "bought",
        "no_buy",
        "cap_skipped",
    ] {
        assert!(ins(retired).is_err(), "{retired} must be rejected");
    }
}

#[test]
fn eventlog_appends_jsonl() {
    let dir = tempfile::tempdir().unwrap();
    let log = EventLog::new(dir.path());
    log.log("one", None, serde_json::json!({"a": 1}));
    log.log("two", Some(7), serde_json::json!({"b": "x"}));
    let logs = dir.path().join("logs");
    let files: Vec<_> = std::fs::read_dir(&logs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    assert!(files[0].extension().unwrap() == "jsonl");
    let text = std::fs::read_to_string(&files[0]).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    let vals: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for v in &vals {
        assert!(v["kind"].is_string());
        assert!(v["ts"].as_i64().unwrap() > 1_700_000_000);
    }
    assert_eq!(vals[0]["kind"], "one");
    assert!(vals[0]["candidate_id"].is_null());
    assert_eq!(vals[1]["candidate_id"], 7);
    assert_eq!(vals[1]["payload"]["b"], "x");
}

#[test]
fn store_raw_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let log = EventLog::new(dir.path());
    let body = b"<rss>hello \xff\x00 world</rss>".repeat(50);
    let rel = log.store_raw("rss/google news?", &body);
    assert!(rel.starts_with("raw/") && rel.ends_with(".gz"), "{rel}");
    assert!(
        !rel.contains('\\') && !rel.contains('?') && rel.matches('/').count() == 2,
        "{rel}"
    );
    let f = std::fs::File::open(dir.path().join(&rel)).unwrap();
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(f)
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(out, body);
    // two stores never collide
    assert_ne!(rel, log.store_raw("rss/google news?", &body));
}

#[test]
fn v14_schema_has_policy_tables_and_generation_2() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    let tables = table_names(&conn);
    for t in ["policy_decisions", "labels"] {
        assert!(tables.contains(&t.to_string()), "missing table {t}");
    }
    let has_column = |table: &str, col: &str| -> bool {
        let mut stmt = conn
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        names.iter().any(|n| n == col)
    };
    assert!(has_column("paper_trades", "policy"));
    assert!(has_column("candidates", "series_tag"));
    assert!(has_column("candidates", "features_json"));
    assert!(has_column("sonnet_reviews", "kind"));
    assert!(has_column("llm_calls", "search_count"));
    assert!(has_column("llm_calls", "resume_index"));
    assert!(has_column("labels", "timing_model"));
    let idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'paper_trades_one_open_per_event'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx, 0);
}

fn has_column(conn: &rusqlite::Connection, table: &str, col: &str) -> bool {
    let mut stmt = conn
        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .unwrap();
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    names.iter().any(|n| n == col)
}

fn user_version(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

fn schema_generation(conn: &rusqlite::Connection) -> String {
    conn.query_row(
        "SELECT value FROM kv WHERE key = 'schema_generation'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

fn one_candidate(conn: &rusqlite::Connection) {
    conn.execute(
        "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts)
         VALUES (1, 'EV', 'yes', 0, 90, 'queued', 0, 0)",
        [],
    )
    .unwrap();
}

#[test]
fn v17_schema_has_generation_3_tables() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    let tables = table_names(&conn);
    for t in ["dossiers", "decisions_llm", "maker_orders"] {
        assert!(tables.contains(&t.to_string()), "missing table {t}");
    }
    assert!(has_column(&conn, "paper_trades", "fill_kind"));
    assert!(has_column(&conn, "paper_trades", "maker_order_id"));
    for col in ["probability", "sampled", "llm_decision_id"] {
        assert!(has_column(&conn, "policy_decisions", col), "{col}");
    }
    assert!(!has_column(&conn, "policy_decisions", "review_id"));
    assert_eq!(user_version(&conn), 17);
    assert_eq!(schema_generation(&conn), "3");
    let unique: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_index_list('policy_decisions')
             WHERE name = 'policy_decisions_candidate_policy' AND \"unique\" = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unique, 1, "the v15 unique index comes back with the table");
    // fill_kind defaults to taker and takes only the two kinds.
    one_candidate(&conn);
    conn.execute(
        "INSERT INTO paper_trades (candidate_id, policy, event_ticker, ticker, side, contracts, cost_c, fee_c,
                                   avg_price_c, levels_json, close_ts, opened_ts)
         VALUES (1, 'Q0', 'EV', 'EV-M', 'yes', 5, 300, 0, 60, '[]', 10, 1)",
        [],
    )
    .unwrap();
    let kind: String = conn
        .query_row("SELECT fill_kind FROM paper_trades", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kind, "taker");
    assert!(conn
        .execute("UPDATE paper_trades SET fill_kind = 'bogus'", [])
        .is_err());
}

#[test]
fn refuses_a_run_2_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pit.db");
    {
        let conn = db::open(&path).unwrap();
        one_candidate(&conn);
        conn.execute_batch("PRAGMA user_version = 16;").unwrap();
    }
    let err = db::open(&path).unwrap_err();
    assert!(err.to_string().contains("run-2 database"), "{err}");
    assert!(!err.to_string().contains("run-1 database"), "{err}");
}

#[test]
fn empty_v16_database_migrates_to_v17() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pit.db");
    {
        let conn = db::open(&path).unwrap();
        // Turn it back into a v16 database with no candidates (undo what v17 added), so the v17 migration
        // runs again on reopen as it would on a real empty generation-2 database.
        conn.execute_batch(
            "DROP TABLE dossiers; DROP TABLE decisions_llm; DROP TABLE maker_orders;
             ALTER TABLE paper_trades DROP COLUMN fill_kind;
             ALTER TABLE paper_trades DROP COLUMN maker_order_id;
             UPDATE kv SET value = '2' WHERE key = 'schema_generation';
             PRAGMA user_version = 16;",
        )
        .unwrap();
        assert_eq!(user_version(&conn), 16);
    }
    let conn = db::open(&path).unwrap();
    assert_eq!(user_version(&conn), 17);
    assert_eq!(schema_generation(&conn), "3");
    assert!(table_names(&conn).contains(&"maker_orders".to_string()));
}

#[test]
fn policy_check_accepts_q_and_rejects_p() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    one_candidate(&conn);
    let ins = |policy: &str| {
        conn.execute(
            "INSERT INTO policy_decisions (candidate_id, policy, ts, decision) VALUES (1, ?1, 0, 'no_buy')",
            [policy],
        )
    };
    for ok in ["Q0", "Q1", "Q2"] {
        ins(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    for bad in ["P0", "P1", "P3", "Q3"] {
        assert!(ins(bad).is_err(), "{bad} must be rejected");
    }
    assert!(
        ins("Q1").is_err(),
        "one row per candidate and policy (unique index)"
    );
    // decisions_llm takes Q1/Q2 and the three decisions; maker_orders takes the three policies.
    conn.execute(
        "INSERT INTO decisions_llm (candidate_id, policy, ts, decision) VALUES (1, 'Q1', 0, 'bad_output')",
        [],
    )
    .unwrap();
    assert!(conn
        .execute(
            "INSERT INTO decisions_llm (candidate_id, policy, ts, decision) VALUES (1, 'Q0', 0, 'buy')",
            [],
        )
        .is_err());
    conn.execute(
        "INSERT INTO maker_orders (candidate_id, policy, event_ticker, ticker, series_ticker, side, limit_c, size,
                                   placed_ts, expires_ts, close_ts, last_checked_ts)
         VALUES (1, 'Q0', 'EV', 'EV-M', 'EV', 'no', 42, 10, 0, 14400, 99999, 0)",
        [],
    )
    .unwrap();
    let (status, filled, last_trade_id): (String, i64, i64) = conn
        .query_row(
            "SELECT status, filled, last_trade_id FROM maker_orders",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((status.as_str(), filled, last_trade_id), ("pending", 0, 0));
}

#[test]
fn refuses_a_run_1_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pit.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE candidates (id INTEGER PRIMARY KEY, event_ticker TEXT);
             INSERT INTO candidates(event_ticker) VALUES ('EV');
             PRAGMA user_version = 13;",
        )
        .unwrap();
    }
    let err = db::open(&path).unwrap_err();
    assert!(err.to_string().contains("run-1 database"), "{err}");
}

#[test]
fn backup_writes_file_and_keeps_seven() {
    // 2026-11-18 14:00 UTC.
    const NOW: i64 = 1_795_010_400;
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    conn.execute("INSERT INTO kv (key, value) VALUES ('probe', 'kept')", [])
        .unwrap();
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    for day in 10..=17 {
        std::fs::write(backups.join(format!("pit-2026-11-{day}.db")), b"old").unwrap();
    }
    std::fs::write(backups.join("notes.txt"), b"not a backup").unwrap();

    let path = db::backup(&conn, dir.path(), NOW).unwrap();
    assert_eq!(path, backups.join("pit-2026-11-18.db"));
    let copy = db::open(&path).unwrap();
    let probe: String = copy
        .query_row("SELECT value FROM kv WHERE key = 'probe'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(probe, "kept", "a consistent copy of the live database");
    drop(copy);

    let names = |dir: &std::path::Path| {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("pit-") && n.ends_with(".db"))
            .collect();
        v.sort();
        v
    };
    let kept = names(&backups);
    assert_eq!(kept.len(), 7);
    let all = std::fs::read_dir(&backups).unwrap().count();
    assert_eq!(
        all, 8,
        "seven backups and notes.txt: no -wal/-shm/.tmp left"
    );
    assert_eq!(kept[0], "pit-2026-11-12.db", "the oldest two went");
    assert_eq!(kept[6], "pit-2026-11-18.db", "the newest stays");
    assert!(backups.join("notes.txt").exists(), "other files untouched");

    // The same day again overwrites that day's file.
    conn.execute("UPDATE kv SET value = 'again' WHERE key = 'probe'", [])
        .unwrap();
    let again = db::backup(&conn, dir.path(), NOW + 60).unwrap();
    assert_eq!(again, path);
    assert_eq!(names(&backups).len(), 7);
    let copy = db::open(&again).unwrap();
    let probe: String = copy
        .query_row("SELECT value FROM kv WHERE key = 'probe'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(probe, "again");
}
