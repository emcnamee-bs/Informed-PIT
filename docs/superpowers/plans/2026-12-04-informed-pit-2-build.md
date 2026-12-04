# Informed-PIT 2 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn the run-1 bot into version 2: four paper policies on one candidate stream, a Sonnet review that searches the web itself, Haiku labelling passes at 2/12/48 h, limit fills with fixed-risk sizing, hard caps of $5/day and $100/run, and a fresh 30-day run on wall tile 15.

**Architecture:** The watcher, scorer, candidate creation, dedup, settlement and status feed stay as built. The investigator becomes a policy runner: it loads one queued candidate, computes features, and lets P0..P3 each decide and fill into their own ledger. The LLM client gains server-tool calls (web search + fetch) with search-fee metering; a fourth service task runs the labelling passes; the news scraping chain is deleted.

**Tech Stack:** Rust 2021, tokio current-thread + LocalSet, rusqlite 0.32 (`bundled`, add `backup`), reqwest, serde_json, wiremock + tempfile in tests. Anthropic Messages API `2026-10-21` with `web_search_20260209` / `web_fetch_20260209`. Build and test on mini-mac: `bash scripts/remote-cargo.sh test` (ermac has no Rust).

**Spec:** `docs/superpowers/specs/2026-12-04-informed-pit-2-design.md` (read it first; the run-1 design `2026-11-18-informed-pit-design.md` still governs what v2 does not change). Evidence: `docs/analysis/2026-12-04-run1-day15-analysis.md`.

## Global Constraints

- Paper only: no Kalshi auth, no order endpoints; Kalshi ≤ 2 req/s (existing `Service::Kalshi` spacing).
- Caps: `PIT_DAILY_USD_CAP` default **5.0**, `PIT_RUN_USD_CAP` default **100.0**; search fees ($0.01 each) count against both; the governor reserves before every call and refuses a call that would pass either cap.
- Models: reviews `claude-sonnet-5-5` (adaptive thinking; `fallbacks: "default"` + beta header as now), labels `claude-haiku-5-5` (`thinking: {type: "disabled"}`). Sonnet 5.5 rejects forced `tool_choice`; never send `tool_choice`.
- Server-tool calls send **no** `output_config.format`; they instruct JSON-only text and parse the **last** text block (one retry on bad JSON, as now). Non-tool calls keep `output_config.format` as today.
- Candidate creation, score formula, threshold 80, join/dedup/cooldown, 30 candidates/day: unchanged.
- Every status change, decision, fill, label pass and refused call is a row plus a JSONL log line; nothing is silently dropped.
- The binary refuses a run-1 database (`user_version` < 14 with rows in `candidates`). New data dir `~/informed-pit2-data`.
- Secrets never in logs, request bodies stored without headers, no article text or data in the public repo.
- Prices in integer cents; fee `kalshi::taker_fee_cents` unchanged.

## Review Focus

1. A candidate market missing from the Kalshi reply at decision time (delisted, 404): every policy must record `no_buy` / `market_unavailable` for itself and the candidate must still end `decided`, not loop as `failed`. Test in Task 9.
2. A Sonnet reply with `probability` outside 0..1, `ticker` not a member, or `side` against the move: the policy records `no_buy` / `bad_output` with the raw reply kept; no retry spend beyond the one bad-JSON retry. Test in Task 7.
3. A `web_search_tool_result` whose `content` is an error object (`max_uses_exceeded`, `query_too_long`) in the middle of a tool loop: the final JSON is still parsed and the search count comes from `usage`, not from counting result blocks. Test in Task 4.
4. UTC midnight during a label backlog: a pass marked `cap_deferred` on day D must run on day D+1 without a manual reset, and a `cap_deferred` pass must never be counted as `never_explained`. Test in Task 8.
5. Boundaries: side price exactly 45 c and exactly 85 c pass R4; a market closing exactly 12 h away passes; a single print of exactly 1,000 contracts fails; two open trades in an event block the third. Test in Task 5 and Task 6.

---

### Task 1: Schema v2, run-1 guard, new cap defaults

**Files:**
- Modify: `src/db.rs` (append `SCHEMA_V14`, add the guard in `migrate`, update `CANDIDATE_STATUSES`)
- Modify: `src/config.rs:65-66` (defaults 5.0 / 100.0 and the two tests)
- Modify: `Cargo.toml` (rusqlite features `["bundled", "backup"]`)
- Test: `tests/db_eventlog.rs`

**Interfaces:**
- Produces: tables `policy_decisions(id, candidate_id, policy TEXT CHECK IN ('P0','P1','P2','P3'), ts, prefilter_ok INTEGER, prefilter_reason TEXT, decision TEXT CHECK IN ('buy','no_buy'), reason TEXT, side TEXT, ticker TEXT, side_mid_c REAL, limit_c INTEGER, size INTEGER, review_id INTEGER, trade_id INTEGER, detail_json TEXT)`; `labels(id, candidate_id, pass INTEGER, due_ts, status TEXT CHECK IN ('pending','ok','cap_deferred','error','failed','expired'), attempts INTEGER DEFAULT 0, retry_after_ts, done_ts, llm_call_id, explained INTEGER, explanation TEXT, source_url TEXT, source_title TEXT, published_at TEXT, published_ts INTEGER, timing TEXT, confidence REAL, error TEXT, reason TEXT, UNIQUE(candidate_id, pass))`; `paper_trades.policy TEXT NOT NULL` (recreated without the one-open-per-event unique index, with index `(policy, event_ticker)`); `candidates` recreated with statuses `queued, investigating, decided, stale, failed` and columns `series_tag TEXT`, `features_json TEXT`; `sonnet_reviews` + `kind TEXT CHECK IN ('bars_v1','bars_v2','search')`, `probability REAL`, `sources_json TEXT`, `searches_used INTEGER`; `llm_calls` + `search_count INTEGER NOT NULL DEFAULT 0`, `resume_index INTEGER NOT NULL DEFAULT 0`; `kv('schema_generation') = '2'`.
- Produces: `pub const CANDIDATE_STATUSES: [&str; 5]`; `pub fn open(path) -> rusqlite::Result<Connection>` returns `Err` with message containing `run-1 database` on the guard.

