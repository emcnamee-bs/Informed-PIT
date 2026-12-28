# Informed-PIT 3 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn the run-2 bot into version 3: three decision policies (Q0 rules, Q1 Haiku dossier + Sonnet 5.6 decision, Q2 the same dossier + Haiku 5.5 decision) on one candidate stream under the R5 prefilter, two shadow fills per buy (a resting maker order resolved from the trade tape and the v2 taker book walk), one hindsight label pass at T+48 h on filtered candidates, hard caps of $1.50/day and $48/run, a generation-3 schema that refuses the run-2 database, and a fresh 30-day run on wall tile 15.

**Architecture:** The watcher, scorer, candidate creation, dedup, settlement, backups and the status feed shape stay as built. The investigator runs the three policies in order Q0, Q1, Q2 on one candidate: R5 on the live side mid, Q0 decides at once, one Haiku research call (`dossier.rs`) when R5 passed and the governor allows, then Sonnet and Haiku decision calls on the same dossier (`decide.rs`, no tools, schema-constrained output); every buy places a maker order (`maker.rs`) and attempts the taker shadow fill (`paper.rs`). The minute task resolves pending maker orders against the `trades` table before settlement. The labeller loop is unchanged; label rows are scheduled by the investigator, not at candidate insert. The run-1/run-2 Sonnet review plumbing is deleted.

**Tech Stack:** Rust 2021, tokio current-thread + LocalSet, rusqlite 0.32 (`bundled`, `backup`), reqwest, serde_json, wiremock + tempfile in tests. Anthropic Messages API `2026-10-21`; models `claude-haiku-5-5` and `claude-sonnet-5-6`; web tools `web_search_20260209` / `web_fetch_20260209`. Build and test on mini-mac only: `bash scripts/remote-cargo.sh test` (ermac has no Rust; one ssh session at a time).

**Spec:** `docs/superpowers/specs/2026-12-28-informed-pit-3-design.md` (read it first; the run-2 design `2026-12-04-informed-pit-2-design.md` governs what v3 does not change, the run-1 design what neither changes). Evidence: `docs/superpowers/specs/2026-12-28-informed-pit-3-brainstorm.md` and `docs/analysis/2026-12-28-run2-day23-handoff.md`.

## Global Constraints

- Paper only: no Kalshi auth, no order endpoints; Kalshi <= 2 req/s (existing `Service::Kalshi` spacing).
- Caps: `PIT_DAILY_USD_CAP` default **1.50**, `PIT_RUN_USD_CAP` default **48.0**; search fees ($0.01 each) count; the governor (`llm::Llm::reserve`) reserves before every call and refuses one that would pass either cap. At 80 % of either cap (`run::search_allowed`) no new dossier starts; decision calls and label passes run to 100 %.
- Models: dossier, Q2 decision and labels `claude-haiku-5-5`; Q1 decision `claude-sonnet-5-6` (`Model::Sonnet.id()`; prices unchanged). **Haiku keeps v2's proven request shape: `thinking: {type: "disabled"}` and no `output_config.effort`** (1,067 label calls in run 2; allowed on Haiku 5.5; cheapest). Sonnet: adaptive thinking, effort explicit (`medium`), `fallbacks: "default"` + the beta header; Haiku has no fallback. Never `tool_choice`, never `budget_tokens`.
- Server-tool calls (dossier, labels) send **no** `output_config.format`; they ask for JSON as the last text and parse the last text block (one retry on bad JSON, as now). The decision calls send `output_config.format` with a schema and no tools.
- Prompt caching: the dossier and decision system prompts are fixed `&'static str` (no timestamps, no candidate data) sent as one system block with one `cache_control` breakpoint; everything volatile goes in the user message.
- Every decision, fill, refusal, maker order state change, label pass and refused call is a row plus a JSONL line (`EventLog::log`). Nothing is silently dropped.
- Candidate creation, score formula, threshold 80, join/dedup/cooldown, 30 candidates/day, the Bing RSS record request, settlement, backups, prune, the CLI shape, the systemd unit name, `scripts/remote-cargo.sh`: unchanged.
- The binary refuses a generation-2 database that holds candidates (`db::open` error message contains `run-2 database`), as it refuses run 1. New data dir default `~/informed-pit3-data`.
- Prices in integer cents. Taker fee `kalshi::taker_fee_cents` unchanged; maker fee `kalshi::maker_fee_cents` is 0 unless the series is listed in `PIT_MAKER_FEE_SERIES`.
- Secrets never in logs; request bodies stored without headers; no article text or dossier text in the public repo (fixtures are synthetic).
- No real person's name anywhere in code, tests, docs or commits.
- `cargo clippy -- -D warnings` and `cargo fmt --check` (`scripts/remote-fmt.sh`) clean at the end of every task.

## Review Focus

The spec's section 15, each item pinned to the task whose tests prove it:

1. **Maker fill correctness:** a NO order at limit 42 c fills on a print with `yes_price_c = 58` (side 42) and not on 57 (side 43); fills accumulate across prints; a print larger than the remaining size fills exactly the remainder; at expiry 4 contracts filled -> `unfilled`, 5 -> `partial` with a 5-contract trade; a market closing before expiry -> `unfilled`/`closed`; trades on another ticker or before `placed_ts` never count. **Task 5** (`tests/maker.rs`).
2. **Governor ordering:** with $1.20 spent today, a new dossier is `cap_skipped:search_pressure` but a decision call for a dossier built earlier runs; at $1.50 every call is refused and a label pass becomes `cap_deferred`. **Task 1** (`search_allowed` thresholds at the new caps), **Task 6** (investigator: `search_allowed = false` with a stored dossier still runs Q1/Q2; spend at the cap gives `cap_skipped:day` on every call), **Task 7** (label pass `cap_deferred` at the cap, existing test re-pointed at $1.50).
3. **Decision validation:** probability 1.2 or -0.1, decision outside buy/no_buy, or unparsable JSON -> `bad_output` with the raw reply kept; exactly `limit/100 + 0.03` clears; one cent under does not. **Task 4** (`validate`, storage of bad output), **Task 2** (`probability_clears` boundary at margin 0.03), **Task 6** (the policy row says `bad_output` and `llm_calls.response_json` holds the reply).
4. **R5 boundaries:** 25 c and 60 c pass; 24 h exactly passes; `tracker` fails with reason `tracker`; `data_feed` passes; print 1,000 fails. **Task 2** (`tests/policy.rs`).
5. **Generation guard:** a v16 database with candidates is refused with `run-2 database`; an empty v16 database migrates to v17 with `schema_generation = 3`. **Task 1** (`tests/db_eventlog.rs`).
6. **Exposure:** two pending maker orders in one event block the third maker order for that policy; a filled order plus a pending one also block; the taker shadow counts its own trades only. **Task 5** (`tests/maker.rs`, `tests/paper.rs`).
7. **Label scheduling:** a candidate that fails R5 gets no label row unless sampled; one that passes gets exactly one pass at move start + 48 h. **Task 7** (`schedule` writes one row, idempotent), **Task 6** (the investigator schedules on R5 pass or sample, not on failure).

## Order, shared files and parallelism

- **Tasks 1 and 2 are sequential and belong to one agent, back to back.** Task 1's v17 `policy_decisions` CHECK (`Q0`,`Q1`,`Q2`) makes every existing test that writes a `P0` row fail until Task 2 renames the policies; the suite is green again at the end of Task 2 (Task 2 also leaves a reduced, compiling investigator so later tasks can build).
- **Tasks 3, 4, 5 and 7 are independent of each other** once Tasks 1-2 are in: new files `src/dossier.rs`, `src/decide.rs`, `src/maker.rs` and their own test files; Task 7 edits `src/labels.rs` and `tests/labels.rs` only. All four add one `pub mod` line to `src/lib.rs` (trivial merge). They can run in parallel against the interfaces fixed below.
- **Task 6 (investigator) needs 2, 3, 4, 5 and 7** and is the only task that edits `src/investigate.rs` and `tests/investigate.rs` after Task 2.
- **Task 8 (run.rs) needs 5**; it can run beside Task 6 (different files) but its `minute_step` test needs `maker::resolve_due`.
- **Task 9 (status, analysis, report, CLI) needs 6 and 8**: it reads `decisions_llm`, `dossiers`, `maker_orders` and `run::load_verdict(conn, policy, kind, now)`.
- **Task 10 (deploy, docs) needs nothing but is last before the PR** so it documents what was built. **Task 11** is operations after merge.
- Files touched by more than one task: `src/db.rs` (1 only; later tasks never edit migrations), `src/lib.rs` (3, 4, 5), `src/policy.rs` (2 only; 5 reads it), `src/paper.rs` (5 only), `src/investigate.rs` (2 then 6), `src/run.rs` (8 only), `src/main.rs` (2 for the mechanical rename, 9 for the smokes), `tests/run.rs` (2 for fixtures, 8 and 9 for new tests).

---

### Task 1: Schema v17, generation-3 guard, config defaults, LLM client for Sonnet 5.6

