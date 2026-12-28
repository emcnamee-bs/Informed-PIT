//! SQLite storage: connection setup, versioned idempotent migrations, and a rollback-on-error transaction helper.
//!
//! All timestamps are UTC unix seconds (INTEGER). JSON blobs are TEXT. Prices are cents as REAL (Kalshi quotes
//! can be sub-cent). The schema version lives in `PRAGMA user_version`: `MIGRATIONS[i]` brings the database
//! from version `i` to `i + 1`. Later tasks append a new entry; never edit an applied one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, Transaction, TransactionBehavior};

/// Allowed values of `candidates.status`.
pub const CANDIDATE_STATUSES: [&str; 5] = ["queued", "investigating", "decided", "stale", "failed"];

const MIGRATIONS: &[&str] = &[
    SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6, SCHEMA_V7, SCHEMA_V8,
    SCHEMA_V9, SCHEMA_V10, SCHEMA_V11, SCHEMA_V12, SCHEMA_V13, SCHEMA_V14, SCHEMA_V15, SCHEMA_V16,
    SCHEMA_V17,
];

/// The schema version that starts generation 2 (four policies, labels); older databases are run-1 databases.
pub const GENERATION_2_FIRST_VERSION: usize = 14;
/// The schema version that starts generation 3 (three policies Q0..Q2, dossiers, maker orders); databases
/// between the two are run-2 databases.
pub const GENERATION_3_FIRST_VERSION: usize = 17;