- [ ] **Step 1: Write the failing tests** in `tests/db_eventlog.rs`:

```rust
#[test]
fn v14_schema_has_policy_tables_and_generation_2() {
    // open a fresh temp db; assert tables policy_decisions, labels exist (sqlite_master),
    // paper_trades has column policy, candidates has series_tag, user_version == 14,
    // kv schema_generation == "2", and no index named paper_trades_one_open_per_event.
}
#[test]
fn refuses_a_run_1_database() {
    // open a temp db, PRAGMA user_version = 13 after creating a minimal run-1 `candidates`
    // table with one row; db::open must return Err whose message contains "run-1 database".
}
```

- [ ] **Step 2: Run them**: `bash scripts/remote-cargo.sh test --test db_eventlog` → FAIL (no such table / opens fine).
- [ ] **Step 3: Implement** `SCHEMA_V14` (drop and recreate `candidates`, `candidate_markets`, `paper_trades`, `settlements` on the empty database; create `policy_decisions`, `labels`; `ALTER` the others; `INSERT INTO kv VALUES ('schema_generation','2')`), the guard at the top of `migrate` (`if current < 14 && candidates table exists && COUNT(*) > 0 → Err`), the five statuses, the config defaults, the Cargo feature.
- [ ] **Step 4: Run** `bash scripts/remote-cargo.sh test` → the two new tests PASS; existing tests that insert the old statuses or `paper_trades` without `policy` now FAIL: fix only their fixtures (`'bought'`/`'no_buy'` → `'decided'`, add `policy 'P0'`) so the suite is green again, deleting nothing yet.
- [ ] **Step 5: Commit** `feat: schema v2 (policies, labels), run-1 guard, caps 5/100`.

### Task 2: Series tags in the universe rules

**Files:**
- Modify: `src/universe.rs` (`UniverseRules` + `tag_for`), `config/universe.toml`, `src/candidates.rs` (`on_score` stores the tag), `src/run.rs:552` (`score_all` takes the rules)
- Test: `tests/universe.rs`, `tests/candidates.rs`

**Interfaces:**
- Produces: `UniverseRules { ..., pub series_tags: SeriesTags }` with `#[derive(Default, Deserialize)] pub struct SeriesTags { pub data_feed: Vec<String>, pub tracker: Vec<String>, pub data_feed_categories: Vec<String> }` (prefix match on `series_ticker`, case-insensitive category match); `pub fn tag_for(rules: &UniverseRules, series_ticker: &str, category: Option<&str>) -> &'static str` returning `"data_feed"`, `"tracker"` or `"news"` (prefix lists first, then category, else news).
- `candidates::on_score(conn, log, ticker, event_ticker, series_tag: &str, s: &Score, flow: &OrderFlow, now, threshold, daily_cap)` (flow from Task 3; write the tag into `candidates.series_tag` on insert and into the `candidate_new` log payload).
- `run::score_all(conn, log, minute_ts, threshold, daily_cap, rules: &UniverseRules)` and `minute_loop` / `minute_step` take `rules: &UniverseRules` (`serve` clones `rules` into the minute task).

- [ ] **Step 1: Tests**: `tag_for_prefers_prefix_then_category` (`KXANTHSHARE-...` → data_feed; `KXHORMUZWEEKLY` → tracker; unknown series + `Science and Technology` → data_feed; unknown + `Politics` → news); `toml_without_series_tags_still_parses` (old file text → all lists empty); `on_score_stores_series_tag` (new candidate row has `series_tag = 'tracker'`).
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement**; add to `config/universe.toml`:

```toml
[series_tags]
data_feed = ["KXANTHSHARE", "KXOPENSOURCESHARE", "KXDEEPSHARE", "KXGOOGSHARE", "KXOPENSHARE", "KXTOKENUSE",
             "KXTOPUSAGEAI", "KXAIMILLENNIUM", "KXANTHVSPEND", "KXOPENVSPEND", "KXANTHVREQ", "KXDEEPVREQ", "KXSPACEXCOUNT"]
data_feed_categories = ["Science and Technology"]
tracker = ["KXHORMUZWEEKLY", "KXSUEZWEEKLY", "KXPANAMAWEEKLY", "KXBABELMANDEBWEEKLY", "KXDIESEL", "KXAAAGAS"]
```

- [ ] **Step 4: Run** full suite → PASS. **Step 5: Commit** `feat: series tags (data_feed/tracker/news) on candidates`.

### Task 3: Order-flow features