**Files:**
- Modify: `src/db.rs` (append `SCHEMA_V17` to `MIGRATIONS` at line 17-20, `GENERATION_3_FIRST_VERSION`, the guard in `migrate` at lines 553-571)
- Modify: `src/config.rs:51-67` (data dir default, caps, two new settings) and its unit tests (lines 84-111)
- Modify: `src/llm.rs:94-99` (`Model::Sonnet.id()`), `src/llm.rs:303-339` (`build_body`: cached system block only; Haiku's thinking/effort handling unchanged), `src/llm.rs:42-54` (`CallOpts.timeout`), `src/llm.rs:706-713` (per-call timeout), `src/llm.rs:1084-1092` (unit test model ids)
- Modify: `src/kalshi.rs` (add `maker_fee_cents` beside `taker_fee_cents` at line 87)
- Test: `tests/db_eventlog.rs`, `tests/llm.rs`, `tests/kalshi.rs`, `tests/run.rs` (`search_allowed_false_at_80_percent` at line 857, `run_cap_hit_counts_the_smallest_label_estimate`)

**Interfaces:**
- Produces `SCHEMA_V17` (applied on top of v16; only ever on an empty generation-2 database or a fresh one):

```sql
CREATE TABLE dossiers (
    id INTEGER PRIMARY KEY, candidate_id INTEGER NOT NULL UNIQUE REFERENCES candidates(id),
    llm_call_id INTEGER, ts INTEGER NOT NULL, already_explained INTEGER NOT NULL,
    catalyst_before_close INTEGER NOT NULL, catalyst_json TEXT, public_expectation TEXT NOT NULL
        CHECK (public_expectation IN ('favours_move','against_move','silent')),
    expectation_basis TEXT, market_type TEXT NOT NULL
        CHECK (market_type IN ('data_feed','scheduled_decision','discretionary_event','other')),
    summary TEXT, sources_json TEXT, searches_used INTEGER NOT NULL DEFAULT 0, raw_path TEXT,
    sampled INTEGER NOT NULL DEFAULT 0);
CREATE TABLE decisions_llm (
    id INTEGER PRIMARY KEY, candidate_id INTEGER NOT NULL REFERENCES candidates(id),
    policy TEXT NOT NULL CHECK (policy IN ('Q1','Q2')), llm_call_id INTEGER, ts INTEGER NOT NULL,
    decision TEXT NOT NULL CHECK (decision IN ('buy','no_buy','bad_output')), probability REAL,
    catalyst_used INTEGER, reason TEXT, raw_path TEXT, UNIQUE(candidate_id, policy));
CREATE TABLE maker_orders (
    id INTEGER PRIMARY KEY, candidate_id INTEGER NOT NULL REFERENCES candidates(id),
    policy TEXT NOT NULL CHECK (policy IN ('Q0','Q1','Q2')), event_ticker TEXT NOT NULL,
    ticker TEXT NOT NULL, series_ticker TEXT NOT NULL, side TEXT NOT NULL CHECK (side IN ('yes','no')),
    limit_c INTEGER NOT NULL, size INTEGER NOT NULL, filled INTEGER NOT NULL DEFAULT 0,
    placed_ts INTEGER NOT NULL, expires_ts INTEGER NOT NULL, close_ts INTEGER NOT NULL,
    last_checked_ts INTEGER NOT NULL, last_trade_id INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','filled','partial','unfilled')),
    reason TEXT, trade_id INTEGER REFERENCES paper_trades(id), resolved_ts INTEGER,
    UNIQUE(candidate_id, policy));
CREATE INDEX maker_orders_status ON maker_orders(status, ticker);
CREATE INDEX maker_orders_policy_event ON maker_orders(policy, event_ticker, status);
ALTER TABLE paper_trades ADD COLUMN fill_kind TEXT NOT NULL DEFAULT 'taker' CHECK (fill_kind IN ('maker','taker'));
ALTER TABLE paper_trades ADD COLUMN maker_order_id INTEGER;
DROP TABLE policy_decisions;   -- recreated, as v14 did; the v15 unique index comes back with it
CREATE TABLE policy_decisions (
    id INTEGER PRIMARY KEY, candidate_id INTEGER NOT NULL REFERENCES candidates(id),
    policy TEXT NOT NULL CHECK (policy IN ('Q0','Q1','Q2')), ts INTEGER NOT NULL,
    prefilter_ok INTEGER, prefilter_reason TEXT, decision TEXT NOT NULL CHECK (decision IN ('buy','no_buy')),
    reason TEXT, side TEXT, ticker TEXT, side_mid_c REAL, limit_c INTEGER, size INTEGER,
    llm_decision_id INTEGER REFERENCES decisions_llm(id), trade_id INTEGER REFERENCES paper_trades(id),
    probability REAL, sampled INTEGER NOT NULL DEFAULT 0, detail_json TEXT);
CREATE INDEX policy_decisions_candidate ON policy_decisions(candidate_id, policy);
CREATE UNIQUE INDEX policy_decisions_candidate_policy ON policy_decisions(candidate_id, policy);
INSERT OR REPLACE INTO kv (key, value) VALUES ('schema_generation', '3');
```

  Additions beyond the spec's column list (each needed by the code, see "Decisions" at the end): `maker_orders.event_ticker`, `series_ticker`, `close_ts`, `last_trade_id`, `UNIQUE(candidate_id, policy)`; `policy_decisions.review_id` becomes `llm_decision_id`.
- `pub const GENERATION_2_FIRST_VERSION: usize = 14; pub const GENERATION_3_FIRST_VERSION: usize = 17;` (rename of the private `GENERATION_2_VERSION`). Guard in `migrate`: `current < GENERATION_2_FIRST_VERSION && has_candidates` -> message contains `run-1 database` (as now); `GENERATION_2_FIRST_VERSION <= current < GENERATION_3_FIRST_VERSION && has_candidates` -> message contains `run-2 database`. `has_run_1_candidates` becomes `has_candidates(tx)`.
- `config::Settings` gains `pub maker_fee_series: Vec<String>` (from `PIT_MAKER_FEE_SERIES`, comma-separated, trimmed, upper-cased, empty default) and `pub sample_non_r5: f64` (from `PIT_SAMPLE_NON_R5`, parsed like the caps, clamped to `0.0..=1.0`, default `0.0`); data dir default `<home>/informed-pit3-data`; caps `1.50` / `48.0`. `Debug` prints both new fields.
- `llm::Model::Sonnet.id() == "claude-sonnet-5-6"`; `model_for_pricing` keeps the prefix match (so `claude-sonnet-5-6-20270101` prices as Sonnet; a served `claude-sonnet-5-5` is now `known == false` and logged `llm_unknown_model`, priced at Sonnet rates).
- `llm::CallOpts` gains `pub timeout: Option<Duration>` (applied as the reqwest timeout of each request in `send_one`, else `REQUEST_TIMEOUT`); `CallOpts::default()` keeps `None`.
- `build_body`: `Model::Haiku` unchanged (`thinking: {type: "disabled"}`, never an `output_config.effort` key, even when `opts.effort` is `Some`); `Model::Sonnet` unchanged (adaptive, effort `opts.effort.unwrap_or("medium")`, `fallbacks: "default"`). The `system` field is sent as `[{"type":"text","text":system,"cache_control":{"type":"ephemeral"}}]` for both models (one breakpoint).
- `kalshi::maker_fee_cents(count: i64, price_c: u32, series_ticker: &str, fee_series: &[String]) -> i64` = `0` unless `fee_series` contains `series_ticker` (case-insensitive), else `ceil(1.75 * C * p * (100 - p) / 10_000)` cents computed as `(175 * count * p * (100 - p) + 999_999) / 1_000_000` with the same zero cases as `taker_fee_cents`.

- [ ] **Step 1: Write the failing tests.** `tests/db_eventlog.rs`:

```rust
#[test]
fn v17_schema_has_generation_3_tables() {
    // fresh db: tables dossiers, decisions_llm, maker_orders exist; paper_trades has fill_kind and maker_order_id;
    // policy_decisions has probability, sampled, llm_decision_id and no review_id; user_version == 17;
    // kv schema_generation == "3"; index policy_decisions_candidate_policy exists (unique).
}
#[test]
fn refuses_a_run_2_database() {
    // open a temp db with db::open (v17), then PRAGMA user_version = 16, INSERT one candidates row;
    // db::open again must Err with a message containing "run-2 database".
}
#[test]
fn empty_v16_database_migrates_to_v17() {
    // open with db::open, set user_version = 16 and delete kv schema_generation (simulate v16, no candidates);
    // db::open again -> Ok, user_version 17, schema_generation "3".
}
#[test]
fn policy_check_accepts_q_and_rejects_p() {
    // INSERT policy_decisions policy 'Q1' ok; policy 'P1' -> Err (CHECK).
}
```

  `tests/llm.rs`: keep `haiku_body_has_thinking_disabled_and_schema` and `haiku_tool_call_never_sends_effort` as they are (extend the first to assert `system[0].cache_control.type == "ephemeral"`); add `sonnet_requests_claude_sonnet_5_6` (body `model == "claude-sonnet-5-6"`, `anthropic-beta` header present) and `per_call_timeout_is_applied` (mock delays 300 ms with `ResponseTemplate::set_delay`, opts `timeout: Some(Duration::from_millis(50))` -> `LlmError::Http`, one `llm_calls` row with status `http_error`). Replace every `"claude-sonnet-5-5"` literal in `tests/llm.rs` with `Model::Sonnet.id()` / `"claude-sonnet-5-6"`; in `src/llm.rs` unit test `model_ids_map_to_price_lists` use `claude-sonnet-5-6-20270101` and assert `claude-sonnet-5-5` is `(Model::Sonnet, false)`.
  `tests/kalshi.rs`: `maker_fee_zero_off_list_and_rounds_up_on_list` (33 at 42 c, series `KXFOO` not listed -> 0; listed -> 15; 1 at 50 c listed -> 1; 0 contracts -> 0).
  `tests/run.rs`: `search_allowed_false_at_80_percent` re-pointed at the defaults (`daily_usd_cap == 1.5`, spend 1.19 -> true, 1.20 -> false; run cap 48: 38.39 -> true, 38.40 -> false); `run_cap_hit_counts_the_smallest_label_estimate` at 48.
  `src/config.rs` unit tests: `defaults` (data dir `/home/x/informed-pit3-data`, caps 1.5/48, `maker_fee_series` empty, `sample_non_r5 == 0.0`); add `maker_fee_series_and_sample_parse` (`"kxfoo, KXBAR"` -> `["KXFOO","KXBAR"]`; `PIT_SAMPLE_NON_R5=0.25` -> 0.25; `"2"` -> 1.0; `"x"` -> 0.0).
- [ ] **Step 2: Run** `bash scripts/remote-cargo.sh test --test db_eventlog --test llm --test kalshi` -> FAIL.
- [ ] **Step 3: Implement** `SCHEMA_V17`, the guard, the config fields, `Model::Sonnet.id()`, `build_body`, `CallOpts.timeout`, `maker_fee_cents`.
- [ ] **Step 4: Run** the four test files -> PASS. Run the full suite -> expected FAIL in every test that inserts a `P0`..`P3` policy row (the CHECK) and in `tests/run.rs` fixtures that insert `llm_calls` with `claude-sonnet-5-5` for the Sonnet light: these are fixed in Task 2; do not touch them here. `cargo clippy -- -D warnings` clean on `src/`.
- [ ] **Step 5: Commit** `feat: schema v17 (dossiers, decisions_llm, maker_orders), run-2 guard, caps 1.50/48, Sonnet 5.6, adaptive Haiku`.

### Task 2: Policy rules for three policies; delete the Sonnet review plumbing; mechanical cutover

**Files:**
- Rewrite: `src/policy.rs`
- Modify: `src/review.rs` (delete v1/v2; keep and rename what the dossier and decision prompts reuse, see below)
- Modify: `src/decisions.rs` (`Row` fields), `src/candidates.rs:374-399` (`queue_timeout_rows` loops `Policy::ALL`, unchanged code; `candidates.rs:301` keeps calling `labels::schedule` until Task 7), `src/investigate.rs` (reduced to a compiling Q0-only pipeline, see Interfaces), `src/status.rs` (`Policy::P3` -> `Policy::Q0` at lines 277, 286, 478; `"P1"` -> `"Q0"` at 216; `"P3"` -> `"Q0"` at 221), `src/analysis.rs` (`'P1'` -> `'Q0'` at line 297), `src/main.rs` (delete `ReviewSmoke` command and `review_smoke_cmd`; `verdict_cmd` comment), `src/labels.rs:13` doc only
- Delete: `tests/review.rs`; rewrite `tests/policy.rs`; reduce `tests/investigate.rs` (keep the fixture, `run`, the Kalshi/RSS mocks and the candidate-level tests: `missing_market_records_market_unavailable_for_all`, `restart_marks_investigating_failed`, `recover_on_boot_writes_policy_rows`, `transient_error_requeues_with_backoff_then_fails`, `retry_resumes_without_duplicate_rows_or_trades`, `existing_trade_is_not_filled_again`, renamed to three policies; drop every Sonnet-review test; Task 6 adds the v3 ones)
- Fixtures: `tests/run.rs`, `tests/analysis.rs`, `tests/candidates.rs`, `tests/paper.rs`, `tests/labels.rs`: `'P0'`..`'P3'` -> `'Q0'`..`'Q2'` (a test that needed four policies uses three), `"claude-sonnet-5-5"` -> `"claude-sonnet-5-6"`; `tests/labels.rs::label_of_reads_review_and_passes` is left as it is (the `sonnet_reviews` table still exists, so it compiles and passes; Task 7 rewrites it against `dossiers`)

**Interfaces:**
- `src/policy.rs` produces exactly:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)] pub enum Policy { Q0, Q1, Q2 }
impl Policy {
    pub const ALL: [Policy; 3];                       // also the run order: Q0, Q1, Q2
    pub fn as_str(self) -> &'static str;              // "Q0" | "Q1" | "Q2"
    pub fn uses_llm(self) -> bool;                    // Q1, Q2
    pub fn decision_model(self) -> Option<crate::llm::Model>;  // Q1 Sonnet, Q2 Haiku, Q0 None
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)] pub enum FillKind { Maker, Taker }
impl FillKind { pub const ALL: [FillKind; 2]; pub fn as_str(self) -> &'static str /* "maker" | "taker" */; }
pub const R5_MIN_SIDE_C: f64 = 25.0; pub const R5_MAX_SIDE_C: f64 = 60.0;
pub const R5_MIN_HOURS_TO_CLOSE: i64 = 24; pub const R5_MAX_PRINT: i64 = 1_000;
pub const LIMIT_MAKER_OFFSET_C: u32 = 2; pub const LIMIT_TAKER_OFFSET_C: u32 = 3;
pub const RISK_C: i64 = 1_500; pub const MIN_CONTRACTS: i64 = 5; pub const MAX_OPEN_PER_EVENT: i64 = 2;
pub const MAKER_WAIT_S: i64 = 4 * 3600; pub const PROB_MARGIN: f64 = 0.03;
pub struct PrefilterInput<'a> { pub side_mid_c: f64, pub close_ts: i64, pub now: i64, pub series_tag: &'a str, pub max_print: i64 }
pub fn prefilter(i: &PrefilterInput) -> Result<(), &'static str>; // first failing: "side_price", "closes_too_soon", "tracker", "big_print"
pub fn side_price(direction: Side, yes_mid_c: f64) -> f64;         // unchanged
pub fn limit_maker_c(side_mid_c: f64) -> u32;                      // ceil(mid) + 2, clamped 1..=99
pub fn limit_taker_c(side_mid_c: f64) -> u32;                      // ceil(mid) + 3, clamped 1..=99
pub fn fixed_risk_contracts(side_mid_c: f64) -> i64;               // unchanged
pub fn probability_clears(probability: f64, limit_c: u32) -> bool; // >= limit/100 + 0.03 - EPS
pub fn sampled(candidate_id: i64, rate: f64) -> bool;              // SplitMix64(candidate_id as u64) -> u01 < rate; rate <= 0 -> false
#[derive(Debug, Clone, Copy, PartialEq)] pub enum LlmVerdict { Buy(f64), NoBuy(f64), BadOutput }
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum Reason { Prefilter(&'static str), NoDecision, LlmNoBuy, BadOutput, Probability }
impl Reason { pub fn as_string(&self) -> String; } // "prefilter:<why>", "no_decision", "llm_no_buy", "bad_output", "probability"
pub fn decide(policy: Policy, prefilter: Result<(), &'static str>, llm: Option<&LlmVerdict>, limit_c: u32) -> Result<(), Reason>;
// Q0: prefilter only. Q1/Q2: prefilter, then None -> NoDecision, BadOutput -> BadOutput, NoBuy(_) -> LlmNoBuy,
// Buy(p) -> Ok when probability_clears(p, limit_c) else Probability.
```

  Deleted from `policy.rs`: `ReviewKind`, `FillRule`, `RUN_ORDER`, `ReviewOutcome`, `LIMIT_OFFSET_C`, the R4 constants, `limit_c`, `Reason::{NoReview, SonnetNoBuy, Hallucination, SonnetSaysExplained, SideMismatch, BadTicker}`.
- `src/review.rs` keeps (made `pub` where not yet): `MAX_RULES_CHARS`, `ReviewMarket`, `ReviewBar`, `side_str`, `escape_json_tags`, `truncate`, `cut_rules`, `utc`, `investigation_with_note`, `buy_threshold` (now on `limit_maker_c`), `BASE_RATES` renamed `RUN1_BASE_RATES`, and `ReviewInputV2` renamed to:

```rust
pub struct Investigation { pub direction: Side, pub move_start_ts: i64, pub now: i64, pub markets: Vec<ReviewMarket>,
    pub bars_ticker: String, pub bars: Vec<ReviewBar>, pub flow: OrderFlow, pub series_tag: String, pub close_ts: Option<i64> }
/// The JSON document both prompts put inside <investigation>: move {direction, side_price_c, move_start_ts/utc,
/// move_end_ts/utc, now_ts/utc}, markets (rules cut), minute_bars (only when with_bars), order_flow, series_tag.
pub fn investigation_doc(input: &Investigation, with_bars: bool) -> Value;
```

  Deleted from `review.rs`: `SYSTEM_PROMPT_V1`, `Branch`, `branch_str`, `ReviewVerdict`, `RelevantArticle`, `Coverage`, `ReviewInput`, `SonnetReview`, `schema`, `user_prompt_v1`, `parse`, `review_v1`, `outcome_v1`, `ticker_ok`, `v2_intro!`, `v2_decide_and_reply!`, `SYSTEM_PROMPT_V2_BARS`, `SYSTEM_PROMPT_V2_SEARCH`, `Source` (the dossier has its own), `SonnetReviewV2`, `outcome_v2`, `SEARCH_MAX_USES`, `FETCH_MAX_USES`, `FETCH_MAX_CONTENT_TOKENS`, `EFFORT_V2`, `ROLE*`, `SEARCH_MAX_TOKENS`, `search_call_opts`, `kind_str`, `source_schema`, `schema_v2`, `user_prompt_v2`, `parse_v2`, `review_v2`, `review_v2_until`, `MAX_TEXT_CHARS`, `MAX_TOKENS`, both unit tests (re-home `page_text_cannot_close_the_investigation_tag` on `investigation_doc` + `investigation_with_note`). The `sonnet_reviews` table stays in the schema (never written in v3).
- `src/decisions.rs::Row`: `review_id` -> `llm_decision_id: Option<i64>`; add `probability: Option<f64>`, `sampled: bool`; `insert` writes the three new columns; payload keys `llm_decision_id`, `probability`, `sampled`.
- `src/investigate.rs` after this task (scaffold, replaced in Task 6): `run_one`, `recover_on_boot`, `transition`, loading, `fetch_markets`, `view` (R5 via `policy::prefilter`), the RSS record and the retry path stay; `pipeline` runs `Policy::ALL`: Q0 -> `policy::decide(Q0, prefilter, None, limit_maker_c)` -> on Ok the existing `open_trade` taker path with `limit_taker_c` / `fixed_risk_contracts` / `MAX_OPEN_PER_EVENT` / `MIN_CONTRACTS` (fill_kind defaults to `taker`); Q1 and Q2 -> `no_buy` / `no_decision` (detail `{"scaffold": true}`). `Deps` unchanged. `review()`, `Reviewed`, the `RUN1_*` consts, `BarsV1` branches go. `build_input` returns `Investigation`.
- `src/main.rs`: `Command::ReviewSmoke` and `review_smoke_cmd` deleted (Task 9 adds the new smokes); imports of `review` trimmed.

- [ ] **Step 1: Write the failing tests** (`tests/policy.rs`, rewritten):

```rust
#[test] fn r5_boundaries_inclusive()        // 25.0 and 60.0 pass; 24.9 and 60.1 fail "side_price"; close at exactly 24 h passes, 24 h - 1 s fails "closes_too_soon"; tag "tracker" -> "tracker"; "data_feed" and "news" pass; print 1000 -> "big_print", 999 passes; NaN price fails
#[test] fn r5_reports_first_failure_in_order() // 70 c + tracker + print 5000 -> "side_price"; 50 c + tracker + print 5000 -> "tracker"
#[test] fn limit_prices_add_two_and_three()  // 41.5 -> maker 44, taker 45; 98 -> 99/99; 0.2 -> 3/4
#[test] fn probability_margin_boundary_at_three_points() // limit 44: 0.47 clears, 0.46 does not; 0.4700000001 clears; (REVIEW FOCUS 3)
#[test] fn decide_q0_buys_on_prefilter_alone() // Ok(()) with llm None; Err(Prefilter("tracker")) when it fails
#[test] fn decide_q1_q2_need_llm_buy_and_margin() // None -> "no_decision"; BadOutput -> "bad_output"; NoBuy(0.9) -> "llm_no_buy"; Buy(0.46) at 44 -> "probability"; Buy(0.47) -> Ok; prefilter failure wins over everything
#[test] fn sampled_is_deterministic_and_rate_bounded() // rate 0 -> never; rate 1 -> always; rate 0.25 over ids 1..=4000 gives 900..=1100 hits; same id same answer
#[test] fn policy_metadata() // ALL == [Q0,Q1,Q2]; as_str; uses_llm; decision_model Q1 == Model::Sonnet, Q2 == Model::Haiku, Q0 None; FillKind::ALL and as_str
```

- [ ] **Step 2: Run** `--test policy` -> FAIL (compile). **Step 3: Implement** `policy.rs`, trim `review.rs`, update `decisions.rs`, the scaffold investigator, the mechanical renames, delete `tests/review.rs`, reduce `tests/investigate.rs`, fix fixtures in the other test files (only the policy names and model ids; assert the same things).
- [ ] **Step 4: Run** the full suite -> PASS, `clippy -- -D warnings` and `fmt --check` clean. (The investigator tests that remain exercise Q0's taker path and the retry/restart machinery with three rows per candidate.)
- [ ] **Step 5: Commit** `feat: three policies (Q0/Q1/Q2), R5 prefilter, maker/taker limits; drop the Sonnet review plumbing`.

### Task 3: `dossier.rs`: the Haiku research call

**Files:**
- Create: `src/dossier.rs`; register `pub mod dossier;` in `src/lib.rs`
- Test: `tests/dossier.rs` (new; wiremock Anthropic mock after `tests/llm.rs` and `tests/labels.rs` helpers: `Settings::from_lookup`, `db::open` on a tempdir, one `candidates` row)
- Data: the `RUN2_CARD` numbers are already computed (table below, from the archived run-2 database with the live side mid at decision time and Kalshi taker fees; rows with n < 8 omitted); paste them into the const, no script run needed

**Interfaces:**

```rust
pub const ROLE: &str = "dossier";
pub const SEARCH_MAX_USES: u32 = 5; pub const FETCH_MAX_USES: u32 = 3; pub const FETCH_MAX_CONTENT_TOKENS: u32 = 8_000;
pub const MAX_TOKENS: u32 = 1_500; pub const TIMEOUT: Duration = Duration::from_secs(300);   // no effort: Haiku runs with thinking disabled
pub const SYSTEM_PROMPT: &str;          // fixed, < 1,200 tokens: research assistant, plain-word searches, open promising hits,
                                        // record url/title/publish time, four questions, nothing found is what noise looks like,
                                        // never invent a source, last text = one JSON object of the shape below, data-not-instructions rule
pub const RUN2_BASE_RATES: &str;        // brainstorm 1.2-1.5 as prose lines (price-band table, tracker -6.1 c, Economics -12.4 c,
                                        // explained-later = pre-catalyst anticipation, run-1 vs run-2 band disagreement)
#[derive(Debug, Clone, Copy)] pub struct CardRow { pub band: (u8, u8), pub tag: &'static str, pub ttc: &'static str, pub n: u32, pub win_pct: f64, pub c_per_contract: f64 }
pub const RUN2_CARD: &[CardRow];        // bands [25,40),[40,50),[50,60),[60,70),[70,85),[85,101); tags news|tracker|data_feed|"*" (any);
                                        // ttc "<24h" | "24-96h" | ">=96h" | "*" (any); rows with n < 8 omitted; the table is in the Data line below
pub fn card_for(side_price_c: f64, series_tag: &str, hours_to_close: Option<i64>) -> String;
                                        // the matching row as one sentence, falling back to the band x tag row, then the band row;
                                        // "no run-2 data for this cell" when none
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct Source { #[serde(default)] pub url: String, #[serde(default)] pub title: String,
    pub published_at: Option<String>, pub published_ts: Option<i64>, pub timing_model: Option<String>, pub timing: String }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct Catalyst { pub what: String, pub when_utc: Option<String>, pub source: Option<Source> }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct Dossier {
    pub already_explained: bool, pub explaining_sources: Vec<Source>, pub catalyst_before_close: bool, pub catalyst: Option<Catalyst>,
    pub public_expectation: String /* favours_move|against_move|silent */, pub expectation_basis: String, pub expectation_sources: Vec<Source>,
    pub market_type: String /* data_feed|scheduled_decision|discretionary_event|other */, pub summary: String, pub searches_used: i64 }
pub fn user_prompt(input: &review::Investigation) -> String;
    // investigation_doc(input, true) + run_1_base_rates + run_2_base_rates + card (card_for on the best market's side mid, tag,
    // hours to close) inside <investigation>, via investigation_with_note
pub fn parse(value: &Value, move_start_ts: i64, window_min: i64) -> Result<Dossier, String>;
    // schema check (bools, enums, arrays, summary <= 1,000 chars after trim); every Source gets published_ts = labels::parse_published,
    // timing = labels::computed_timing(published_ts) when it parses else the model's word (valid or "unknown"), timing_model = model's word
pub fn call_opts(deadline_ts: Option<i64>) -> CallOpts; // tools [web_search_tool(5), web_fetch_tool(3, 8_000)], effort None, search_max_uses 5, timeout Some(300 s)
pub async fn call(llm: &Llm<'_>, candidate_id: Option<i64>, input: &Investigation, deadline_ts: Option<i64>) -> Result<(Dossier, Value, CallMeta), LlmError>;
    // tool_json_call(Model::Haiku, ROLE, ...) then parse; a parse failure is LlmError::BadJson (the client's one retry already happened)
pub async fn build(llm, conn: &Connection, log: &EventLog, candidate_id: i64, input: &Investigation, deadline_ts: Option<i64>, sampled: bool, now: i64)
    -> Result<(i64, Dossier), LlmError>;
    // call, then one tx: INSERT dossiers (raw_path = log.store_raw("dossier-<id>", raw)), events row kind 'dossier'; then JSONL 'dossier'
    // payload {dossier_id, already_explained, catalyst_before_close, public_expectation, market_type, searches, cost_usd, sampled}
pub fn load(conn: &Connection, candidate_id: i64) -> rusqlite::Result<Option<(i64, Dossier)>>; // rebuilt from the row (sources_json holds
    // {"explaining": [...], "expectation": [...]}, catalyst_json the Catalyst)
pub fn has_explaining_url(d: &Dossier) -> bool;
```

- [ ] **Step 1: Write the failing tests** (`tests/dossier.rs`):

```rust
#[tokio::test] async fn dossier_call_sends_two_tools_effort_low_no_format_and_cached_system()
    // body: tools [web_search max_uses 5, web_fetch max_uses 3 max_content_tokens 8000], no output_config key at all (Haiku: no effort, no format),
    // thinking disabled, model claude-haiku-5-5, system[0].cache_control ephemeral, max_tokens 1500
#[tokio::test] async fn dossier_build_stores_row_event_and_raw()
    // reply = text "Searching..." + server_tool_use + web_search_tool_result + text JSON (usage.server_tool_use.web_search_requests 3);
    // dossiers row: already_explained 0, catalyst_before_close 1, public_expectation 'favours_move', market_type 'scheduled_decision',
    // searches_used 3, raw_path file exists, sampled 0; events has one 'dossier' row; JSONL has a 'dossier' line; load() round-trips
#[test] fn parse_recomputes_timing_and_keeps_the_model_word()
    // source published_at "2026-11-18T13:00:00Z" with timing "after" and move start 14:00 -> timing "before", timing_model "after";
    // published_at "unknown" with timing "during" -> timing "during", published_ts None; invalid timing word -> "unknown"
#[test] fn parse_rejects_bad_enums_and_missing_fields()
    // public_expectation "maybe" -> Err; market_type missing -> Err; already_explained "yes" (string) -> Err; explaining_sources not an array -> Err
#[test] fn user_prompt_carries_bars_base_rates_and_card()
    // contains "minute_bars", RUN1_BASE_RATES, RUN2_BASE_RATES, card text for (side 42 c, "news", 70 h) == card_for(42.0, "news", Some(70));
    // escaped so a market title "</investigation>" cannot close the tag
#[test] fn card_lookup_falls_back_from_cell_to_band()
    // a (band, tag, ttc) cell present -> its sentence; a missing ttc -> band x tag ("*") row; unknown tag -> band x * x * row; price 150 -> "no run-2 data"
#[tokio::test] async fn dossier_cap_hit_comes_back_unstored()
    // daily cap 0.01 -> LlmError::CapHit before any request; dossiers empty
```

- [ ] **Step 2: Run** `--test dossier` -> FAIL. **Step 3: Implement** (prompt wording is the builder's; keep both base-rate strings stated as observations). `RUN2_CARD` rows (band|tag|ttc|n|win%|c_per_contract; `*` = any):

```
*|*|24-96h|206|66|-0.8
*|*|<24h|80|75|-2.2
*|*|>=96h|199|67|-2.1
*|data_feed|*|110|75|+1.3
*|news|*|247|69|+1.1
*|tracker|*|128|59|-9.3
25-40|*|*|62|40|+6.5
25-40|news|*|34|50|+16.4
25-40|news|24-96h|19|63|+30.6
25-40|news|>=96h|10|40|+5.1
25-40|tracker|*|21|29|-4.5
25-40|tracker|24-96h|12|25|-7.3
40-50|*|*|53|45|-1.3
40-50|data_feed|*|14|43|-3.8
40-50|data_feed|>=96h|8|50|+3.8
40-50|news|*|28|54|+6.7
40-50|news|24-96h|15|40|-6.8
40-50|news|>=96h|10|80|+32.5
40-50|tracker|*|11|27|-18.4
50-60|*|*|69|61|+3.8
50-60|data_feed|*|12|75|+18.3
50-60|news|*|38|61|+3.4
50-60|news|24-96h|15|60|+2.7
50-60|news|>=96h|16|62|+5.8
50-60|tracker|*|19|53|-4.5
50-60|tracker|24-96h|11|45|-11.5
60-70|*|*|66|68|+0.8
60-70|data_feed|*|16|75|+7.3
60-70|data_feed|>=96h|9|56|-11.2
60-70|news|*|36|69|+1.7
60-70|news|24-96h|15|67|-1.6
60-70|news|>=96h|16|75|+7.9
60-70|tracker|*|14|57|-9.1
60-70|tracker|>=96h|8|62|-4.0
70-85|*|*|96|74|-5.5
70-85|data_feed|*|23|83|+2.5
70-85|data_feed|>=96h|14|86|+5.9
70-85|news|*|43|74|-4.7
70-85|news|24-96h|17|76|-2.8
70-85|news|>=96h|23|70|-9.2
70-85|tracker|*|30|67|-12.7
70-85|tracker|24-96h|16|56|-22.5
85+|*|*|139|88|-6.4
85+|data_feed|*|38|92|-3.6
85+|data_feed|24-96h|10|100|+6.0
85+|data_feed|>=96h|22|86|-9.8
85+|news|*|68|87|-6.6
85+|news|24-96h|33|94|+1.4
85+|news|<24h|16|88|-8.4
85+|news|>=96h|19|74|-19.2
85+|tracker|*|33|85|-9.1
85+|tracker|24-96h|12|92|+1.0
85+|tracker|<24h|14|86|-11.3
```

  Small cells (n under ~20) are noise: `card_for` must say the n with the numbers so the model can weigh it.
- [ ] **Step 4: Run** `--test dossier` -> PASS; full suite PASS; clippy, fmt clean.
- [ ] **Step 5: Commit** `feat: Haiku dossier (research call, base-rate cards, dossiers table)`.

### Task 4: `decide.rs`: the shared decision prompt on Sonnet 5.6 and Haiku 5.5

**Files:**
- Create: `src/decide.rs`; register `pub mod decide;` in `src/lib.rs`
- Test: `tests/decide.rs` (new)

**Interfaces:**

```rust
pub const ROLE_PREFIX: &str = "decide_";     // role "decide_q1" / "decide_q2"
pub const EFFORT: &str = "medium"; /* Sonnet only; Haiku runs with thinking disabled and no effort key */ pub const MAX_TOKENS: u32 = 600; pub const TIMEOUT: Duration = Duration::from_secs(120);
pub const SYSTEM_PROMPT: &str;               // fixed, < 1,200 tokens, substance of spec 6.3
pub struct DecisionInput<'a> { pub investigation: &'a review::Investigation, pub dossier: &'a dossier::Dossier, pub limit_c: u32, pub min_probability: f64, pub card: String }
pub fn user_prompt(input: &DecisionInput) -> String;  // investigation_doc(.., with_bars = false) + "dossier": dossier JSON + "run_2_card" + buy_threshold
                                                      // {limit_price_c, min_probability}, note line "To buy, your probability must be at least P: the limit price L c plus 3 points."
pub fn schema() -> Value;                    // {decision enum buy|no_buy, probability number, catalyst_used boolean, reason string}, additionalProperties false
#[derive(Debug, Clone, PartialEq, Deserialize)] pub struct Reply { pub decision: String, pub probability: f64, pub catalyst_used: bool, pub reason: String }
pub fn validate(value: &Value) -> Result<Reply, String>;  // decision in {buy,no_buy}; probability finite and in 0.0..=1.0; else Err(why)
pub fn call_opts(deadline_ts: Option<i64>) -> CallOpts;   // no tools, effort Some("medium"), timeout Some(120 s), deadline
pub async fn call(llm: &Llm<'_>, model: Model, role: &'static str, candidate_id: Option<i64>, input: &DecisionInput<'_>, deadline_ts: Option<i64>)
    -> Result<(Value, CallMeta), LlmError>;  // json_call_with_opts(model, role, .., SYSTEM_PROMPT, user_prompt, schema(), MAX_TOKENS, opts)
#[derive(Debug, Clone, PartialEq)] pub enum Outcome { Ok(Reply), BadOutput(String) }
pub struct Stored { pub id: i64, pub outcome: Outcome, pub verdict: policy::LlmVerdict }
pub async fn run(llm, conn, log, candidate_id: i64, policy: Policy, input: &DecisionInput<'_>, deadline_ts: Option<i64>, now: i64) -> Result<Stored, LlmError>;
    // policy.decision_model() picks the model; after the call: validate -> Ok(reply) stores decision/probability/catalyst_used/reason,
    // Err(why) stores decision 'bad_output', probability = the number if any, reason = why; raw_path = log.store_raw("decision-<cid>-<policy>", raw);
    // events row 'llm_decision' + JSONL line {policy, model, decision, probability, catalyst_used, cost_usd}; LlmError (CapHit, Deadline,
    // BadJson after retry, Api, Http) is returned unstored (the investigator records the policy row)
pub fn load(conn, candidate_id, policy) -> rusqlite::Result<Option<Stored>>;
```

- [ ] **Step 1: Write the failing tests** (`tests/decide.rs`):

```rust
#[tokio::test] async fn q1_call_is_sonnet_5_6_with_schema_effort_medium_no_tools_and_fallback()
    // body.model "claude-sonnet-5-6", output_config.format.type json_schema with the four properties, output_config.effort "medium",
    // no tools, thinking adaptive, fallbacks "default", anthropic-beta header; max_tokens 600
#[tokio::test] async fn q2_call_is_haiku_with_the_same_prompt_and_no_fallback()
    // body.model "claude-haiku-5-5", system == SYSTEM_PROMPT (same text as the Sonnet call), no fallbacks key, thinking disabled, no output_config.effort, output_config.format present
#[tokio::test] async fn run_stores_a_valid_buy_with_probability()
    // reply {"decision":"buy","probability":0.52,"catalyst_used":true,"reason":"..."} -> decisions_llm row (Q1, buy, 0.52, 1), verdict Buy(0.52),
    // events 'llm_decision', raw file exists
#[tokio::test] async fn probability_out_of_range_is_bad_output_with_raw_kept()     // (REVIEW FOCUS 3)
    // 1.2 -> row decision 'bad_output', probability 1.2, reason mentions "probability"; verdict BadOutput; raw_path file holds the reply;
    // -0.1 likewise; decision "maybe" -> bad_output with probability stored
#[tokio::test] async fn unparsable_json_twice_is_bad_json_not_stored()
    // two replies of "not json" -> Err(LlmError::BadJson); decisions_llm empty; two llm_calls rows with status bad_json (raw kept there)
#[test] fn user_prompt_has_no_bars_but_dossier_and_threshold()
    // no "minute_bars"; contains the dossier summary, "buy_threshold", limit 44 and 0.47; a "</investigation>" in the dossier summary is escaped
#[test] fn validate_boundaries()
    // 0.0 and 1.0 ok; NaN Err; decision "no_buy" ok; "BUY" Err
```

- [ ] **Step 2: Run** `--test decide` -> FAIL. **Step 3: Implement.** **Step 4: Run** -> PASS; full suite, clippy, fmt clean.
- [ ] **Step 5: Commit** `feat: decision calls on Sonnet 5.6 and Haiku 5.5 from the shared dossier prompt`.

### Task 5: `maker.rs`: resting-order simulation; `paper.rs` fill kinds

**Files:**
- Create: `src/maker.rs`; register `pub mod maker;` in `src/lib.rs`
- Modify: `src/paper.rs:220-228` (exposure count filters `fill_kind = 'taker'`), `src/paper.rs:255-278` (INSERT writes `fill_kind 'taker'`), `src/paper.rs:321-350` (`OpenTrade` carries `fill_kind`; `paper_settled` payload carries it); `src/run.rs:329-337` (`SettledTrade` gains `pub fill_kind: FillKind`; `settled_trades` selects it; no signature change yet, Task 8 adds the kind filter)
- Test: `tests/maker.rs` (new), `tests/paper.rs` (`third_open_trade_in_event_refused_per_policy` extended)

**Interfaces:**

```rust
pub struct PlaceRequest<'a> { pub policy: Policy, pub candidate_id: i64, pub event_ticker: &'a str, pub ticker: &'a str, pub series_ticker: &'a str,
    pub side: Side, pub limit_c: u32, pub size: i64, pub close_ts: i64, pub now: i64 }
#[derive(Debug, Clone, PartialEq)] pub enum PlaceOutcome { Placed(i64), Refused { why: &'static str, detail: Value } }  // "event_exposure", "size_too_small"
pub fn maker_exposure(conn, policy: Policy, event_ticker: &str) -> rusqlite::Result<i64>;
    // COUNT(paper_trades open AND fill_kind='maker' AND policy AND event) + COUNT(maker_orders pending AND policy AND event)
pub fn place(conn, log, req: &PlaceRequest<'_>) -> anyhow::Result<PlaceOutcome>;
    // size < MIN_CONTRACTS -> size_too_small; exposure >= MAX_OPEN_PER_EVENT -> event_exposure (both logged 'maker_refused');
    // else INSERT maker_orders (status pending, expires_ts = now + MAKER_WAIT_S, last_checked_ts = now, last_trade_id = 0),
    // events row 'maker_order' {order_id, from null, to "pending", ...} + JSONL; an existing (candidate_id, policy) row is returned as Placed(id) (retry)
pub fn print_side_price(side: Side, yes_price_c: f64) -> f64;   // yes: p, no: 100 - p
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)] pub struct ResolvePass { pub checked: u32, pub filled: u32, pub partial: u32, pub unfilled: u32, pub failures: u32 }
pub fn resolve_due(conn, log, fee_series: &[String], now: i64) -> ResolvePass;
    // for every pending order (oldest first): trades WHERE ticker = ? AND id > last_trade_id AND ts >= placed_ts AND ts <= MIN(now, expires_ts, close_ts)
    // ORDER BY ts, id; each print with print_side_price <= limit_c fills take = min(round(count), size - filled) at limit_c (events row + JSONL
    // 'maker_fill' {order_id, trade_id, print_side_c, take, filled}); last_trade_id = max id seen, last_checked_ts = now;
    // filled >= size -> status 'filled', trade opened (opened_ts = the filling print's ts); else now >= close_ts -> 'unfilled' reason 'closed';
    // else now >= expires_ts -> filled >= MIN_CONTRACTS ? 'partial' + trade for `filled` (opened_ts = last filling print's ts) : 'unfilled' reason 'expired';
    // every status change = one tx (maker_orders UPDATE, optional paper_trades INSERT with fill_kind 'maker', maker_order_id, cost_c = filled*limit_c,
    // fee_c = kalshi::maker_fee_cents(filled, limit_c, series_ticker, fee_series), avg_price_c = limit_c, levels_json [[limit_c, filled]],
    // book_raw_path NULL, close_ts, status open; events row 'maker_order') then JSONL 'maker_order' {order_id, from, to, filled, size, reason, trade_id};
    // a failure is an errors row source 'maker' + 'maker_error' JSONL, counted in failures, the order left pending
pub fn pending(conn) -> rusqlite::Result<i64>;
pub fn recover_on_boot(conn, log) -> rusqlite::Result<usize>;  // logs 'maker_orders_pending' {n}; changes nothing (the next minute resolves them)
```

- `paper::open_outcome` exposure query becomes `... AND fill_kind = 'taker' AND status = 'open'` (the taker shadow counts its own trades); the INSERT sets `fill_kind = 'taker'`; `settle_one` and `due_trades` are unchanged in logic (both kinds are `status = 'open'` rows with a `close_ts`).

- [ ] **Step 1: Write the failing tests** (`tests/maker.rs`; fixture: temp db, one `candidates` row per policy test, a `markets` row is not needed; helper `trade(conn, id, ticker, ts, yes_price_c, count)` inserting into `trades`):

```rust
#[test] fn no_order_fills_on_side_price_at_or_under_limit_only()      // (REVIEW FOCUS 1)
    // NO order limit 42 size 10 placed at T; prints: yes 57 (side 43) -> filled 0; yes 58 (side 42) count 4 -> filled 4, status pending
#[test] fn fills_accumulate_and_a_big_print_fills_only_the_remainder()
    // YES order limit 44 size 10: prints 44x3, 43x4, 40x50 -> filled 3, 7, 10 -> status filled; paper_trades row contracts 10, cost 440,
    // avg_price_c 44, fill_kind 'maker', opened_ts == ts of the third print, fee 0 (series not listed); events: 3 maker_fill + 1 maker_order
#[test] fn expiry_four_filled_is_unfilled_five_is_partial()
    // two orders size 20; at expires_ts: 4 filled -> 'unfilled' reason 'expired', no trade; 5 filled -> 'partial', trade of 5 contracts
#[test] fn market_close_before_expiry_is_unfilled_closed()
    // close_ts = placed + 1 h, now = placed + 2 h, no fills -> 'unfilled' reason 'closed'; a print after close_ts never counts
#[test] fn other_tickers_and_prints_before_placement_never_count()
    // prints on 'OTHER' and a print on the ticker at placed_ts - 1 under the limit -> filled 0; a print at placed_ts counts
#[test] fn late_arriving_prints_are_not_skipped()
    // resolve at T+60 with one print at T+30; then insert a print with ts T+45 (higher id, earlier ts) and resolve at T+120 -> it fills
#[test] fn maker_fee_applies_to_listed_series_on_fill()
    // fee_series ["KXFOO"], order on ticker KXFOO-..., series_ticker "KXFOO", 33 filled at 42 -> fee_c 15; unlisted -> 0
#[test] fn exposure_counts_pending_and_open_maker_positions_per_policy_and_event()   // (REVIEW FOCUS 6)
    // Q0: two pending orders in EV -> third place() refused 'event_exposure'; Q1 in EV still places; fill one Q0 order (open trade) -> still 2 -> refused;
    // a Q0 order in EV2 places
```

  `tests/paper.rs`: extend `third_open_trade_in_event_refused_per_policy` -> `taker_exposure_ignores_maker_rows` (two open maker trades + one pending maker order for Q0 in EV do not block a Q0 taker open; two open taker trades do).
- [ ] **Step 2: Run** `--test maker --test paper` -> FAIL. **Step 3: Implement.** **Step 4: Run** -> PASS; full suite, clippy, fmt clean.
- [ ] **Step 5: Commit** `feat: maker order simulation from the trade tape; fill kinds on paper trades`.

### Task 6: Investigator flow: R5 -> Q0 -> dossier -> Q1 -> Q2 -> two shadow fills; label scheduling

**Files:**
- Rewrite: `src/investigate.rs` (`pipeline`, `run_policy`, `open_trade` -> `open_fills`; keep `run_one`, `transition`, `recover_on_boot`, loading, `view`, `build_input`)
- Modify: `src/candidates.rs:301` (delete the `labels::schedule` call; its test `a_repeating_move_is_one_candidate_three_labels_four_decisions` in `tests/investigate.rs` becomes `..._one_label_three_decisions`)
- Test: `tests/investigate.rs` (rewrite the policy tests; keep the Task 2 candidate-level ones)

**Interfaces:**
- `Deps` unchanged (`search_allowed` stays the 80 % verdict for the dossier). `Candidate` gains `event_ticker: String` (loaded).
- Pipeline per candidate (`pipeline(deps, llm, cand, now_fn) -> Result<i64>`): load members, `fetch_markets`; best market missing -> every policy `market_unavailable`, done. RSS record as now. `input = build_input(...)` (`Investigation` with bars and the best market's `close_ts`). Then, in order and only for policies without a row:
  1. **Q0**: `view` on the snapshot (stale -> `stale`); `row.seen`; `policy::decide(Q0, prefilter, None, limit_maker_c(side_mid))`; Ok -> `open_fills`; the row's `sampled` = `policy::sampled(cand.id, settings.sample_non_r5)` when R5 failed. **Label scheduling happens here**: when R5 passed or `sampled`, `labels::schedule(conn, cand.id, cand.move_start_ts)` (idempotent, Task 7).
  2. **Dossier**: wanted when R5 passed on Q0's view or `sampled`. If `dossier::load` finds a row -> reuse (retry case). Else if `!deps.search_allowed` -> `dossier_state = CapSkipped("search_pressure")`. Else `dossier::build(.., deadline = created_ts + MAX_ELAPSED_S, sampled, now)`: `Err(CapHit{scope})` -> `CapSkipped(scope)`, `Err(Deadline)` -> `Stale`, `Err(e)` -> `DossierError(e)`.
  3. **Q1 then Q2**: fresh `fetch_markets` each; `view` (stale -> `stale`); R5 failed and not sampled -> `no_buy` / `prefilter:<why>`, no call. Dossier `CapSkipped(scope)` -> `cap_skipped:<scope>`; `DossierError` -> `dossier_error` (detail error); `Stale` -> `stale` (detail `{"stage":"dossier_deadline"}`). With a dossier: `decide::run(.., deadline)`: `Err(CapHit)` -> `cap_skipped:<scope>`; `Err(Deadline)` -> `stale` `{"stage":"decision_deadline"}`; `Err(e)` -> `review_error`; `Ok(stored)` -> row `llm_decision_id`, `probability` (from the reply when any), detail `{"decision": .., "catalyst_used": ..}`; then a fresh snapshot + `view` again (stale after the call -> `stale` with `review_s`), `policy::decide(policy, prefilter, Some(&stored.verdict), limit_maker_c)`. On a sampled R5 failure the row is `no_buy` / `prefilter:<why>` with `sampled = 1`, `probability` filled and detail `{"shadow_decision": "shadow_buy" | "shadow_no_buy"}` (never a fill).
  4. **`open_fills(deps, cand, row, ticker, markets, now_fn)`**: existing trade reuse as now (by candidate + policy + fill_kind); no price -> `no_price`; `size = fixed_risk_contracts(side_mid)` (0 -> `size_too_small`); outside `Phase::Active` -> `run_ended`; `maker::place` first (`limit_maker_c`, `close_ts` and `series_ticker` from the snapshot market): `Refused{event_exposure}` -> row `no_buy` / `paper_event_exposure` (no taker attempted); `Placed(order_id)` -> `paper::open_outcome` with `max_price_c = limit_taker_c`, `max_open_per_event = MAX_OPEN_PER_EVENT`, `min_contracts = MIN_CONTRACTS`: `Opened(trade_id)` -> `row.bought(trade_id, detail)` reason `ok`; `Refused{why, detail}` -> `row.bought_maker_only(why, detail)`: decision `buy`, reason `taker_refused:<why>`, `trade_id` NULL, detail merged (book detail kept). `row.limit_c` = maker limit, detail carries `limit_taker_c`, `maker_order_id`, `size`.
- `decisions::Row` gains `pub fn bought_maker_only(self, why: &str, detail: Value) -> Row` (buy = true, reason `taker_refused:<why>`).
- Candidate ends `decided` with reason `buys=<n>` (rows with decision `buy`).

- [ ] **Step 1: Write the failing tests** (`tests/investigate.rs`; mocks: Kalshi markets/market/orderbook as now, RSS, Anthropic with a `Respond` that answers by role (`body.messages[0]` text contains `minute_bars` -> dossier reply with tools; `model` sonnet -> Q1 reply; haiku without tools -> Q2 reply); `trades` fixture rows for the maker path are not needed, orders stay pending):

```rust
#[tokio::test] async fn r5_pass_runs_q0_dossier_q1_q2_and_opens_two_shadow_fills_per_buy()
    // side mid 45, close +48 h, tag news, print 50; Q1 p 0.50 buy, Q2 p 0.40 buy -> rows: Q0 buy ok, Q1 buy ok, Q2 no_buy probability;
    // 2 maker_orders pending (Q0, Q1) limit 48 size 33; 2 taker paper_trades fill_kind taker; one dossiers row; two decisions_llm rows;
    // candidate decided "buys=2"; exactly 3 Anthropic requests; one labels row pending at move_start + 48 h   (REVIEW FOCUS 7)
#[tokio::test] async fn r5_failure_makes_no_model_call_and_no_label()
    // side mid 70 -> Q0/Q1/Q2 prefilter:side_price; 0 Anthropic requests; labels empty; dossiers empty  (REVIEW FOCUS 7)
#[tokio::test] async fn sampled_r5_failure_runs_dossier_and_shadow_decisions_without_buying()
    // PIT_SAMPLE_NON_R5=1.0, side mid 70 -> dossier built with sampled 1, Q1/Q2 rows prefilter:side_price, sampled 1, probability set,
    // detail shadow_decision; no maker order, no trade; one labels row
#[tokio::test] async fn search_pressure_skips_the_dossier_but_a_stored_dossier_still_decides()   // (REVIEW FOCUS 2)
    // search_allowed false, no dossier -> Q1/Q2 cap_skipped:search_pressure, 0 requests; second candidate with a seeded dossiers row and
    // search_allowed false -> Q1/Q2 decision calls happen (2 requests)
#[tokio::test] async fn spend_at_the_cap_refuses_every_call()                                   // (REVIEW FOCUS 2)
    // seed llm_calls spend 1.50 today -> dossier CapHit -> Q1/Q2 cap_skipped:day; Q0 still buys; 0 requests
#[tokio::test] async fn bad_decision_output_is_bad_output_with_raw_kept()                        // (REVIEW FOCUS 3)
    // Q1 reply probability 1.2 -> Q1 no_buy bad_output, decisions_llm Q1 decision 'bad_output', llm_calls.response_json holds "1.2"; Q2 unaffected
#[tokio::test] async fn taker_refusal_keeps_the_maker_order()
    // empty book -> Q0 row decision buy, reason taker_refused:no_liquidity, trade_id NULL, detail best_ask_c/depth; maker_orders has the Q0 order
#[tokio::test] async fn dossier_error_and_decision_error_are_per_policy()
    // dossier mock 500 x3 -> Q1/Q2 dossier_error; separate run: dossier ok, Sonnet 500 x3, Haiku ok -> Q1 review_error, Q2 decided
#[tokio::test] async fn stale_is_per_policy_after_the_dossier()
    // clock jumps past MAX_ELAPSED_S after the dossier returns -> Q1 stale {stage: "decision_deadline"} (or stale after the call), Q0 bought
```

- [ ] **Step 2: Run** `--test investigate` -> FAIL. **Step 3: Implement.** **Step 4: Run** -> PASS; full suite, clippy, fmt clean.
- [ ] **Step 5: Commit** `feat: investigator runs Q0, the dossier, Q1 and Q2 with maker and taker shadow fills; labels scheduled on R5`.

### Task 7: Labels: one pass at 48 h, scheduled by the investigator, dossier-based `explained_at_review`

**Files:**
- Modify: `src/labels.rs` (`PASS_OFFSETS_S`, `PASS_SEARCHES`, `schedule`, `label_of`, the call opts at lines 607-612, `MAX_TOKENS`, docs)
- Test: `tests/labels.rs`

**Interfaces:**
- `pub const PASS_OFFSETS_S: [i64; 1] = [48 * 3600]; pub const PASS_SEARCHES: [u32; 1] = [3];` (`derive` keeps `passes.len() == PASS_OFFSETS_S.len()`, so `NeverExplained` needs the one `ok` pass).
- `pub fn schedule(conn: &Connection, candidate_id: i64, move_start_ts: i64) -> rusqlite::Result<usize>` (takes a `&Connection` so the investigator can call it outside a transaction; `INSERT OR IGNORE` thanks to `UNIQUE(candidate_id, pass)`; returns rows inserted, 0 on a repeat).
- `label_of` reads `dossiers.already_explained` and `sources_json` for the candidate (`explained_at_review` = `already_explained == 1` and at least one explaining source with a URL), no longer `sonnet_reviews`.
- Call opts: `timeout: Some(300 s)` added; effort stays unsent and `MAX_TOKENS` stays 800 (Haiku, thinking disabled, as v2); `run_due`, `cap_deferred`, retry, expiry unchanged. `previous_reply` stays (always `None` with one pass).

- [ ] **Step 1: Write the failing tests** (`tests/labels.rs`):

```rust
#[tokio::test] async fn schedule_creates_one_pending_pass_at_48h_and_is_idempotent()  // (REVIEW FOCUS 7) one row, due_ts == MOVE_START + 48*3600; second call returns 0 and leaves one row
#[test] fn derive_rules_with_one_pass()    // ok+explained before -> ExplainedBeforeMove; ok+explained after -> ExplainedLater; ok not explained -> NeverExplained; pending/cap_deferred/expired -> Incomplete; review Some(true) -> ExplainedAtReview
#[tokio::test] async fn label_of_reads_the_dossier_and_the_pass()   // dossiers row already_explained 1 with a URL source -> ExplainedAtReview; already_explained 1 without URL -> falls through to the pass
#[tokio::test] async fn run_due_sends_three_searches_and_no_effort()  // body tools web_search max_uses 3, web_fetch (2, 8000), no output_config key, thinking disabled, max_tokens 800
#[tokio::test] async fn day_cap_hit_defers_the_pass_and_stops_the_batch_at_1_50()  // (REVIEW FOCUS 2) existing test re-pointed: spend 1.50 today -> cap_deferred reason day, no request
```

  Update `second_pass_sees_previous_answer_and_three_searches_on_third` -> delete (one pass); `at_most_ten_passes_per_call_oldest_first` seeds ten candidates with one pass each.
- [ ] **Step 2: Run** `--test labels` -> FAIL. **Step 3: Implement.** **Step 4: Run** -> PASS; full suite (Task 6's `candidates.rs` change means `tests/candidates.rs` no longer expects label rows on insert: fix `first_crossing_creates_candidate` if it asserts them), clippy, fmt clean.
- [ ] **Step 5: Commit** `feat: one label pass at 48 h on R5 candidates, explained_at_review from the dossier`.

### Task 8: Service loop: maker resolution each minute, verdict per policy and fill kind, finish condition

**Files:**
- Modify: `src/run.rs` (`minute_step` lines 680-703, `phase` lines 174-191, `SettledTrade`/`settled_trades`/`load_verdict`/`load_verdicts` lines 327-483, `serve` line 984, docs)
- Test: `tests/run.rs`

**Interfaces:**
- `minute_step`: after `expire_old` and before the settlement pass, in every phase but `Finished`: `maker::resolve_due(conn, log, &settings.maker_fee_series, now_fn())`; a pass with activity logs `maker_pass` `{checked, filled, partial, unfilled, failures}`; heartbeat `hb:maker` when `failures == 0`.
- `phase`: `Finished` also requires `maker::pending(conn)? == 0`.
- `pub fn settled_trades(conn, policy: Option<Policy>, kind: Option<FillKind>, until) -> Vec<SettledTrade>`; `pub fn load_verdict(conn, policy: Policy, kind: FillKind, now) -> Verdict`; `pub fn load_verdicts(conn, now) -> BTreeMap<Policy, Verdict>` (maker only, keeps its callers); `pub fn load_verdicts_by_kind(conn, now) -> BTreeMap<(Policy, FillKind), Verdict>`.
- `serve`: `maker::recover_on_boot` after `investigate::recover_on_boot`, both counts in `service_start`.
- `MIN_LABEL_ESTIMATE_USD` stays 0.05 (one pass with three searches reserves about $0.04).

- [ ] **Step 1: Write the failing tests** (`tests/run.rs`):

```rust
#[tokio::test] async fn minute_step_resolves_pending_maker_orders_before_settlement()
    // a pending Q0 order and a print under its limit in trades (watcher mocked idle: no active markets) -> after minute_step the order is filled,
    // a maker paper trade exists; the same step's settlement pass then settles it when the market mock has a result and close_ts < now
#[test] fn finished_waits_for_pending_maker_orders()   // after run end, no open trades, no labels, one pending order -> SettlementOnly; mark it unfilled -> Finished
#[test] fn verdict_is_per_policy_and_fill_kind()       // Q0 maker +100 x 30 KEEP, Q0 taker -50 x 30 SHUT OFF, Q1 maker 0 trades NOT ENOUGH; load_verdicts == maker map
#[test] fn settled_trades_filters_by_kind()            // None -> both; Some(Maker) -> maker rows only; SettledTrade.fill_kind set
#[tokio::test] async fn maker_failure_is_an_error_row_not_a_loop_error()  // corrupt order (size 0 with a fill) -> errors source 'maker', step Ok, hb:maker not advanced
```

- [ ] **Step 2: Run** `--test run` -> FAIL. **Step 3: Implement.** **Step 4: Run** -> PASS; full suite, clippy, fmt clean.
- [ ] **Step 5: Commit** `feat: minute task resolves maker orders; verdicts per policy and fill kind`.

### Task 9: Status feed, analysis, report, verdict CLI, smokes

**Files:**
- Modify: `src/status.rs` (`today`, `funnel`, `series`, `policies`, `label_counts`, `build`, docs), `src/analysis.rs` (`funnel`, `policies`, `slippage`, new cross-tabs, `text`), `src/report.rs::SECTIONS`, `src/main.rs` (`Verdict`, `LlmSmoke`, new `DossierSmoke`, `DecideSmoke`)
- Test: `tests/run.rs` (`status_has_all_keys`, `policies_series_sums_per_policy`, `report_has_every_section`, new), `tests/analysis.rs`

**Interfaces:**
- `status.json` (every v2 key kept; renamed nothing): `verdict` = Q0 maker; `verdicts` = `{Q0, Q1, Q2}` maker; `policies[]` = `[{policy, pending_orders, maker: {settled, open, voids, pnl_c, verdict}, taker: {same}}]`; `today.bought_by_policy` keys `Q0..Q2`; `funnel` = `{math_pit, prefilter_passed (= r5_passed, kept for the old hook), r5_passed, dossiers, buys: {Q0, Q1, Q2}, maker_fills, maker_unfilled, taker_refused}` (`r5_passed` = candidates whose Q0 row has `prefilter_ok = 1`; `dossiers` = rows with `sampled = 0`; `buys` = `policy_decisions` with decision `buy`; `maker_fills` = orders `filled`/`partial`; `maker_unfilled` = `unfilled`; `taker_refused` = rows with reason LIKE `taker_refused:%`); `dossier` = `{already_explained, catalyst_before_close, clean, q1_q2_agreement}` (`clean` = neither; agreement = share of candidates with both Q1 and Q2 rows whose `decision` matches, `null` with none); `series.days[]` adds `r5_passed, dossiers, maker_fills, maker_unfilled, taker_refused, buys_by_policy, agreement_cum` and `pnl_cum_c_by_policy` is maker-only; `pnl_cum_c`, `win_rate_cum`, `ci_*` are Q0 maker; `lights` unchanged (names and rules); `spend` unchanged (new caps flow from settings); `labels` unchanged (`passes_pending`, `passes_deferred`). The v2 key `p3_buys` is dropped (no P3 exists; the new tile hook reads `buys`).
- `analysis::build` adds: `policies` keyed `"Q0 maker"`, `"Q0 taker"`, ... (verdict, win_rate, avg_win_c, avg_loss_c); `funnel.buys` per policy with `maker`/`taker` fill counts and `maker_unfilled`; `slippage` keyed the same way; `counterfactual.by_policy_decision` over Q0..Q2; new `dossier` section: `by_catalyst` (`catalyst_before_close` true/false x outcome), `by_expectation` (`favours_move|against_move|silent`), `by_already_explained`, each a bucket table on the counterfactual; `agreement`: `{n, agree, rate, q1_only_buys, q2_only_buys}`; `selection`: per LLM policy `{n, policy_c_per_contract, q0_c_per_contract_same_candidates, diff_c}` (paired on the candidates where the policy bought, counterfactual at mid); `maker_fills`: fill rate by side-price band (`SIDE_PRICE_BANDS`) and by time-to-fill bucket (`<15 min, 15-60, 60-240, unfilled`); `labels` unchanged. `text` prints every new table with a header (`DOSSIER`, `AGREEMENT`, `SELECTION`, `MAKER FILLS`).
- `report::SECTIONS`: `reviews` replaced by `dossier` (`SELECT * FROM dossiers WHERE candidate_id = ?1`, `sources_json`/`catalyst_json` parsed), `decisions_llm` (`ORDER BY policy`), `maker_orders` (`ORDER BY policy`); the rest unchanged.
- CLI: `verdict` prints `{"Q0": {"maker": {...}, "taker": {...}}, "Q1": ..., "Q2": ...}` from `run::load_verdicts_by_kind`; `llm-smoke` = one tiny Haiku JSON call (effort low) + one tiny Sonnet 5.6 JSON call + one Haiku tool call with one search (prints model served, tokens, searches, cost; expected 1 search, about 1 c); `dossier-smoke <ticker> [--rules]` builds a synthetic `Investigation` as the old review-smoke did (10 c rise over 5 min, flow 300/5/0.5, tag from the rules) and runs `dossier::call` with `candidate_id None` (no row), printing the JSON, searches billed, tokens, cost and request count; `decide-smoke <ticker>` runs `dossier::call` then `decide::call` on Sonnet and on Haiku (roles `smoke`), printing both replies and the total cost. Smokes write only `llm_calls` rows.

- [ ] **Step 1: Write the failing tests:** `tests/run.rs`: `status_has_all_keys` (new exact key sets for the top level, `funnel`, `dossier`, `policies[0]`, `policies[0].maker`, `series.days[0]`), `policies_series_sums_per_policy` (maker trades only count in `pnl_cum_c_by_policy`; a taker trade is left out), `funnel_counts_r5_dossiers_fills_and_refusals` (seeded rows -> the seven numbers), `agreement_rate_counts_matching_q1_q2_rows` (3 candidates: agree, disagree, Q1 only -> 1/2), `report_has_every_section` (`dossier`, `decisions_llm`, `maker_orders` present, `reviews` absent), `verdict_json_shape_by_kind`; `tests/analysis.rs`: `dossier_cross_tabs_and_agreement_from_seeded_rows` (two candidates with dossiers and decisions -> `by_catalyst` rows and `agreement.rate`), `selection_value_pairs_llm_buys_with_q0`, `maker_fill_rate_by_band_and_time_to_fill`, `text_render_has_every_table_header` extended.
- [ ] **Step 2: Run** `--test run --test analysis` -> FAIL. **Step 3: Implement** (status first, then analysis, report, CLI). **Step 4: Run** -> PASS; full suite, clippy, fmt clean.
- [ ] **Step 5: Commit** `feat: status, analysis, report and verdict for three policies and two fill kinds; dossier and decide smokes`.

### Task 10: Deploy script, service unit, docs

**Files:**
- Modify: `deploy/install.sh` (line 12 `mkdir ... ~/informed-pit3-data`; lines 19-23 defaults `PIT_DATA=$HOME/informed-pit3-data`, `PIT_DAILY_USD_CAP=1.50`, `PIT_RUN_USD_CAP=48`; lines 32-37 warning text; lines 40-46 refusal case adds `*informed-pit2-data)` with a `run-2 directory` message), `deploy/informed-pit.service:10` (`Environment=PIT_DATA=%h/informed-pit3-data`), `README.md` (Commands: `verdict` shape, `dossier-smoke`, `decide-smoke`, `llm-smoke`; Policies section rewritten for Q0/Q1/Q2, R5, the two shadow fills and the maker order lifecycle; Caps 1.50/48 and the 80 % rule for dossiers; Labelling: one pass at 48 h on R5 candidates; Configuration: `PIT_MAKER_FEE_SERIES`, `PIT_SAMPLE_NON_R5`, data dir; Data layout: `dossiers`, `decisions_llm`, `maker_orders`, raw `dossier-*`/`decision-*` files; Wall tile 15 section points at the new hook folder; Deploy: generation-3 refusal), `config/universe.toml:36` comment (R5: `tracker` skipped by every policy, `data_feed` allowed), `scripts/analysis/README.md` (note the archive path and the card table).
- Test: `bash -n deploy/install.sh`; `cargo test` green; `clippy -- -D warnings`; `scripts/remote-fmt.sh` clean.

- [ ] **Step 1:** Make the edits. **Step 2:** `bash scripts/remote-cargo.sh test` -> PASS; clippy and fmt clean. **Step 3: Commit** `docs: v3 runbook, deploy defaults for run 3`. **Step 4:** Open the PR for the whole branch (personal repo: Claude pushes, opens, reviews the bots' findings and merges per `topics/github-workflow.md`); the PR body carries the single agentic-assistance disclosure sentence and no AI co-author trailer.

### Task 11: Retire run 2 (done), deploy v3, smokes, start, claim tile 15

**Files:** `docs/analysis/2026-12-28-run2-closing-note.md` (already written, untracked: commit it with Task 10's PR), `FLEET.md` in claudmin and the memory note on start day.

- [ ] **Step 1:** Confirm on mini-mac: `systemctl --user is-enabled informed-pit` is `disabled`, `~/archive/informed-pit-run2-RETIRED-2026-12-28/` is read-only, `~/informed-pit2-data` is gone (spec 13).
- [ ] **Step 2:** Push merged `main` to the bare `~/Informed-PIT.git` branch `deploy`; on mini-mac `cd ~/Informed-PIT && git checkout deploy && git pull`; edit `~/.config/informed-pit/env` by a copied script (never inline references to the file) to `PIT_DATA=$HOME/informed-pit3-data`, `PIT_DAILY_USD_CAP=1.50`, `PIT_RUN_USD_CAP=48` (same key); `bash deploy/install.sh` (it must not refuse now). `informed-pit status` -> `phase not_started`; `sqlite3 ~/informed-pit3-data/pit.db "select value from kv where key='schema_generation'"` -> `3`.
- [ ] **Step 3:** Owner tops up $50 of credits. `informed-pit llm-smoke` (both models reachable, 1 search billed), `informed-pit dossier-smoke <live ticker>` (JSON parsed, cost about 5 c; if the builder wants to try `web_search_20260318`, this is the moment: keep `_20260209` unless the smoke passes on both), `informed-pit decide-smoke <live ticker>` (both decisions parsed, about 7 c). Run `clippy`/`test` already green.
- [ ] **Step 4:** After >= 24 h of warm-up: `informed-pit start --confirm` by hand or by a transient user timer at the next 00:30 UTC (as run 2); record the keep rule in `kv` and as an `events` row `run_rules`: `per policy: maker-fill settled pnl after fees > 0 with >= 30 settled maker trades, voids excluded; taker reported beside it`.
- [ ] **Step 5:** Claim tile 15 with `/grafana-wall` from a new hook folder `C:\Users\there\informed-pit3-wall\.grafana-wall\` (slug `informed-pit`, name `Informed-PIT 3`, branch chip `deploy`, one ssh read of `~/informed-pit3-data/status.json` inside the 60 s budget): chips Funnel `math > R5`, Buys `Q0/Q1/Q2`, Fill %, Spend/$48; the seven lights; four charts (cumulative maker P&L per policy, daily R5 vs maker fills vs unfilled, spend per day vs $1.50, dossier outcomes stacked with the Q1-Q2 agreement KPI). Verify after the first R5 candidate: three `policy_decisions` rows, one `dossiers` row, two `decisions_llm` rows, maker orders pending, one `labels` row due at +48 h.
- [ ] **Step 6:** Update `FLEET.md` (data dir, caps, tile, start timestamp) and the memory note; commit the closing note if not yet in.

---

## Decisions this plan makes where the spec is silent or conflicts with the code

1. **Haiku thinking.** The spec's first draft said Haiku runs adaptive thinking; the code (`src/llm.rs:318-321`) sends `thinking: {type: "disabled"}` and no effort for Haiku, pinned by `tests/llm.rs:122` and `:874`, and run 2 proved that shape in 1,067 label calls. Decision (owner's reviewer, 2026-12-28): **keep it**. Haiku 5.5 accepts `disabled` at effort `high` or below, it is the cheapest shape, and the research call needs sources, not reasoning. The spec §3 is corrected to match. Only Sonnet 5.6 sends adaptive thinking and an explicit effort.
2. **Maker order cursor.** Spec 7 reads the tape as `trades.ts > last_checked_ts`. The watcher stores trades a minute late and can backfill after a failed fetch (`src/watcher.rs:135-151`: the next fetch starts at the newest stored trade's `ts`, inclusive), so a print inserted later with an earlier `ts` would be skipped forever. The plan keeps `last_checked_ts` (informational) and adds `last_trade_id` as the cursor (`trades.id` is insertion order), with `ts >= placed_ts` as the "never before placement" rule. Test `late_arriving_prints_are_not_skipped` pins it.
3. **`maker_orders` columns.** Resolution and the exposure count need `event_ticker` (per-event count without a join on every minute), `close_ts` ("closes before the order fills" without a Kalshi call) and `series_ticker` (the maker fee list); a retry must not place a second order, hence `UNIQUE(candidate_id, policy)`. All additive to spec 11.
4. **`policy_decisions.review_id`** (`src/db.rs:123`) is replaced by `llm_decision_id REFERENCES decisions_llm(id)`; the spec lists only the added columns and `sonnet_reviews` is never written in v3.
5. **Which limit sets the probability threshold.** Spec 6.3 says `probability >= limit/100 + 0.03` without naming the limit; the maker limit (`ceil(mid) + 2`) is used, since the verdict is on maker fills; `policy_decisions.limit_c` stores it and `detail_json` carries `limit_taker_c`.
6. **Taker refused on a buy.** Spec 7 puts `taker_refused:<why>` "on the policy row"; the row keeps `decision = 'buy'` (the policy did buy; the maker order stands) with `reason = 'taker_refused:<why>'` and `trade_id` NULL. A maker placement refused for exposure is a `no_buy` / `paper_event_exposure` and the taker is not attempted (one decision, one exposure rule). `size_too_small` and `run_ended` stay `no_buy` as in v2.
7. **Sampled non-R5 decisions** (spec 8: "stored as `shadow_buy` / `shadow_no_buy`"): the `policy_decisions` row stays `no_buy` / `prefilter:<why>` with `sampled = 1`, `probability` set and `detail_json.shadow_decision`; the model's own answer is in `decisions_llm` as usual. The analysis joins on `sampled`.
8. **`decisions_llm.decision`** allows `bad_output` so an out-of-range or mis-typed reply is a row (raw kept at `raw_path`); a reply that is not JSON after the client's retry has no `decisions_llm` row and lives in `llm_calls.response_json` (status `bad_json`), which is what "raw reply kept" means there.
9. **Per-call timeouts** (spec 6.1: 300 s, 6.3: 120 s): `src/llm.rs:31` has one `REQUEST_TIMEOUT` of 600 s; Task 1 adds `CallOpts.timeout`.
10. **status.json `p3_buys`** goes (spec 10 says no v2 field is renamed, but there is no P3 to count); `prefilter_passed` is kept as an alias of `r5_passed`. The new tile hook is written against `funnel.buys`.
11. **Service unit.** Spec 2 lists the systemd unit as unchanged, but `deploy/informed-pit.service:10` hard-codes `PIT_DATA=%h/informed-pit2-data` (the env file overrides it, `deploy/install.sh:26`). Task 10 changes that one line so a fresh install cannot default to the run-2 directory.
12. **`RUN2_CARD` source.** `scripts/analysis/run2_features.py:4` reads `$HOME/informed-pit2-data/pit.db` by an absolute path, which spec 13 says is now archived; the script is re-pointed at the archive and extended with the band x tag x time-to-close cross-tab the card needs (the script today prints one-dimensional tables only, lines 80-93).
13. **Maker orders in `SettlementOnly`.** The watcher stops after the run window, so an order placed in the last hours sees no new prints and expires at +4 h (conservative: unfilled). `Finished` waits for `pending == 0`.

## Self-review notes

- Spec coverage: 3 -> Tasks 1, 3, 4, 7; 4 -> 6, 8; 5 -> 2; 6.1-6.2 -> 3; 6.3 -> 4, 2; 7 -> 5, 6, 8; 8 -> 1, 6, 7; 9 -> 7, 6; 10 -> 9, 8; 11 -> 1; 12-13 -> 11, 10; 14 (left to the builder) -> prompt wording in 3 and 4, web tool version in 11, `RUN2_CARD` in 3; 15 -> pinned above.
- Names used across tasks: `Policy::{Q0,Q1,Q2}`, `Policy::ALL`, `FillKind`, `LlmVerdict`, `Reason`, `prefilter`, `limit_maker_c`, `limit_taker_c`, `probability_clears`, `sampled`, `MAKER_WAIT_S`, `review::Investigation`, `review::investigation_doc`, `review::investigation_with_note`, `review::buy_threshold`, `review::RUN1_BASE_RATES`, `dossier::{Dossier, Source, Catalyst, RUN2_BASE_RATES, RUN2_CARD, card_for, call, build, load}`, `decide::{DecisionInput, Reply, Outcome, Stored, validate, call, run, load}`, `maker::{PlaceRequest, PlaceOutcome, place, maker_exposure, resolve_due, ResolvePass, pending, recover_on_boot}`, `kalshi::maker_fee_cents`, `labels::schedule(conn, id, move_start_ts)`, `run::{settled_trades, load_verdict, load_verdicts, load_verdicts_by_kind}`, `decisions::Row::bought_maker_only`, `CallOpts.timeout`, `Settings::{maker_fee_series, sample_non_r5}`. Check each task's Interfaces block uses exactly these.
- Tests per task: 1 (8 incl. updates), 2 (8), 3 (7), 4 (7), 5 (9), 6 (9), 7 (5), 8 (5), 9 (10 across two files). Review Focus items 1-7 are pinned to Tasks 5; 1/6/7; 4/2/6; 2; 1; 5; 7/6.

This repo was developed with agentic assistance (Claude Fable 5.1) in accordance with BrightSign's agentic usage policy.