/// v17: schema generation 3. Only ever applied to an empty generation-2 database or a fresh one ([`migrate`]
/// refuses a run-2 database that holds candidates). New: `dossiers` (the Haiku research call, one per
/// candidate), `decisions_llm` (the Q1/Q2 decision replies, `bad_output` kept with the raw reply) and
/// `maker_orders` (resting-order simulation resolved from the trade tape; `last_trade_id` is the tape cursor,
/// `close_ts` and `series_ticker` save a market lookup per minute, `event_ticker` serves the exposure count).
/// `paper_trades` gets `fill_kind` (maker or taker) and `maker_order_id`. `policy_decisions` is recreated (as v14
/// did) with the Q0..Q2 CHECK, `llm_decision_id` in place of `review_id`, `probability` and `sampled`; the v15
/// unique index comes back with it. `sonnet_reviews` stays but is never written.
const SCHEMA_V17: &str = "
CREATE TABLE dossiers (
    id                    INTEGER PRIMARY KEY,
    candidate_id          INTEGER NOT NULL UNIQUE REFERENCES candidates(id),
    llm_call_id           INTEGER,
    ts                    INTEGER NOT NULL,
    already_explained     INTEGER NOT NULL,
    catalyst_before_close INTEGER NOT NULL,
    catalyst_json         TEXT,
    public_expectation    TEXT NOT NULL
                          CHECK (public_expectation IN ('favours_move','against_move','silent')),
    expectation_basis     TEXT,
    market_type           TEXT NOT NULL
                          CHECK (market_type IN ('data_feed','scheduled_decision','discretionary_event','other')),
    summary               TEXT,
    sources_json          TEXT,
    searches_used         INTEGER NOT NULL DEFAULT 0,
    raw_path              TEXT,
    sampled               INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE decisions_llm (
    id            INTEGER PRIMARY KEY,
    candidate_id  INTEGER NOT NULL REFERENCES candidates(id),
    policy        TEXT NOT NULL CHECK (policy IN ('Q1','Q2')),
    llm_call_id   INTEGER,
    ts            INTEGER NOT NULL,
    decision      TEXT NOT NULL CHECK (decision IN ('buy','no_buy','bad_output')),
    probability   REAL,
    catalyst_used INTEGER,
    reason        TEXT,
    raw_path      TEXT,
    UNIQUE(candidate_id, policy)
);

CREATE TABLE maker_orders (
    id              INTEGER PRIMARY KEY,
    candidate_id    INTEGER NOT NULL REFERENCES candidates(id),
    policy          TEXT NOT NULL CHECK (policy IN ('Q0','Q1','Q2')),
    event_ticker    TEXT NOT NULL,
    ticker          TEXT NOT NULL,
    series_ticker   TEXT NOT NULL,
    side            TEXT NOT NULL CHECK (side IN ('yes','no')),
    limit_c         INTEGER NOT NULL,
    size            INTEGER NOT NULL,
    filled          INTEGER NOT NULL DEFAULT 0,
    placed_ts       INTEGER NOT NULL,
    expires_ts      INTEGER NOT NULL,
    close_ts        INTEGER NOT NULL,
    last_checked_ts INTEGER NOT NULL,
    last_trade_id   INTEGER NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending','filled','partial','unfilled')),
    reason          TEXT,
    trade_id        INTEGER REFERENCES paper_trades(id),
    resolved_ts     INTEGER,
    UNIQUE(candidate_id, policy)
);
CREATE INDEX maker_orders_status ON maker_orders(status, ticker);
CREATE INDEX maker_orders_policy_event ON maker_orders(policy, event_ticker, status);

ALTER TABLE paper_trades ADD COLUMN fill_kind TEXT NOT NULL DEFAULT 'taker' CHECK (fill_kind IN ('maker','taker'));
ALTER TABLE paper_trades ADD COLUMN maker_order_id INTEGER;

DROP TABLE policy_decisions;
CREATE TABLE policy_decisions (
    id               INTEGER PRIMARY KEY,
    candidate_id     INTEGER NOT NULL REFERENCES candidates(id),
    policy           TEXT NOT NULL CHECK (policy IN ('Q0','Q1','Q2')),
    ts               INTEGER NOT NULL,
    prefilter_ok     INTEGER,
    prefilter_reason TEXT,
    decision         TEXT NOT NULL CHECK (decision IN ('buy','no_buy')),
    reason           TEXT,
    side             TEXT,
    ticker           TEXT,
    side_mid_c       REAL,
    limit_c          INTEGER,
    size             INTEGER,
    llm_decision_id  INTEGER REFERENCES decisions_llm(id),
    trade_id         INTEGER REFERENCES paper_trades(id),
    probability      REAL,
    sampled          INTEGER NOT NULL DEFAULT 0,
    detail_json      TEXT
);
CREATE INDEX policy_decisions_candidate ON policy_decisions(candidate_id, policy);
CREATE UNIQUE INDEX policy_decisions_candidate_policy ON policy_decisions(candidate_id, policy);

INSERT OR REPLACE INTO kv (key, value) VALUES ('schema_generation', '3');
";

/// v16: `labels.timing_model` keeps the model's own timing word; `labels.timing` is computed from
/// `published_ts` against the move window when the publication time parses.
const SCHEMA_V16: &str = "
ALTER TABLE labels ADD COLUMN timing_model TEXT;
";

/// v15: at most one decision per candidate and policy, enforced (a retried investigation resumes after the
/// policies that already decided and must never write a second row).
const SCHEMA_V15: &str = "
CREATE UNIQUE INDEX policy_decisions_candidate_policy ON policy_decisions(candidate_id, policy);
";

/// v14: schema generation 2 (four paper policies P0..P3 decided per candidate, plus labelling passes; v17
/// recreates `policy_decisions` for generation 3). Only ever
/// applied to an empty database ([`migrate`] refuses a run-1 database that holds candidates), so `candidates`,
/// `candidate_markets`, `paper_trades` and `settlements` are dropped and recreated: `candidates` gets the five
/// statuses (`decided` replaces every run-1 outcome; the per-policy outcome lives in `policy_decisions`) and the
/// `series_tag`/`features_json` columns; `paper_trades` gets a `policy` and loses the one-open-trade-per-event
/// index (each policy may hold its own trade on an event). New: `policy_decisions` (one row per candidate and
/// policy) and `labels` (the post-hoc explanation passes). `sonnet_reviews` records the review `kind`, its
/// `probability`, `sources_json` and `searches_used`; `llm_calls` counts web searches and resumed turns.
const SCHEMA_V14: &str = "
DROP TABLE settlements;
DROP TABLE paper_trades;
DROP TABLE candidate_markets;
DROP TABLE candidates;

CREATE TABLE candidates (
    id             INTEGER PRIMARY KEY,
    event_ticker   TEXT NOT NULL,
    direction      TEXT NOT NULL,
    move_start_ts  INTEGER NOT NULL,
    score          REAL NOT NULL,
    status         TEXT NOT NULL CHECK (status IN ('queued','investigating','decided','stale','failed')),
    created_ts     INTEGER NOT NULL,
    updated_ts     INTEGER NOT NULL,
    best_to_c      REAL,
    from_c         REAL,
    reason         TEXT,
    attempts       INTEGER NOT NULL DEFAULT 0,
    retry_after_ts INTEGER,
    series_tag     TEXT,
    features_json  TEXT
);
CREATE INDEX candidates_event ON candidates(event_ticker, direction, move_start_ts);
CREATE INDEX candidates_status ON candidates(status);
CREATE INDEX candidates_event_created ON candidates(event_ticker, direction, created_ts);
CREATE INDEX candidates_created ON candidates(created_ts);

CREATE TABLE candidate_markets (
    candidate_id INTEGER NOT NULL REFERENCES candidates(id),
    ticker       TEXT NOT NULL,
    score_json   TEXT,
    PRIMARY KEY (candidate_id, ticker)
);

CREATE TABLE paper_trades (
    id            INTEGER PRIMARY KEY,
    candidate_id  INTEGER NOT NULL REFERENCES candidates(id),
    policy        TEXT NOT NULL,
    event_ticker  TEXT NOT NULL,
    ticker        TEXT NOT NULL,
    side          TEXT NOT NULL CHECK (side IN ('yes','no')),
    contracts     INTEGER NOT NULL,
    cost_c        INTEGER NOT NULL,
    fee_c         INTEGER NOT NULL,
    avg_price_c   REAL NOT NULL,
    levels_json   TEXT NOT NULL,
    book_raw_path TEXT,
    close_ts      INTEGER NOT NULL,
    opened_ts     INTEGER NOT NULL,
    status        TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','settled'))
);
CREATE INDEX paper_trades_event ON paper_trades(event_ticker);
CREATE INDEX paper_trades_policy_event ON paper_trades(policy, event_ticker);

CREATE TABLE settlements (
    id         INTEGER PRIMARY KEY,
    trade_id   INTEGER NOT NULL UNIQUE REFERENCES paper_trades(id),
    result     TEXT NOT NULL,
    payout_c   INTEGER NOT NULL,
    pnl_c      INTEGER NOT NULL,
    settled_ts INTEGER NOT NULL
);

CREATE TABLE policy_decisions (
    id               INTEGER PRIMARY KEY,
    candidate_id     INTEGER NOT NULL REFERENCES candidates(id),
    policy           TEXT NOT NULL CHECK (policy IN ('P0','P1','P2','P3')),
    ts               INTEGER NOT NULL,
    prefilter_ok     INTEGER,
    prefilter_reason TEXT,
    decision         TEXT NOT NULL CHECK (decision IN ('buy','no_buy')),
    reason           TEXT,
    side             TEXT,
    ticker           TEXT,
    side_mid_c       REAL,
    limit_c          INTEGER,
    size             INTEGER,
    review_id        INTEGER REFERENCES sonnet_reviews(id),
    trade_id         INTEGER REFERENCES paper_trades(id),
    detail_json      TEXT
);
CREATE INDEX policy_decisions_candidate ON policy_decisions(candidate_id, policy);

CREATE TABLE labels (
    id             INTEGER PRIMARY KEY,
    candidate_id   INTEGER NOT NULL REFERENCES candidates(id),
    pass           INTEGER NOT NULL,
    due_ts         INTEGER NOT NULL,
    status         TEXT NOT NULL DEFAULT 'pending'
                   CHECK (status IN ('pending','ok','cap_deferred','error','failed','expired')),
    attempts       INTEGER NOT NULL DEFAULT 0,
    retry_after_ts INTEGER,
    done_ts        INTEGER,
    llm_call_id    INTEGER,
    explained      INTEGER,
    explanation    TEXT,
    source_url     TEXT,
    source_title   TEXT,
    published_at   TEXT,
    published_ts   INTEGER,
    timing         TEXT,
    confidence     REAL,
    error          TEXT,
    reason         TEXT,
    UNIQUE(candidate_id, pass)
);

ALTER TABLE sonnet_reviews ADD COLUMN kind TEXT CHECK (kind IN ('bars_v1','bars_v2','search'));
ALTER TABLE sonnet_reviews ADD COLUMN probability REAL;
ALTER TABLE sonnet_reviews ADD COLUMN sources_json TEXT;
ALTER TABLE sonnet_reviews ADD COLUMN searches_used INTEGER;
ALTER TABLE llm_calls ADD COLUMN search_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE llm_calls ADD COLUMN resume_index INTEGER NOT NULL DEFAULT 0;

INSERT INTO kv (key, value) VALUES ('schema_generation', '2');
";

/// v13: `scores_ts` serves time-range reads of `scores` across all tickers; `articles.via` records which search
/// found the article (`rss` or `newsapi`) so the NewsAPI.ai fallback's contribution can be measured (spec 8.3).
const SCHEMA_V13: &str = "
CREATE INDEX scores_ts ON scores(ts);
ALTER TABLE articles ADD COLUMN via TEXT CHECK (via IN ('rss','newsapi'));
";

/// v12: `sonnet_reviews.evidence_fp` fingerprints the evidence a review was made on (branch, judged articles
/// and their relevance); a retried investigation reuses a stored review only when it matches.
const SCHEMA_V12: &str = "
ALTER TABLE sonnet_reviews ADD COLUMN evidence_fp TEXT;
";

/// v11: investigation state machine. `candidates.attempts` counts failed investigation attempts and
/// `retry_after_ts` holds a re-queued candidate back until then. `sonnet_reviews` keeps every field of the
/// review (`reasoning` is Sonnet's reason, `detail_json` its raw reply), the Haiku `branch` (`explained` or
/// `unexplained`) and the final decision (`final_buy`, `final_reason`).
const SCHEMA_V11: &str = "
ALTER TABLE candidates ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE candidates ADD COLUMN retry_after_ts INTEGER;
ALTER TABLE sonnet_reviews ADD COLUMN branch TEXT CHECK (branch IN ('explained','unexplained'));
ALTER TABLE sonnet_reviews ADD COLUMN haiku_errors_json TEXT;
ALTER TABLE sonnet_reviews ADD COLUMN hallucination_found INTEGER;
ALTER TABLE sonnet_reviews ADD COLUMN explained_by_public_info INTEGER;
ALTER TABLE sonnet_reviews ADD COLUMN explaining_articles_json TEXT;
ALTER TABLE sonnet_reviews ADD COLUMN side TEXT;
ALTER TABLE sonnet_reviews ADD COLUMN ticker TEXT;
ALTER TABLE sonnet_reviews ADD COLUMN final_buy INTEGER;
ALTER TABLE sonnet_reviews ADD COLUMN final_reason TEXT;
CREATE INDEX sonnet_reviews_candidate ON sonnet_reviews(candidate_id);
CREATE INDEX events_candidate ON events(candidate_id);
";

/// v9: per-article Haiku verdicts. `haiku_verdicts.verdict` is `relevant`, `not_relevant` or `haiku_error`;
/// `status` is `ok` or `haiku_error` (with `error` the reason and the verdict fields NULL). `detail_json`
/// keeps the raw reply. Each real verdict has one `quote_checks` row (`found`, `detail` says why).
const SCHEMA_V9: &str = "
ALTER TABLE haiku_verdicts ADD COLUMN relevant INTEGER;
ALTER TABLE haiku_verdicts ADD COLUMN points_to TEXT;
ALTER TABLE haiku_verdicts ADD COLUMN strength INTEGER;
ALTER TABLE haiku_verdicts ADD COLUMN explains_move INTEGER;
ALTER TABLE haiku_verdicts ADD COLUMN reason TEXT;
ALTER TABLE haiku_verdicts ADD COLUMN status TEXT NOT NULL DEFAULT 'ok';
ALTER TABLE haiku_verdicts ADD COLUMN error TEXT;
CREATE INDEX haiku_verdicts_candidate ON haiku_verdicts(candidate_id);
";

/// v8: article dating detail. `articles.url` is the link the search gave, `resolved_url` the publisher URL it
/// resolved to, `final_url` the page actually fetched (after redirects); `publish_ts` is the time used for the
/// window test (`time_source` says where it came from) next to every candidate time (`rss_pub_ts`,
/// `meta_pub_ts` read via `meta_source`, `wayback_ts`). `text_unavailable` marks pages kept on title and
/// snippet only.
const SCHEMA_V8: &str = "
ALTER TABLE articles ADD COLUMN final_url TEXT;
ALTER TABLE articles ADD COLUMN rss_pub_ts INTEGER;
ALTER TABLE articles ADD COLUMN meta_pub_ts INTEGER;
ALTER TABLE articles ADD COLUMN meta_source TEXT;
ALTER TABLE articles ADD COLUMN wayback_ts INTEGER;
ALTER TABLE articles ADD COLUMN text_unavailable INTEGER NOT NULL DEFAULT 0;
CREATE INDEX articles_candidate ON articles(candidate_id, decision);
";

/// v7: a NewsAPI.ai fallback row in `searches` records the RSS error(s) that triggered it (`trigger_error`).
const SCHEMA_V7: &str = "
ALTER TABLE searches ADD COLUMN trigger_error TEXT;
CREATE INDEX searches_candidate ON searches(candidate_id, source);
";

/// v6: `phrases` keeps rejected phrases too (`accepted` 0 with a `reject_reason`) and which of the up to two
/// generation calls produced each one (`attempt`).
const SCHEMA_V6: &str = "
ALTER TABLE phrases ADD COLUMN accepted INTEGER NOT NULL DEFAULT 1;
ALTER TABLE phrases ADD COLUMN reject_reason TEXT;
ALTER TABLE phrases ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1;
";

/// v5: `llm_calls` records the model asked for and the model that served the call (server-side fallbacks can
/// differ), plus the exact request body (never headers) and raw response body.
const SCHEMA_V5: &str = "
ALTER TABLE llm_calls RENAME COLUMN model TO model_requested;
ALTER TABLE llm_calls RENAME COLUMN prompt TO request_json;
ALTER TABLE llm_calls RENAME COLUMN response TO response_json;
ALTER TABLE llm_calls ADD COLUMN model_used TEXT;
";

/// v4: candidate dedup looks up the newest candidate per event+direction by creation time, and the daily cap
/// counts candidates by creation time.
const SCHEMA_V4: &str = "
CREATE INDEX candidates_event_created ON candidates(event_ticker, direction, created_ts);
CREATE INDEX candidates_created ON candidates(created_ts);
";

/// v3: the watcher stores the mid price with each minute snapshot (`snapshots.ts` is the UTC minute start).
const SCHEMA_V3: &str = "
ALTER TABLE snapshots ADD COLUMN mid_c REAL;
";

/// v2: the universe refresh flags the markets it keeps (the watcher polls `active = 1` rows).
const SCHEMA_V2: &str = "
ALTER TABLE markets ADD COLUMN active INTEGER NOT NULL DEFAULT 0;
CREATE INDEX markets_active ON markets(active);
";

const SCHEMA_V1: &str = "
CREATE TABLE universe_runs (
    id            INTEGER PRIMARY KEY,
    ts            INTEGER NOT NULL,
    n_markets     INTEGER NOT NULL DEFAULT 0,
    params_json   TEXT,
    note          TEXT
);

CREATE TABLE markets (
    ticker          TEXT PRIMARY KEY,
    event_ticker    TEXT NOT NULL,
    series_ticker   TEXT,
    title           TEXT,
    category        TEXT,
    status          TEXT,
    open_ts         INTEGER,
    close_ts        INTEGER,
    volume          REAL,
    universe_run_id INTEGER REFERENCES universe_runs(id),
    first_seen_ts   INTEGER NOT NULL,
    last_seen_ts    INTEGER NOT NULL,
    raw_json        TEXT
);
CREATE INDEX markets_event ON markets(event_ticker);

CREATE TABLE snapshots (
    id            INTEGER PRIMARY KEY,
    ticker        TEXT NOT NULL,
    ts            INTEGER NOT NULL,
    yes_bid_c     REAL,
    yes_ask_c     REAL,
    last_c        REAL,
    volume        REAL,
    open_interest REAL,
    UNIQUE(ticker, ts)
);

CREATE TABLE trades (
    id          INTEGER PRIMARY KEY,
    trade_id    TEXT UNIQUE,
    ticker      TEXT NOT NULL,
    ts          INTEGER NOT NULL,
    yes_price_c REAL NOT NULL,
    count       REAL NOT NULL,
    taker_side  TEXT
);
CREATE INDEX trades_ticker_ts ON trades(ticker, ts);

CREATE TABLE scores (
    id            INTEGER PRIMARY KEY,
    ts            INTEGER NOT NULL,
    ticker        TEXT NOT NULL,
    event_ticker  TEXT NOT NULL,
    direction     TEXT,
    move_start_ts INTEGER,
    from_c        REAL,
    to_c          REAL,
    n_trades      INTEGER,
    score         REAL NOT NULL,
    parts_json    TEXT NOT NULL
);
CREATE INDEX scores_ticker_ts ON scores(ticker, ts);

CREATE TABLE candidates (
    id            INTEGER PRIMARY KEY,
    event_ticker  TEXT NOT NULL,
    direction     TEXT NOT NULL,
    move_start_ts INTEGER NOT NULL,
    score         REAL NOT NULL,
    status        TEXT NOT NULL CHECK (status IN (
        'queued','investigating','explained','unexplained','bought','no_buy','stale','failed','cap_skipped')),
    created_ts    INTEGER NOT NULL,
    updated_ts    INTEGER NOT NULL,
    best_to_c     REAL,
    from_c        REAL,
    reason        TEXT
);
CREATE INDEX candidates_event ON candidates(event_ticker, direction, move_start_ts);
CREATE INDEX candidates_status ON candidates(status);

CREATE TABLE candidate_markets (
    candidate_id INTEGER NOT NULL REFERENCES candidates(id),
    ticker       TEXT NOT NULL,
    score_json   TEXT,
    PRIMARY KEY (candidate_id, ticker)
);

CREATE TABLE phrases (
    id           INTEGER PRIMARY KEY,
    candidate_id INTEGER NOT NULL REFERENCES candidates(id),
    ts           INTEGER NOT NULL,
    phrase       TEXT NOT NULL,
    llm_call_id  INTEGER
);

CREATE TABLE searches (
    id           INTEGER PRIMARY KEY,
    candidate_id INTEGER,
    ts           INTEGER NOT NULL,
    source       TEXT NOT NULL,
    query        TEXT,
    url          TEXT,
    http_status  INTEGER,
    n_results    INTEGER,
    ok           INTEGER NOT NULL DEFAULT 1,
    error        TEXT,
    raw_path     TEXT,
    latency_ms   INTEGER,
    tokens_used  INTEGER
);
CREATE INDEX searches_ts ON searches(ts);

CREATE TABLE articles (
    id            INTEGER PRIMARY KEY,
    candidate_id  INTEGER NOT NULL REFERENCES candidates(id),
    url           TEXT NOT NULL,
    resolved_url  TEXT,
    title         TEXT,
    source        TEXT,
    publish_ts    INTEGER,
    time_source   TEXT,
    in_window     INTEGER,
    decision      TEXT,
    reason        TEXT,
    raw_path      TEXT,
    fetched_ts    INTEGER,
    UNIQUE(candidate_id, url)
);

CREATE TABLE wayback_checks (
    id         INTEGER PRIMARY KEY,
    article_id INTEGER NOT NULL REFERENCES articles(id),
    ts         INTEGER NOT NULL,
    url        TEXT,
    capture_ts INTEGER,
    ok         INTEGER NOT NULL DEFAULT 1,
    error      TEXT,
    raw_path   TEXT
);

CREATE TABLE llm_calls (
    id            INTEGER PRIMARY KEY,
    candidate_id  INTEGER,
    ts            INTEGER NOT NULL,
    role          TEXT NOT NULL,
    model         TEXT NOT NULL,
    prompt        TEXT,
    response      TEXT,
    input_tokens  INTEGER,
    output_tokens INTEGER,
    cost_usd      REAL NOT NULL DEFAULT 0,
    latency_ms    INTEGER,
    status        TEXT NOT NULL,
    error         TEXT
);
CREATE INDEX llm_calls_ts ON llm_calls(ts);

CREATE TABLE haiku_verdicts (
    id           INTEGER PRIMARY KEY,
    candidate_id INTEGER NOT NULL REFERENCES candidates(id),
    article_id   INTEGER NOT NULL REFERENCES articles(id),
    llm_call_id  INTEGER,
    ts           INTEGER NOT NULL,
    verdict      TEXT NOT NULL,
    quote        TEXT,
    detail_json  TEXT
);

CREATE TABLE quote_checks (
    id                INTEGER PRIMARY KEY,
    haiku_verdict_id  INTEGER NOT NULL REFERENCES haiku_verdicts(id),
    ts                INTEGER NOT NULL,
    quote             TEXT,
    found             INTEGER NOT NULL,
    detail            TEXT
);

CREATE TABLE sonnet_reviews (
    id           INTEGER PRIMARY KEY,
    candidate_id INTEGER NOT NULL REFERENCES candidates(id),
    llm_call_id  INTEGER,
    ts           INTEGER NOT NULL,
    decision     TEXT NOT NULL,
    reasoning    TEXT,
    detail_json  TEXT
);

CREATE TABLE paper_trades (
    id            INTEGER PRIMARY KEY,
    candidate_id  INTEGER NOT NULL REFERENCES candidates(id),
    event_ticker  TEXT NOT NULL,
    ticker        TEXT NOT NULL,
    side          TEXT NOT NULL,
    ts            INTEGER NOT NULL,
    target_count  REAL NOT NULL,
    filled_count  REAL NOT NULL,
    avg_price_c   REAL,
    fee_usd       REAL NOT NULL DEFAULT 0,
    cost_usd      REAL,
    status        TEXT NOT NULL DEFAULT 'open',
    book_json     TEXT
);
CREATE INDEX paper_trades_event ON paper_trades(event_ticker);

CREATE TABLE settlements (
    id             INTEGER PRIMARY KEY,
    paper_trade_id INTEGER NOT NULL UNIQUE REFERENCES paper_trades(id),
    ts             INTEGER NOT NULL,
    result         TEXT NOT NULL,
    payout_usd     REAL NOT NULL,
    pnl_usd        REAL NOT NULL
);

CREATE TABLE errors (
    id           INTEGER PRIMARY KEY,
    ts           INTEGER NOT NULL,
    source       TEXT NOT NULL,
    candidate_id INTEGER,
    message      TEXT NOT NULL
);

CREATE TABLE events (
    id           INTEGER PRIMARY KEY,
    ts           INTEGER NOT NULL,
    kind         TEXT NOT NULL,
    candidate_id INTEGER,
    payload      TEXT
);
CREATE INDEX events_kind_ts ON events(kind, ts);

CREATE TABLE kv (
    key   TEXT PRIMARY KEY,
    value TEXT
);
";

/// v10: paper ledger in integer cents. The v1 `paper_trades`/`settlements` tables (USD REAL columns) were never
/// written to, so they are replaced. One open trade per event is also enforced by a partial unique index.
const SCHEMA_V10: &str = "
DROP TABLE settlements;
DROP TABLE paper_trades;

CREATE TABLE paper_trades (
    id            INTEGER PRIMARY KEY,
    candidate_id  INTEGER NOT NULL REFERENCES candidates(id),
    event_ticker  TEXT NOT NULL,
    ticker        TEXT NOT NULL,
    side          TEXT NOT NULL CHECK (side IN ('yes','no')),
    contracts     INTEGER NOT NULL,
    cost_c        INTEGER NOT NULL,
    fee_c         INTEGER NOT NULL,
    avg_price_c   REAL NOT NULL,
    levels_json   TEXT NOT NULL,
    book_raw_path TEXT,
    close_ts      INTEGER NOT NULL,
    opened_ts     INTEGER NOT NULL,
    status        TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','settled'))
);
CREATE INDEX paper_trades_event ON paper_trades(event_ticker);
CREATE UNIQUE INDEX paper_trades_one_open_per_event ON paper_trades(event_ticker) WHERE status = 'open';

CREATE TABLE settlements (
    id         INTEGER PRIMARY KEY,
    trade_id   INTEGER NOT NULL UNIQUE REFERENCES paper_trades(id),
    result     TEXT NOT NULL,
    payout_c   INTEGER NOT NULL,
    pnl_c      INTEGER NOT NULL,
    settled_ts INTEGER NOT NULL
);
";

/// Open (creating if needed) the database at `path`: WAL, 5 s busy timeout, foreign keys on, migrated to latest.
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        // A missing data dir is created here; real I/O errors resurface from Connection::open below.
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    // journal_mode returns a row, so it cannot go through execute().
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    migrate(&conn)?;
    Ok(conn)
}

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    // IMMEDIATE so two processes opening at once serialize on the version check.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let current: usize = tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
    let refused = if current < GENERATION_2_FIRST_VERSION {
        Some(("run-1", 2))
    } else if current < GENERATION_3_FIRST_VERSION {
        Some(("run-2", 3))
    } else {
        None
    };
    if let Some((run, generation)) = refused {
        if has_candidates(&tx)? {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some(format!(
                    "refusing to migrate a {run} database (schema v{current}) to schema generation \
                     {generation}: it holds candidates; archive it and start a fresh data dir"
                )),
            ));
        }
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
    }
    tx.commit()
}