**Files:**
- Create: `src/features.rs`; register in `src/lib.rs`
- Modify: `src/candidates.rs` (`score_json` embeds the flow), `src/run.rs:567-576` (compute before `on_score`)
- Test: `tests/score.rs` (new section) or new `tests/features.rs`

**Interfaces:**
- Produces: `#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)] pub struct OrderFlow { pub max_print: i64, pub n_prints: i64, pub top_share: f64 }`; `pub fn order_flow(conn: &Connection, ticker: &str, from_ts: i64, to_ts: i64) -> rusqlite::Result<OrderFlow>` over `trades` rows with `from_ts - 60 <= ts <= to_ts` (`count` rounded to whole contracts; `top_share = max_print / sum` or 0.0 when empty); `pub fn from_score_json(v: &Value) -> OrderFlow` reading keys `max_print`, `n_prints`, `top_share` (defaults 0).
- `score_json` gains those three keys; `candidates.features_json` is set to the `OrderFlow` JSON on insert.

- [ ] **Step 1: Tests**: `order_flow_counts_prints_in_window` (three trades 300/100/50 in window, one outside → `max_print 300, n_prints 3, top_share 300/450`); `order_flow_empty_window_is_zero`; `score_json_carries_order_flow` (stored `scores.parts_json` has `max_print`).
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement** (`run::score_all` calls `features::order_flow(conn, ticker, s.move_start_ts, minute_ts)` only when `s.total >= candidates::STORE_MIN`).
- [ ] **Step 4: Run** → PASS. **Step 5: Commit** `feat: order-flow features stored with scores and candidates`.

### Task 4: LLM client: server tools, effort, pause_turn, search metering

**Files:**
- Modify: `src/llm.rs` (`build_body`, `reserve`, `call_once`, `interpret`, `CallRecord`, new `CallOpts`, new `tool_json_call`)
- Test: `tests/llm.rs`

**Interfaces:**
- Produces: `pub const SEARCH_USD: f64 = 0.01;` `#[derive(Clone, Debug, Default)] pub struct CallOpts { pub tools: Vec<Value>, pub effort: Option<&'static str>, pub search_max_uses: u32 }`; `pub fn web_search_tool(max_uses: u32) -> Value` (`{"type":"web_search_20260209","name":"web_search","max_uses":N}`), `pub fn web_fetch_tool(max_uses: u32, max_content_tokens: u32) -> Value`; `pub async fn tool_json_call(&self, model, role, candidate_id, system, user, max_tokens, opts: &CallOpts) -> Result<(Value, CallMeta), LlmError>`; `CallMeta` gains `pub search_count: u64` and `pub call_ids: Vec<i64>` (one `llm_calls` row per HTTP request; `call_id` stays the last one).
- Behaviour: `build_body` adds `tools` when non-empty and `output_config.effort` when `effort` is `Some` (Sonnet only; Haiku never sends effort); with tools, no `output_config.format`; `reserve` adds `search_max_uses × SEARCH_USD`; cost adds `usage.server_tool_use.web_search_requests × SEARCH_USD` (field parsed from the response, default 0); `interpret` takes the **last** `text` block; `stop_reason == "pause_turn"` re-sends with the assistant `content` appended and the same body, up to 3 resumes (each its own `llm_calls` row with `resume_index` 1..3), then `LlmError::Truncated`-style error `LlmError::PauseLimit`.
- `json_call` keeps its signature and behaviour (effort `medium` default for Sonnet as today).

- [ ] **Step 1: Tests** (wiremock, following `tests/llm.rs` helpers):

```rust
#[tokio::test] async fn tool_call_sends_tools_effort_and_no_format()  // body.tools len 2, output_config.effort == "high", output_config.format absent
#[tokio::test] async fn tool_call_prices_searches_from_usage()        // usage.server_tool_use.web_search_requests = 3 → cost == tokens + 0.03, llm_calls.search_count == 3
#[tokio::test] async fn tool_call_parses_last_text_block()            // content: text "Searching...", server_tool_use, web_search_tool_result (content is an error object {error_code:"max_uses_exceeded"}), text JSON → value parsed
#[tokio::test] async fn tool_call_resumes_pause_turn_once()           // first reply stop_reason pause_turn, second end_turn → 2 requests, second body messages has 3 entries, meta.call_ids.len()==2
#[tokio::test] async fn reserve_counts_search_max_uses()              // daily cap 0.05, max_uses 4 → CapHit before any request
```

- [ ] **Step 2: Run** → FAIL. **Step 3: Implement**. **Step 4: Run** `--test llm` → PASS, then full suite → PASS. **Step 5: Commit** `feat: llm server-tool calls with search metering and pause_turn resume`.

### Task 5: Policy rules (pure)

**Files:**
- Create: `src/policy.rs`; register in `src/lib.rs`
- Test: `tests/policy.rs`

**Interfaces:**
- Produces:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)] pub enum Policy { P0, P1, P2, P3 }
impl Policy { pub const ALL: [Policy; 4]; pub fn as_str(self) -> &'static str /* "P0".. */; pub fn uses_prefilter(self) -> bool /* P1,P2,P3 */; pub fn review_kind(self) -> Option<ReviewKind> /* P0 BarsV1, P2 BarsV2, P3 Search, P1 None */; pub fn fill(self) -> FillRule }
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum ReviewKind { BarsV1, BarsV2, Search }
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum FillRule { Run1BookWalk /* 25 contracts, max 92 c, 1 open per event */, Limit /* mid+3, fixed risk, 2 open per event */ }
pub const R4_MIN_SIDE_C: f64 = 45.0; pub const R4_MAX_SIDE_C: f64 = 85.0; pub const R4_MIN_HOURS_TO_CLOSE: i64 = 12; pub const R4_MAX_PRINT: i64 = 1_000;
pub const LIMIT_OFFSET_C: u32 = 3; pub const RISK_C: i64 = 1_500; pub const MIN_CONTRACTS: i64 = 5; pub const MAX_OPEN_PER_EVENT: i64 = 2; pub const PROB_MARGIN: f64 = 0.05;
pub struct PrefilterInput<'a> { pub side_mid_c: f64, pub close_ts: i64, pub now: i64, pub series_tag: &'a str, pub max_print: i64 }
pub fn prefilter(i: &PrefilterInput) -> Result<(), &'static str>  // Err: "side_price", "closes_too_soon", "data_feed", "big_print" (first failing, in that order)
pub fn side_price(direction: Side, yes_mid_c: f64) -> f64
pub fn limit_c(side_mid_c: f64) -> u32          // ceil(mid) + 3, clamped 1..=99
pub fn fixed_risk_contracts(side_mid_c: f64) -> i64   // floor(1500 / side_mid_c), 0 when < MIN_CONTRACTS
pub fn probability_clears(probability: f64, limit_c: u32) -> bool  // probability >= limit_c/100 + PROB_MARGIN
pub struct ReviewOutcome { pub decision_buy: bool, pub explained: bool, pub hallucination: bool, pub side_matches: bool, pub ticker_ok: bool, pub probability: Option<f64> }
pub fn decide(policy: Policy, prefilter: Result<(), &'static str>, review: Option<&ReviewOutcome>, limit: u32) -> Result<(), &'static str>
// Ok = buy. Err reasons: "prefilter:<why>", "no_review", "sonnet_no_buy", "hallucination", "sonnet_says_explained", "side_mismatch", "bad_ticker", "probability" (P2/P3 only), "bad_output" (probability missing on P2/P3).
```

- [ ] **Step 1: Tests**: `prefilter_boundaries_inclusive` (45.0 and 85.0 pass, 44.9 and 85.1 fail; close at exactly 12 h passes; print 1000 fails, 999 passes; tag `tracker` passes, `data_feed` fails); `fixed_risk_sizes` (45 → 33, 85 → 17, 89 → 16, 320 → 4 → 0); `limit_price_adds_three` (61.5 → 65, 98 → 99); `decide_p0_ignores_prefilter_and_probability`; `decide_p1_buys_on_prefilter_alone`; `decide_p3_needs_probability_margin` (limit 65, p 0.69 → Err("probability"), p 0.70 → Ok).
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement**. **Step 4: Run** → PASS. **Step 5: Commit** `feat: policy rules (R4 prefilter, limit price, fixed risk, decision)`.

### Task 6: Paper ledger per policy

**Files:**
- Modify: `src/paper.rs` (`open_outcome` signature, exposure check, limit fill), `src/run.rs` (`settled_trades`, `verdict` per policy, `open_trades`)
- Test: `tests/paper.rs`, `tests/run.rs`

**Interfaces:**
- Produces: `pub struct OpenRequest<'a> { pub policy: Policy, pub candidate_id: i64, pub ticker: &'a str, pub side: Side, pub target: i64, pub max_price_c: u32, pub max_open_per_event: i64, pub now: i64 }`; `pub async fn open_outcome(client, conn, log, req: &OpenRequest) -> Result<OpenOutcome>` (refusal reasons as now plus `"event_exposure"` replacing `"event_has_open_trade"`); `walk_book` unchanged; `paper_trades.policy` written; `paper_opened` log payload carries `policy`.
- `run::settled_trades(conn, policy: Option<Policy>, until) -> Vec<SettledTrade>`; `run::load_verdict(conn, policy: Policy, now) -> Verdict`; `run::load_verdicts(conn, now) -> BTreeMap<Policy, Verdict>`; `run::open_trades(conn) -> i64` unchanged (all policies).
- `settle_due_with` unchanged in behaviour (one Kalshi read per distinct open ticker: group the due trades by ticker before fetching).

- [ ] **Step 1: Tests**: `limit_fill_takes_only_levels_at_or_below_limit` (book no-bids 40@10, 35@10, 30@50 ⇒ buying YES at limit 65 fills 20 at 60/65, nothing at 70); `third_open_trade_in_event_refused_per_policy` (P1 has 2 open in EV → `event_exposure`; P2 in same EV still opens); `settlement_fetches_each_ticker_once` (two policies open on the same ticker → one `GET /markets/T` request); `verdict_is_per_policy` (P0 negative, P1 positive with 30 settled each).
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS. **Step 5: Commit** `feat: per-policy paper ledger, exposure cap, per-policy verdict`.

### Task 7: Reviews: run-1 bars prompt kept, v2 bars/search prompt added

**Files:**
- Modify: `src/review.rs` (keep `SYSTEM_PROMPT` as `SYSTEM_PROMPT_V1`, `user_prompt` as `user_prompt_v1`, `review` as `review_v1`; add v2)
- Create: `src/review_v2.rs` is not needed; keep one module.
- Test: `tests/review.rs` (new; move the unit tests that no longer fit `verdict_haiku`)

**Interfaces:**
- Produces: `pub const BASE_RATES: &str` (the run-1 table from the analysis doc, sections 3, as prose lines: side-price bands, data-feed markets, single-print sizes, direction, "no news yet is also what noise looks like"); `pub struct ReviewInputV2 { pub direction: Side, pub move_start_ts: i64, pub now: i64, pub markets: Vec<ReviewMarket>, pub bars_ticker: String, pub bars: Vec<ReviewBar>, pub flow: OrderFlow, pub series_tag: String }`; `pub fn user_prompt_v2(input: &ReviewInputV2) -> String`; `pub const SYSTEM_PROMPT_V2_BARS: &str`, `pub const SYSTEM_PROMPT_V2_SEARCH: &str` (search variant adds the search instructions from spec §8.1: last 24 h, plain-word queries, open promising hits, record each source's url/title/publish time/timing before-during-after, decide, estimate probability); `#[derive(Deserialize)] pub struct SonnetReviewV2 { pub explained_by_public_info: bool, pub explaining_sources: Vec<Source>, pub other_sources: Vec<Source>, pub decision: String, pub side: String, pub ticker: Option<String>, pub probability: f64, pub reason: String }`, `pub struct Source { pub url: String, pub title: String, pub published_at: Option<String>, pub timing: Option<String>, pub how_it_explains: Option<String> }`; `pub async fn review_v2(llm, conn, candidate_id, kind: ReviewKind, input: &ReviewInputV2) -> Result<(i64 /* sonnet_reviews.id */, SonnetReviewV2), LlmError>` (BarsV2: `json_call` with schema and effort `high`; Search: `tool_json_call` with `web_search_tool(4)`, `web_fetch_tool(4, 20_000)`, effort `high`, `max_tokens 16_000`); stores `kind`, `probability`, `sources_json`, `searches_used`, raw `detail_json`; `review_v1` stores `kind = 'bars_v1'`.
- `pub fn outcome_v2(r: &SonnetReviewV2, move_dir: Side, members: &[String]) -> ReviewOutcome` and `pub fn outcome_v1(r: &SonnetReview, move_dir: Side, members: &[String]) -> ReviewOutcome` (probability `None` for v1; `probability` outside 0..=1 → `None`).