/// True when the database already has candidate rows (data an earlier generation's migration would destroy:
/// v14 and v17 both drop tables that hold per-candidate results).
fn has_candidates(tx: &Transaction<'_>) -> rusqlite::Result<bool> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'candidates')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(false);
    }
    tx.query_row("SELECT EXISTS(SELECT 1 FROM candidates)", [], |r| r.get(0))
}

/// Backups kept by [`backup`] (the newest, by file name).
pub const BACKUPS_KEPT: usize = 7;

/// A busy or locked source is retried after this pause, at most [`BACKUP_MAX_WAITS`] times (10 s in all).
const BACKUP_WAIT: Duration = Duration::from_millis(5);
const BACKUP_MAX_WAITS: u32 = 2_000;

/// Copy the live database into `<dir>/backups/pit-YYYY-MM-DD.db` (UTC date of `now`; the day's file is
/// replaced) with SQLite's online backup, then delete all but the [`BACKUPS_KEPT`] newest `pit-*.db` files
/// there. The copy is written under a temporary name and renamed, so a failed backup never damages the
/// day's earlier file. Returns the new file's path.
pub fn backup(conn: &Connection, dir: &Path, now: i64) -> anyhow::Result<PathBuf> {
    let backups = dir.join("backups");
    std::fs::create_dir_all(&backups).with_context(|| format!("create {}", backups.display()))?;
    let date = chrono::DateTime::from_timestamp(now, 0)
        .context("backup time out of range")?
        .format("%Y-%m-%d");
    let target = backups.join(format!("pit-{date}.db"));
    let tmp = backups.join(format!("pit-{date}.db.tmp"));
    let _ = std::fs::remove_file(&tmp);
    {
        let mut dest = Connection::open(&tmp).with_context(|| format!("open {}", tmp.display()))?;
        let copy = Backup::new(conn, &mut dest)?;
        // All pages in one step (`-1`): one read transaction, so a concurrent write cannot restart the copy.
        // rusqlite's `run_to_completion` refuses a non-positive page count, so the step is driven here; a busy or
        // locked source is retried after a short pause.
        let mut waits = 0;
        loop {
            match copy.step(-1)? {
                StepResult::Done => break,
                StepResult::More => {}
                StepResult::Busy | StepResult::Locked => {
                    waits += 1;
                    anyhow::ensure!(waits <= BACKUP_MAX_WAITS, "backup: source stayed busy");
                    std::thread::sleep(BACKUP_WAIT);
                }
                // `StepResult` is non-exhaustive.
                _ => {}
            }
        }
        drop(copy);
        // The copy inherits WAL mode; make it one self-contained file (no -wal/-shm beside it).
        dest.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
    }
    std::fs::rename(&tmp, &target)
        .with_context(|| format!("rename {} to {}", tmp.display(), target.display()))?;

    let mut names: Vec<String> = std::fs::read_dir(&backups)?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("pit-") && n.ends_with(".db"))
        .collect();
    names.sort();
    let excess = names.len().saturating_sub(BACKUPS_KEPT);
    for name in &names[..excess] {
        std::fs::remove_file(backups.join(name))
            .with_context(|| format!("remove old backup {name}"))?;
    }
    Ok(target)
}

/// Run `f` inside one write transaction. Commits on `Ok`; on `Err` (or panic) the transaction is rolled back.
pub fn with_tx<T>(
    conn: &Connection,
    f: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    match f(&tx) {
        Ok(v) => {
            tx.commit()?;
            Ok(v)
        }
        Err(e) => {
            // Drop would roll back too; do it explicitly so a rollback failure is not silent.
            if let Err(re) = tx.rollback() {
                return Err(e.context(format!("rollback also failed: {re}")));
            }
            Err(e)
        }
    }
}