- [ ] **Step 1: Tests**: `v2_search_prompt_mentions_last_24_hours_and_timing`; `v2_user_prompt_carries_base_rates_flow_and_tag`; `v2_bars_call_sends_schema_and_effort_high` (wiremock body check); `v2_search_call_sends_two_tools_no_format` (wiremock); `outcome_v2_rejects_probability_out_of_range` (1.3 → `probability None`, `bad_output` reason downstream); `review_v2_stores_sources_and_search_count` (`sonnet_reviews.searches_used == 2`).
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS. **Step 5: Commit** `feat: v2 Sonnet review (bars and search) beside the run-1 prompt`.

### Task 8: Labelling passes

**Files:**
- Create: `src/labels.rs`; register in `src/lib.rs`
- Modify: `src/candidates.rs` (insert the three `labels` rows when a candidate is created)
- Test: `tests/labels.rs`

**Interfaces:**
- Produces: `pub const PASS_OFFSETS_S: [i64; 3] = [2*3600, 12*3600, 48*3600]; pub const PASS_SEARCHES: [u32; 3] = [1, 1, 2]; pub const OVERDUE_EXPIRE_S: i64 = 7*86_400; pub const MAX_ATTEMPTS: i64 = 3; pub const RETRY_S: i64 = 15*60;`
- `pub fn schedule(tx: &Transaction, candidate_id: i64, move_start_ts: i64) -> rusqlite::Result<()>` (three `pending` rows; called inside `on_score`'s insert transaction).
- `pub struct LabelReply { pub explained: bool, pub explanation: String, pub source_url: Option<String>, pub source_title: Option<String>, pub published_at: Option<String>, pub timing: Option<String>, pub confidence: f64 }`; `pub const SYSTEM_PROMPT: &str`; `pub fn user_prompt(ctx: &LabelContext) -> String` where `LabelContext { title, subtitle, rules, direction, from_c, to_c, window_min, move_start_ts, now, series_tag, previous: Option<LabelReply> }`.
- `pub async fn run_due(deps: &Deps, now: i64, search_allowed: bool, run_cap_hit: bool) -> Result<LabelPass>` with `pub struct LabelPass { pub done: u32, pub deferred: u32, pub errors: u32, pub expired: u32 }`: picks `pending`/`error` rows with `due_ts <= now` and `(retry_after_ts IS NULL OR <= now)`, plus `cap_deferred` rows when `day_start(now) > day_start(done_ts_of_defer)` (store the defer time in `done_ts`), oldest first, at most 10 per call; `due_ts + OVERDUE_EXPIRE_S < now` → `expired` reason `overdue`; `run_cap_hit` → `expired` reason `run_cap`; Haiku call via `tool_json_call` with `web_search_tool(PASS_SEARCHES[pass-1])`, `web_fetch_tool(2, 8_000)`, `max_tokens 800`; `CapHit` → `cap_deferred`, stop the batch; other errors → `error` with `attempts += 1`, `retry_after_ts = now + RETRY_S`, `failed` after `MAX_ATTEMPTS`. `published_ts` parsed from `published_at` when RFC 3339 or `YYYY-MM-DD HH:MM` parses, else NULL.
- `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum Label { ExplainedAtReview, ExplainedBeforeMove, ExplainedLater, NeverExplained, Incomplete }` with `as_str`; `pub fn derive(review_explained: Option<bool>, passes: &[PassRow]) -> Label` where `PassRow { status: String, explained: Option<bool>, timing: Option<String> }` (rule from spec §8.2: review `Some(true)` → ExplainedAtReview; any ok pass explained with timing `before` → ExplainedBeforeMove; any ok pass explained otherwise → ExplainedLater; all three `ok` and none explained → NeverExplained; else Incomplete; `expired`/`failed` passes count as done-but-unknown, so a candidate with one expired pass and no explanation is Incomplete).
- `pub fn label_of(conn, candidate_id) -> rusqlite::Result<Label>`.

- [ ] **Step 1: Tests**: `schedule_creates_three_pending_passes_at_offsets`; `derive_rules` (table of the five outcomes incl. `cap_deferred` → Incomplete and `expired` → Incomplete); `run_due_calls_haiku_with_one_search_and_stores_fields` (wiremock Haiku reply; row `ok`, `source_url`, `timing 'after'`, `published_ts` parsed); `cap_deferred_pass_runs_after_utc_midnight` (defer at D 23:00, call with now = D+1 00:05 → request sent); `expires_after_seven_days_overdue`; `run_cap_expires_with_reason`.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS. **Step 5: Commit** `feat: labelling passes at 2/12/48 h with derived labels`.

### Task 9: Investigator as policy runner; delete the scraping chain

**Files:**
- Modify: `src/investigate.rs` (rewrite `pipeline`), `src/news/mod.rs` (keep `Hit`, `NewsEndpoints { rss_base }`, `rss::search_detailed`, `bing_publisher_url`, `record`; delete `search_all`, `build_queries`, NewsAPI, Wayback), `src/status.rs` (drop `newsapi` block and light, drop the `news::newsapi` import), `src/report.rs`
- Delete: `src/phrases.rs`, `src/verdict_haiku.rs`, `src/news/article.rs`, `src/news/pubtime.rs`, `src/news/wayback.rs`, `src/news/newsapi.rs`, `src/hostguard.rs`; `tests/phrases.rs`, `tests/verdict_haiku.rs`, `tests/articles.rs`, the NewsAPI/Wayback parts of `tests/news_search.rs`, `tests/fixtures/articles/`; `Service::NewsApi`, `Service::Wayback`, `Service::Article` and `with_article_guard` in `src/http.rs`; `scraper` from `Cargo.toml` if unused.
- Test: `tests/investigate.rs` (rewrite)

**Interfaces:**
- `Deps` loses `news`'s unused fields (keep `news: &NewsEndpoints` with `rss_base` only) and gains `pub search_allowed: bool` (set by the loop from Task 10 before each `run_one`).
- `pub async fn run_one(deps, candidate_id, now_fn) -> Result<FinalStatus>` with `FinalStatus { Decided, Failed, Requeued }` (candidate-level `stale` now comes only from the queue timeout in `candidates::expire_old`; staleness during a run is per policy). Pipeline: load candidate (+ `series_tag`, `features_json`), members, `fetch_markets`; a candidate whose **best** market is missing from Kalshi → every policy `no_buy` / `market_unavailable`, status `decided`; one Bing RSS request on the best market title (stored in `searches`, not read); build `ReviewInputV2` once; then for each `Policy::ALL` in order: per-policy stale check (`stale_check` as now, reason recorded on the policy decision as `stale`, never ending the candidate); prefilter from live side mid; review per `review_kind` (P0 always; P2 only if prefilter Ok; P3 only if prefilter Ok and `deps.search_allowed`, else `cap_skipped` reason `search_pressure`); `CapHit` from a review → that policy `cap_skipped`; `policy::decide`; on Ok → `paper::open_outcome` with the policy's `FillRule` (`Run1BookWalk`: target 25, max 92, max_open 1 — note run 1's `event_has_open_trade` semantics are reproduced by `max_open_per_event = 1`; `Limit`: target `fixed_risk_contracts`, max `limit_c`, max_open 2) → `policy_decisions` row with `trade_id`; every branch writes exactly one `policy_decisions` row per policy. Candidate ends `decided` with `reason` = count of buys (`"buys=2"`). Errors that are not per policy (DB, Kalshi fetch failure of all members) keep the retry/backoff path as today.
- Removed from the pipeline and the crate: phrases, article collection, Haiku verdicts, quote checks, EXPLAINED branch, `evidence_degraded`, `review_reused`, `evidence_fp` (column may stay unused).

- [ ] **Step 1: Tests** (rewrite `tests/investigate.rs` with wiremock Kalshi + Anthropic mocks, no RSS article pages):

```rust
#[tokio::test] async fn four_policies_decide_and_only_two_buy()      // prefilter passes; P0 Sonnet no_buy; P1 buys; P2 p=0.80 buys; P3 p=0.60 no_buy "probability" → 4 policy_decisions rows, 2 paper_trades (P1, P2), candidate decided reason "buys=2"
#[tokio::test] async fn prefilter_failure_skips_p2_p3_reviews()      // side mid 90 → P2/P3 rows reason "prefilter:side_price", exactly one Sonnet request (P0)
#[tokio::test] async fn search_pressure_marks_p3_cap_skipped()       // deps.search_allowed=false → P3 reason "cap_skipped:search_pressure", no tool call
#[tokio::test] async fn missing_market_records_market_unavailable_for_all() // Kalshi returns [] → 4 rows, candidate decided, status not failed
#[tokio::test] async fn stale_is_per_policy()                        // clock advanced past 20 min before P3 only (clock closure bumps on the 3rd Sonnet request) → P3 stale, P1 bought
#[tokio::test] async fn p0_uses_run_1_prompt_and_medium_effort()     // body.system == SYSTEM_PROMPT_V1, output_config.effort == "medium"
```

- [ ] **Step 2: Run** → FAIL. **Step 3: Implement**, delete the listed files, fix compile errors in `status.rs`/`report.rs`/`http.rs`. **Step 4: Run** full suite → PASS (`cargo clippy` clean). **Step 5: Commit** `feat: investigator runs four policies; remove scraping chain`.

### Task 10: Service loop: labeller task, cap semantics, search pressure, backup, phases

**Files:**
- Modify: `src/run.rs`, `src/main.rs` (remove `ResetCap`; add `Backup`), `src/db.rs` (`pub fn backup(conn: &Connection, dir: &Path, now: i64) -> Result<PathBuf>` using `rusqlite::backup::Backup`, keeps the 7 newest `pit-YYYY-MM-DD.db`)
- Test: `tests/run.rs`, `tests/db_eventlog.rs`

**Interfaces:**
- `pub fn search_allowed(conn, settings, now) -> rusqlite::Result<bool>` = `spend_today < 0.8 × daily_cap && spend_run < 0.8 × run_cap`.
- `pub fn cap_hit(conn, settings, now)` keeps its meaning (spend ≥ a cap) but **no longer** gates `next_investigation`; `next_investigation` returns a candidate whenever the run is active and not paused. Delete `KV_CAP_HIT_DAY`, `mark_cap_hit_today`, `reset_cap`, `expire_queued_cap_skipped`, the `ResetCap` command and its test.
- `pub fn run_cap_hit(conn, settings, now) -> bool` (`spend_run >= run_usd_cap`), passed to `labels::run_due`.
- `phase`: `Finished` requires no open trades, no `investigating`, **and** no `labels` rows in `pending`/`error`/`cap_deferred`; `SettlementOnly` otherwise after the end.
- New `labeller_loop` (fourth `spawn_local`, own connection): every 60 s, `labels::run_due(deps, now, search_allowed, run_cap_hit)` unless paused; heartbeat `hb:labeller` when it ran without error; runs in every phase except `NotStarted` and `Finished`.
- `daily_loop`: call `db::backup` right before the universe refresh (06:00 UTC; author's call, replaces the spec's 05:30 for one timer), log `backup` with the path.
- `pause` also stops label passes (the loop checks `is_paused`).

- [ ] **Step 1: Tests**: `search_allowed_false_at_80_percent` (daily cap 5, spend 4.0 → false; 3.99 → true); `cap_no_longer_blocks_next_investigation` (spend over cap, queued candidate → `Some(id)`); `finished_waits_for_label_passes` (no open trades after end, one `pending` label → SettlementOnly; mark it `ok` → Finished); `backup_writes_file_and_keeps_seven` (create 8 dated files → 7 remain, newest kept); `labeller_step_skips_when_paused`.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS. **Step 5: Commit** `feat: labeller task, per-policy caps, search pressure, nightly backup`.

### Task 11: Status feed and report for four policies

**Files:**
- Modify: `src/status.rs`, `src/report.rs`
- Test: `tests/run.rs` (`status_has_all_keys`, `report_has_every_section`)

**Interfaces:**
- `status.json` adds `policies: [{policy, settled, open, voids, pnl_c, verdict: {...}}]` (four entries, P0 first), `labels: {explained_at_review, explained_before_move, explained_later, never_explained, incomplete, passes_pending, passes_deferred}`, `spend.searches_today`, `spend.searches_run`, `search_allowed`; `lights` become `watcher, scorer, rss, sonnet, haiku, search (activity light over llm_calls with search_count > 0 in the last hour: failures = status != 'ok'), labeller (periodic 60 s, on in every phase but NotStarted/Finished), settlement`; `funnel` becomes `{math_pit, prefilter_passed, p3_buys}` and `series.days[]` gains `pnl_cum_c_by_policy: {P0, P1, P2, P3}` and `prefilter_passed`; `verdict` (top level) becomes P3's verdict (the tile's headline), `verdicts` holds all four. Remove `newsapi`, `today.explained`, `today.unexplained`; `today` counts `decided`, `stale`, `failed`, `bought_by_policy: {P0..P3}`.
- `report <id>` adds `policy_decisions` (all four, in order), `labels` (three passes + derived label), `reviews` (kind, probability, sources), drops phrases/articles/haiku sections.

- [ ] **Step 1: Tests**: update `status_has_all_keys` to the new key set (exact list above); `policies_series_sums_per_policy` (P1 settles +100, P2 −50 → day row `pnl_cum_c_by_policy`); `report_has_every_section` with the new sections; `search_light_warns_on_failed_tool_call`.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS. **Step 5: Commit** `feat: status and report for four policies and labels`.

### Task 12: `analysis` command

**Files:**
- Create: `src/analysis.rs`; register in `src/lib.rs`; `src/main.rs` adds `Analysis { #[arg(long)] json: bool, #[arg(long)] no_fetch: bool }`
- Test: `tests/analysis.rs`

**Interfaces:**
- `pub async fn build(client: &kalshi::Client<'_>, conn: &Connection, now: i64, fetch: bool) -> Result<Value>` producing: `funnel` (candidates, prefilter_passed, buys per policy), `policies` (verdict per policy, win rate, avg win/loss), `counterfactual` (for every candidate with a yes/no result, 25 contracts at the candidate's stored side price, fee as now: totals by policy decision buy/no_buy, by direction, by series_tag, by side-price band `[0,40),[40,60),[60,75),[75,85),[85,101)`, by `max_print` band `[0,50),[50,200),[200,1000),[1000,∞)`), `labels` (label counts, and counterfactual by label), `slippage` (actual trade P&L vs counterfactual at the candidate price, per policy). Results come from `client.get_market` per distinct candidate ticker when `fetch` is true (cached in `kv` as `result:<ticker>` once final), else from the cache only.
- `pub fn text(v: &Value) -> String` renders the tables.

- [ ] **Step 1: Tests**: `counterfactual_buckets_from_seeded_results` (seed two candidates with cached results → win counts and per-contract cents match hand-computed values); `text_render_has_every_table_header`.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS. **Step 5: Commit** `feat: analysis command (run tables from pit.db)`.

### Task 13: Smoke test, docs, deploy files

**Files:**
- Modify: `src/main.rs` (`llm-smoke` adds one Sonnet search call with `max_uses 1` and one Haiku label-style call with `max_uses 1`, printing searches billed; `news-smoke` reduced to the RSS hit count), `README.md` (runbook: commands, lifecycle, caps, data layout with `backups/`, `labels`, policies, tile 15), `deploy/install.sh` + `deploy/informed-pit.service` (unchanged paths; document env `PIT_DATA=~/informed-pit2-data PIT_DAILY_USD_CAP=5 PIT_RUN_USD_CAP=100`), `config/universe.toml` comment on tags.
- Test: `cargo test` green, `cargo clippy -- -D warnings`, `cargo fmt --check` (via `scripts/remote-fmt.sh`).

- [ ] **Step 1:** Implement the smoke changes and docs. **Step 2:** `bash scripts/remote-cargo.sh test` → PASS; clippy and fmt clean. **Step 3: Commit** `docs: v2 runbook, smoke test covers search and labels`. **Step 4:** Open the PR for the whole branch (personal repo: Claude pushes, opens, merges per `topics/github-workflow.md`), with the final review from the execution skill before merging.

### Task 14: Retire run 1, deploy v2, start the run, claim tile 15

**Files:** none in the repo except a closing note `docs/analysis/2026-12-04-run1-closing-note.md` (final `verdict` and `status` JSON of run 1 at stop time).

- [ ] **Step 1:** On mini-mac: `systemctl --user stop informed-pit`; `PIT_DATA=~/informed-pit-data ~/Informed-PIT/target/release/informed-pit verdict` and `status` → paste into the closing note; `mv ~/informed-pit-data ~/archive/informed-pit-run1-RETIRED-$(date +%F)`; `chmod -R a-w` on it.
- [ ] **Step 2:** Release tile 17 with the `/grafana-wall` skill (the hook lives in `Informed-PIT\.claude\worktrees\design\.grafana-wall\refresh.ps1`).
- [ ] **Step 3:** Push `deploy` branch (= merged main), `bash deploy/install.sh`, write `~/.config/informed-pit/env` with the three new values (same Anthropic key; use `/depsec` if a new key is ever needed), `systemctl --user start informed-pit`, `informed-pit llm-smoke` → both tool calls succeed and the printed search count is 2; `informed-pit status` → `phase not_started`, schema generation 2.
- [ ] **Step 4:** After ≥ 24 h of warm-up (scores need 24 h of bars): `informed-pit start --confirm`; record the pre-registered keep rule in `kv` (`keep_rule = "per policy: settled pnl after fees > 0 with >= 30 settled trades, voids excluded"`) and in the JSONL log via an `events` row `run_rules`.
- [ ] **Step 5:** Claim tile 15 with `/grafana-wall` from `status.json` (charts: cumulative P&L per policy, daily funnel, label rates, spend with searches); verify the four policy rows and the labels block render; verify after the first candidate that `policy_decisions` has four rows and the labeller writes its first `ok` pass at T+2 h.
- [ ] **Step 6:** Commit the closing note; update the memory note and `FLEET.md` row for Informed-PIT (data dir, tile 15, run-2 start timestamp).

---

## Self-review notes

- Spec coverage: §6 → Tasks 2-3; §7 → 5, 6, 9; §8.1 → 4, 7; §8.2 → 8; §8.3 → 9; §9 → 4, 10; §10 → 6, 10; §11 → 1, 10, 12; §12 → 11, 14; §13 → 14; §14 items are decided here where they had to be (no `output_config.format` with tools; backup at the 06:00 refresh; schema guard by `user_version` + rows).
- Names used across tasks: `Policy`, `ReviewKind`, `FillRule`, `OrderFlow`, `CallOpts`, `tool_json_call`, `web_search_tool`, `web_fetch_tool`, `OpenRequest`, `ReviewInputV2`, `SonnetReviewV2`, `ReviewOutcome`, `Label`, `labels::run_due`, `run::search_allowed`, `run::run_cap_hit`, `run::load_verdicts`, `tag_for`, `SeriesTags`. Check each task's Interfaces block uses exactly these.
- Review Focus items 1-5 are pinned to tests in Tasks 9, 7, 4, 8, 5/6.
