//! Per-candidate investigation: the policy runner (spec sections 4 and 7).
//!
//! [`run_one`] takes one `queued` candidate to `decided` (or back to `queued` for a retry):
//!
//! queued -> investigating -> load, live markets, one Bing RSS request (stored, not read) -> Q0, Q1, Q2
//! ([`Policy::ALL`]) each decide into their own ledger -> decided (reason `buys=<n>`).
//!
//! - **One row per policy.** Every policy writes exactly one `policy_decisions` row per candidate (with an
//!   `events` row `policy_decision` and a JSONL line), whatever happens to it: a buy with its `trade_id`, or a
//!   `no_buy` with its reason (`prefilter:<why>`, `no_decision`, `stale`, `market_unavailable`,
//!   `size_too_small`, `run_ended`, `paper_<why>`, ...). A retry skips the policies that already have their row.
//! - **Decision time and staleness** (spec section 7). Each policy decides on its own snapshot of the best
//!   market: at its turn, fresh from Kalshi. The prefilter, the limit and the size use the live side mid of
//!   that snapshot. A policy that is stale at its decision time (more than [`MAX_ELAPSED_S`] after the
//!   candidate was created, or the best market's mid back at or past the move's starting price) records
//!   `no_buy` / `stale` for itself; the candidate and the other policies go on.
//! - **Other errors** (database, Kalshi market reads) re-queue the candidate with a backoff of 1, 4 and 16
//!   minutes ([`RETRY_BACKOFF_S`]; honoured by [`crate::candidates::next_queued`]); the fourth failure is
//!   `failed`. Every status change is a `candidate_state` row in `events` (and a JSONL line).
//!
//! **The v3 flow per candidate** (spec sections 4, 6, 7, 8, 9), in this order:
//!
//! 1. **Q0** decides on R5 alone, on the first snapshot. When R5 fails, the candidate may be in the shadow
//!    sample (`PIT_SAMPLE_NON_R5`, [`policy::sampled`]). The one label pass ([`crate::labels::schedule`]) is
//!    scheduled here, when R5 passed on Q0's view or the candidate is sampled; a failed-R5 candidate gets none.
//! 2. **The dossier** ([`crate::dossier::build`], one Haiku research call) when R5 passed or sampled: a row
//!    already stored (a retry) is reused; under search pressure (`Deps::search_allowed` false) none is built
//!    and Q1/Q2 record `cap_skipped:search_pressure`; the governor's refusal is `cap_skipped:<scope>`, the
//!    candidate's deadline `stale` (`{"stage": "dossier_deadline"}`), any other failure `dossier_error`.
//! 3. **Q1 (Sonnet) then Q2 (Haiku)**, each on a fresh snapshot: R5 failed and not sampled -> `prefilter:<why>`
//!    with no call; else [`crate::decide::run`] on the dossier (a stored decision is reused), then a fresh
//!    snapshot again and [`policy::decide`] on the model's verdict at the maker limit. A sampled candidate
//!    stores the model's answer but never buys, even when R5 passes on the policy's own later view (spec 8):
//!    the row is `no_buy` / `prefilter:<why>` (R5 failed on that view) or `sampled` (it passed) with
//!    `sampled = 1`, the probability and `detail.shadow_decision` (`shadow_buy` / `shadow_no_buy`).
//! 4. **Two shadow fills per buy** ([`open_fills`]): the maker order first ([`crate::maker::place`] at
//!    [`policy::limit_maker_c`]; refused for exposure -> `no_buy` / `paper_event_exposure`, no taker attempt),
//!    then the taker book walk ([`paper::open_outcome`] to [`policy::limit_taker_c`]); a refused taker fill
//!    keeps the buy as `taker_refused:<why>` with `trade_id` NULL. The row's `limit_c` is the maker limit; its
//!    detail carries `limit_taker_c`, `maker_order_id` and `size`.
//!
//! Single-threaded by design: the SQLite connection is not `Send`, and candidates are handled one at a time.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::config::Settings;
use crate::decide::{self, DecisionInput, Outcome};
use crate::decisions::{record, Row};
use crate::dossier::{self, Dossier};
use crate::eventlog::EventLog;
use crate::features::{self, OrderFlow};
use crate::http::Http;
use crate::kalshi::{Client, Market, Side};
use crate::labels;
use crate::llm::{Llm, LlmError};
use crate::maker::{self, PlaceOutcome};
use crate::news::{self, NewsEndpoints};
use crate::paper::{self, OpenOutcome};
use crate::policy::{self, Policy, PrefilterInput};
use crate::review::{self, Investigation, ReviewBar, ReviewMarket};
use crate::score;
use crate::watcher::mid_c;

/// A policy deciding later than this after the candidate was created is stale.
pub const MAX_ELAPSED_S: i64 = 20 * 60;
/// Wait before retry 1, 2 and 3 after a failed attempt; the failure after the third retry is final.
pub const RETRY_BACKOFF_S: [i64; 3] = [60, 4 * 60, 16 * 60];
/// Bars shown to the models start this many minutes before the move started.
const BARS_LEAD_MIN: i64 = 15;

/// How [`run_one`] left the candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalStatus {
    /// Every policy has its decision.
    Decided,
    Failed,
    /// Back to `queued` after a failed attempt, held until `retry_after_ts`.
    Requeued,
}

impl FinalStatus {
    /// The `candidates.status` value.
    pub fn as_str(self) -> &'static str {
        match self {
            FinalStatus::Decided => "decided",
            FinalStatus::Failed => "failed",
            FinalStatus::Requeued => "queued",
        }
    }
}

/// What an investigation needs. Base URLs are the production ones in the service and mock servers in tests.
pub struct Deps<'a> {
    pub http: &'a Http,
    pub conn: &'a Connection,
    pub log: &'a EventLog,
    pub settings: &'a Settings,
    pub news: &'a NewsEndpoints,
    pub kalshi_base: &'a str,
    pub anthropic_base: &'a str,
    /// A new dossier may be built (the loop's search-pressure rule, 80 % of either cap); `false` records Q1
    /// and Q2 as `cap_skipped:search_pressure` unless a dossier is already stored.
    pub search_allowed: bool,
}

impl Deps<'_> {
    fn kalshi(&self) -> Client<'_> {
        Client::with_base(self.http, self.kalshi_base)
    }
}

struct Candidate {
    id: i64,
    status: String,
    direction: Side,
    move_start_ts: i64,
    created_ts: i64,
    attempts: i64,
    series_tag: String,
    event_ticker: String,
}

/// One member market and its stored score.
struct Member {
    ticker: String,
    total: f64,
    from_c: u32,
    to_c: u32,
    window_min: u32,
    /// Order flow of the member's move window (from its `score_json`).
    flow: OrderFlow,
}

// ---------------------------------------------------------------------------------------------------------
// State and events
// ---------------------------------------------------------------------------------------------------------

/// Move a candidate from `from` to `to` (refused if it is no longer in `from`), set its reason, attempt count
/// (when given) and `retry_after_ts` (cleared unless given), and record a `candidate_state` event.
#[allow(clippy::too_many_arguments)]
fn transition(
    conn: &Connection,
    log: &EventLog,
    id: i64,
    from: &str,
    to: &str,
    reason: &str,
    attempts: Option<i64>,
    retry_after_ts: Option<i64>,
    detail: Value,
    now: i64,
) -> Result<()> {
    let payload = json!({"from": from, "to": to, "reason": reason, "detail": detail});
    crate::db::with_tx(conn, |tx| {
        let n = tx.execute(
            "UPDATE candidates SET status = ?3, reason = ?4, updated_ts = ?5,
                 attempts = COALESCE(?6, attempts), retry_after_ts = ?7
             WHERE id = ?1 AND status = ?2",
            params![id, from, to, reason, now, attempts, retry_after_ts],
        )?;
        if n != 1 {
            bail!("candidate {id} is not {from}; cannot move it to {to}");
        }
        tx.execute(
            "INSERT INTO events (ts, kind, candidate_id, payload) VALUES (?1, 'candidate_state', ?2, ?3)",
            params![now, id, payload.to_string()],
        )?;
        Ok(())
    })?;
    log.log("candidate_state", Some(id), payload);
    Ok(())
}

/// After a restart nothing is investigating any more: every `investigating` candidate becomes `failed` with
/// reason `restart` (each with its event), and every policy of it that had not decided gets a `no_buy` /
/// `error` row (detail `{"reason":"restart"}`), so each failed candidate still has one row per policy. Such a
/// policy may have placed its maker order before the crash ([`open_fills`] places it before the row is
/// recorded): that order is cancelled first ([`maker::cancel_pending`], `unfilled` / `restart`), so no P&L
/// accrues to a policy whose row says `error`. The rows come first: a crash in between leaves the candidate
/// `investigating` for the next boot to finish. Returns how many candidates.
pub fn recover_on_boot(conn: &Connection, log: &EventLog) -> Result<usize> {
    let ids: Vec<i64> = conn
        .prepare("SELECT id FROM candidates WHERE status = 'investigating' ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let now = chrono::Utc::now().timestamp();
    for &id in &ids {
        let direction = load_candidate(conn, id)?.direction;
        let done = decided_policies(conn, id)?;
        for policy in Policy::ALL {
            if !done.contains(policy.as_str()) {
                maker::cancel_pending(conn, log, id, policy, "restart", now)?;
                let row = Row::new(policy).no_buy("error", json!({"reason": "restart"}));
                record(conn, log, id, direction, row, now)?;
            }
        }
        transition(
            conn,
            log,
            id,
            "investigating",
            "failed",
            "restart",
            None,
            None,
            json!({}),
            now,
        )?;
    }
    Ok(ids.len())
}

// ---------------------------------------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------------------------------------

fn load_candidate(conn: &Connection, id: i64) -> Result<Candidate> {
    let row = conn
        .query_row(
            "SELECT status, direction, move_start_ts, created_ts, attempts, COALESCE(series_tag, ''),
                    event_ticker
             FROM candidates WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| anyhow!("candidate {id} does not exist"))?;
    let direction = match row.1.as_str() {
        "yes" => Side::Yes,
        "no" => Side::No,
        other => bail!("candidate {id} has direction {other:?}"),
    };
    Ok(Candidate {
        id,
        status: row.0,
        direction,
        move_start_ts: row.2,
        created_ts: row.3,
        attempts: row.4,
        series_tag: row.5,
        event_ticker: row.6,
    })
}

/// Member markets as stored now (late joiners included), best (highest score) first.
fn load_members(conn: &Connection, id: i64) -> Result<Vec<Member>> {
    let rows: Vec<(String, Option<String>)> = conn
        .prepare("SELECT ticker, score_json FROM candidate_markets WHERE candidate_id = ?1 ORDER BY ticker")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (ticker, raw) in rows {
        let v: Value = raw
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .ok_or_else(|| anyhow!("candidate {id} market {ticker} has no score"))?;
        let num = |k: &str| {
            v[k].as_f64()
                .ok_or_else(|| anyhow!("candidate {id} market {ticker}: score has no {k}"))
        };
        out.push(Member {
            total: num("total")?,
            from_c: num("from_c")? as u32,
            to_c: num("to_c")? as u32,
            window_min: num("window_min")? as u32,
            flow: features::from_score_json(&v),
            ticker,
        });
    }
    if out.is_empty() {
        bail!("candidate {id} has no markets");
    }
    out.sort_by(|a, b| b.total.total_cmp(&a.total));
    Ok(out)
}

/// Current markets by ticker.
async fn fetch_markets(deps: &Deps<'_>, tickers: &[String]) -> Result<HashMap<String, Market>> {
    Ok(deps
        .kalshi()
        .get_markets(tickers)
        .await?
        .into_iter()
        .map(|m| (m.ticker.clone(), m))
        .collect())
}

fn current_mid(m: &Market) -> Option<f64> {
    mid_c(m.yes_bid_c, m.yes_ask_c, m.last_c)
}

/// Policies that already have their decision (from an earlier attempt).
fn decided_policies(conn: &Connection, id: i64) -> rusqlite::Result<HashSet<String>> {
    conn.prepare("SELECT policy FROM policy_decisions WHERE candidate_id = ?1")?
        .query_map([id], |r| r.get(0))?
        .collect()
}

fn count_buys(conn: &Connection, id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM policy_decisions WHERE candidate_id = ?1 AND decision = 'buy'",
        [id],
        |r| r.get(0),
    )
}

// ---------------------------------------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------------------------------------

/// Investigate queued candidate `candidate_id` to its end (or a re-queue). `now_fn` is the clock (UTC unix
/// seconds) used for staleness, the prefilter and the trade time. `Err` only when the candidate is not queued
/// or its state cannot be written.
pub async fn run_one(
    deps: &Deps<'_>,
    candidate_id: i64,
    now_fn: &dyn Fn() -> i64,
) -> Result<FinalStatus> {
    let (conn, log) = (deps.conn, deps.log);
    let cand = load_candidate(conn, candidate_id)?;
    if cand.status != "queued" {
        bail!("candidate {candidate_id} is {}, not queued", cand.status);
    }
    transition(
        conn,
        log,
        candidate_id,
        "queued",
        "investigating",
        "start",
        None,
        None,
        json!({"attempt": cand.attempts + 1}),
        now_fn(),
    )?;

    // Deadlines in the LLM layer read the same clock as the staleness rule.
    let llm = Llm::new(deps.http, conn, log, deps.settings, deps.anthropic_base).with_clock(now_fn);
    let result = pipeline(deps, &llm, &cand, now_fn).await;
    let now = now_fn();
    match result {
        Ok(buys) => {
            transition(
                conn,
                log,
                candidate_id,
                "investigating",
                "decided",
                &format!("buys={buys}"),
                None,
                None,
                json!({"buys": buys}),
                now,
            )?;
            Ok(FinalStatus::Decided)
        }
        Err(e) => {
            let msg = format!("{e:#}");
            conn.execute(
                "INSERT INTO errors (ts, source, candidate_id, message) VALUES (?1, 'investigate', ?2, ?3)",
                params![now, candidate_id, msg],
            )?;
            let attempts = cand.attempts + 1;
            match RETRY_BACKOFF_S.get((attempts - 1) as usize) {
                Some(wait) => {
                    transition(
                        conn,
                        log,
                        candidate_id,
                        "investigating",
                        "queued",
                        "retry",
                        Some(attempts),
                        Some(now + wait),
                        json!({"error": msg, "attempt": attempts, "retry_after_s": wait}),
                        now,
                    )?;
                    Ok(FinalStatus::Requeued)
                }
                None => {
                    // One row per policy, always: the policies that never decided record the error.
                    let done = decided_policies(conn, candidate_id)?;
                    for policy in Policy::ALL {
                        if !done.contains(policy.as_str()) {
                            let row = Row::new(policy).no_buy("error", json!({"error": msg}));
                            record(deps.conn, deps.log, cand.id, cand.direction, row, now)?;
                        }
                    }
                    transition(
                        conn,
                        log,
                        candidate_id,
                        "investigating",
                        "failed",
                        "error",
                        Some(attempts),
                        None,
                        json!({"error": msg, "attempt": attempts}),
                        now,
                    )?;
                    Ok(FinalStatus::Failed)
                }
            }
        }
    }
}

/// What a policy sees of the best market at one moment.
struct View {
    /// Mid of the move's side, in cents (`None` without a quote).
    side_mid_c: Option<f64>,
    prefilter: Result<(), &'static str>,
    /// `Some(why)` when the policy is stale now.
    stale: Option<Value>,
}

/// The view of `best` (whose live market is `m`) at `now`. The R5 prefilter reads the live side mid, the close
/// time, the candidate's series tag and the best member's largest print; without a quote it fails as
/// `no_price`.
fn view(cand: &Candidate, best: &Member, m: &Market, now: i64) -> View {
    let mid = current_mid(m);
    let side_mid_c = mid.map(|mid| policy::side_price(cand.direction, mid));
    let prefilter = match side_mid_c {
        Some(side_mid_c) => policy::prefilter(&PrefilterInput {
            side_mid_c,
            close_ts: m.close_ts,
            now,
            series_tag: &cand.series_tag,
            max_print: best.flow.max_print,
        }),
        None => Err("no_price"),
    };
    let elapsed = now - cand.created_ts;
    let stale = if elapsed > MAX_ELAPSED_S {
        Some(json!({"stale": "elapsed_20min", "elapsed_s": elapsed}))
    } else {
        mid.filter(|&mid| {
            let from = f64::from(best.from_c);
            match cand.direction {
                Side::Yes => mid <= from,
                Side::No => mid >= from,
            }
        })
        .map(|mid| json!({"stale": "price_reversed", "mid_c": mid, "from_c": best.from_c}))
    };
    View {
        side_mid_c,
        prefilter,
        stale,
    }
}

/// What the pipeline shares with every policy step of one candidate.
struct Ctx<'a> {
    deps: &'a Deps<'a>,
    llm: &'a Llm<'a>,
    cand: &'a Candidate,
    /// Member markets, best first.
    members: &'a [Member],
    tickers: &'a [String],
    /// What the models are shown, built once on the first snapshot.
    input: &'a Investigation,
    /// `created_ts + MAX_ELAPSED_S`: the LLM calls' deadline, the same moment as the staleness rule.
    deadline: i64,
    /// A failed-R5 candidate in the shadow sample: the dossier and both decisions run, nothing is bought (not
    /// even when R5 passes on a policy's later view).
    sampled: bool,
    now_fn: &'a dyn Fn() -> i64,
}

impl Ctx<'_> {
    fn best(&self) -> &Member {
        &self.members[0]
    }

    fn now(&self) -> i64 {
        (self.now_fn)()
    }
}

/// The dossier step's outcome, as Q1 and Q2 see it.
enum DossierState {
    /// R5 failed on Q0's view and the candidate is not sampled: no research, no decision call.
    NotWanted,
    /// A dossier (its row id) to decide on: built now or reused from an earlier attempt.
    Ready(i64, Box<Dossier>),
    /// Not built: the governor refused it (`day`, `run`) or the loop's 80 % brake (`search_pressure`).
    CapSkipped(&'static str),
    /// The candidate's deadline passed before or during the research call.
    Stale,
    /// The research call failed (API, HTTP, bad JSON after the retry, ...).
    Error(String),
}

/// Load, search once, then run Q0, the dossier, Q1 and Q2 for the policies without a decision. Returns the
/// candidate's buys.
async fn pipeline(
    deps: &Deps<'_>,
    llm: &Llm<'_>,
    cand: &Candidate,
    now_fn: &dyn Fn() -> i64,
) -> Result<i64> {
    let (conn, id) = (deps.conn, cand.id);
    let members = load_members(conn, id)?;
    let tickers: Vec<String> = members.iter().map(|m| m.ticker.clone()).collect();
    let done = decided_policies(conn, id)?;
    let todo = |p: Policy| !done.contains(p.as_str());
    let best = &members[0];

    let markets = fetch_markets(deps, &tickers).await?;
    if !markets.contains_key(&best.ticker) {
        // Nothing to decide on: every policy records it, and the candidate is done (not retried).
        for policy in Policy::ALL.into_iter().filter(|&p| todo(p)) {
            let row = Row::new(policy).no_buy("market_unavailable", json!({"ticker": best.ticker}));
            record(conn, deps.log, id, cand.direction, row, now_fn())?;
        }
        return Ok(count_buys(conn, id)?);
    }

    // One Bing request on the market title, for the record (a retry does not repeat it).
    let searched: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM searches WHERE candidate_id = ?1)",
        [id],
        |r| r.get(0),
    )?;
    if !searched {
        let title = &markets[&best.ticker].title;
        news::search_title(deps.http, conn, deps.log, deps.news, title, id).await;
    }

    let input = build_input(conn, cand, &members, &markets, now_fn())?;

    // Q0 on the snapshot just read. Whether R5 passed on that view (and whether a failed candidate is in the
    // shadow sample) decides the dossier and the label pass; a retry reads both back from Q0's row.
    let (r5_passed, sampled) = if todo(Policy::Q0) {
        let v = view(cand, best, &markets[&best.ticker], now_fn());
        let r5_passed = v.prefilter.is_ok();
        let sampled = !r5_passed && policy::sampled(id, deps.settings.sample_non_r5);
        if r5_passed || sampled {
            labels::schedule(conn, id, cand.move_start_ts)?;
        }
        let row = run_q0(deps, cand, best, v, &markets, sampled, now_fn).await?;
        record(conn, deps.log, id, cand.direction, row, now_fn())?;
        (r5_passed, sampled)
    } else {
        let (r5_passed, sampled) = q0_verdict(conn, id)?;
        if r5_passed || sampled {
            labels::schedule(conn, id, cand.move_start_ts)?;
        }
        (r5_passed, sampled)
    };

    let llm_todo: Vec<Policy> = [Policy::Q1, Policy::Q2]
        .into_iter()
        .filter(|&p| todo(p))
        .collect();
    if llm_todo.is_empty() {
        return Ok(count_buys(conn, id)?);
    }
    let ctx = Ctx {
        deps,
        llm,
        cand,
        members: &members,
        tickers: &tickers,
        input: &input,
        deadline: cand.created_ts + MAX_ELAPSED_S,
        sampled,
        now_fn,
    };
    let dossier = dossier_step(&ctx, r5_passed).await?;
    for policy in llm_todo {
        // Each LLM policy decides on its own snapshot.
        let markets = fetch_markets(deps, &tickers).await?;
        let row = run_llm_policy(&ctx, policy, markets, &dossier).await?;
        record(conn, deps.log, id, cand.direction, row, now_fn())?;
    }
    Ok(count_buys(conn, id)?)
}

/// What Q0's stored row says: `(prefilter_ok, sampled)`; a row without a prefilter result (market unavailable,
/// an error) reads as a failed R5.
fn q0_verdict(conn: &Connection, id: i64) -> rusqlite::Result<(bool, bool)> {
    Ok(conn
        .query_row(
            "SELECT prefilter_ok, sampled FROM policy_decisions WHERE candidate_id = ?1 AND policy = 'Q0'",
            [id],
            |r| Ok((r.get::<_, Option<bool>>(0)?, r.get::<_, bool>(1)?)),
        )
        .optional()?
        .map(|(ok, sampled)| (ok.unwrap_or(false), sampled))
        .unwrap_or((false, false)))
}

/// Q0's row on the snapshot `markets`: R5 alone (`v` is its view of the best market), then the two fills.
async fn run_q0(
    deps: &Deps<'_>,
    cand: &Candidate,
    best: &Member,
    mut v: View,
    markets: &HashMap<String, Market>,
    sampled: bool,
    now_fn: &dyn Fn() -> i64,
) -> Result<Row> {
    let mut row = Row::new(Policy::Q0);
    row.sampled = sampled;
    row.seen(v.prefilter, v.side_mid_c);
    if let Some(why) = v.stale.take() {
        return Ok(row.no_buy("stale", why));
    }
    let limit = v.side_mid_c.map(policy::limit_maker_c).unwrap_or(99);
    if let Err(reason) = policy::decide(Policy::Q0, v.prefilter, None, limit) {
        return Ok(row.no_buy(reason.as_string(), json!({})));
    }
    open_fills(deps, cand, row, &best.ticker, markets, now_fn).await
}

/// The dossier for Q1 and Q2: reused when stored, else built when R5 passed on Q0's view or the candidate is
/// sampled, the loop allows a new research call and the deadline has not passed.
async fn dossier_step(ctx: &Ctx<'_>, r5_passed: bool) -> Result<DossierState> {
    let (deps, cand) = (ctx.deps, ctx.cand);
    if !(r5_passed || ctx.sampled) {
        return Ok(DossierState::NotWanted);
    }
    if let Some((id, d)) = dossier::load(deps.conn, cand.id)? {
        deps.log
            .log("dossier_reused", Some(cand.id), json!({"dossier_id": id}));
        return Ok(DossierState::Ready(id, Box::new(d)));
    }
    if !deps.search_allowed {
        return Ok(DossierState::CapSkipped("search_pressure"));
    }
    // No paid research for a candidate every policy will find stale: the client always sends a first
    // request, so the deadline is checked here before it.
    if ctx.now() >= ctx.deadline {
        return Ok(DossierState::Stale);
    }
    let built = dossier::build(
        ctx.llm,
        deps.conn,
        deps.log,
        cand.id,
        ctx.input,
        Some(ctx.deadline),
        ctx.sampled,
        ctx.now(),
    )
    .await;
    Ok(match built {
        Ok((id, d)) => DossierState::Ready(id, Box::new(d)),
        Err(LlmError::CapHit { scope }) => DossierState::CapSkipped(scope),
        Err(LlmError::Deadline) => DossierState::Stale,
        Err(e) => DossierState::Error(e.to_string()),
    })
}

/// The probability a `decisions_llm` row stores (a `bad_output` row keeps the number the model gave, if any).
fn llm_probability(conn: &Connection, decision_id: i64) -> rusqlite::Result<Option<f64>> {
    conn.query_row(
        "SELECT probability FROM decisions_llm WHERE id = ?1",
        [decision_id],
        |r| r.get(0),
    )
}

/// One LLM policy's row (Q1 or Q2): its view of the best market on the snapshot `markets`, the decision call
/// on `dossier`, then a fresh snapshot for the decision itself and the fills. Per-policy problems (staleness,
/// a refused call, a refused fill) are rows; only database and Kalshi read errors are `Err`.
async fn run_llm_policy(
    ctx: &Ctx<'_>,
    policy: Policy,
    markets: HashMap<String, Market>,
    dossier: &DossierState,
) -> Result<Row> {
    let (deps, cand, best) = (ctx.deps, ctx.cand, ctx.best());
    let mut row = Row::new(policy);
    row.sampled = ctx.sampled;
    let Some(m) = markets.get(&best.ticker) else {
        return Ok(row.no_buy("market_unavailable", json!({"ticker": best.ticker})));
    };
    let mut v = view(cand, best, m, ctx.now());
    row.seen(v.prefilter, v.side_mid_c);
    if let Some(why) = v.stale.take() {
        return Ok(row.no_buy("stale", why));
    }
    // A failed R5 ends the policy here unless the candidate is sampled. A sampled candidate always runs the
    // call as a shadow decision and never buys (spec 8), even when R5 passes on this later view: `shadow` is
    // the reason its row keeps (`prefilter:<why>` from this view, else `sampled`).
    let shadow: Option<String> = match v.prefilter {
        Err(why) if !ctx.sampled => {
            return Ok(row.no_buy(format!("prefilter:{why}"), json!({})));
        }
        Err(why) => Some(format!("prefilter:{why}")),
        Ok(()) if ctx.sampled => Some("sampled".to_string()),
        Ok(()) => None,
    };
    let (dossier_id, dossier) = match dossier {
        DossierState::Ready(id, d) => (*id, d.as_ref()),
        DossierState::NotWanted => {
            // R5 failed on Q0's view (so no dossier was wanted) but passes on this one.
            return Ok(row.no_buy("no_decision", json!({"dossier": "not_built"})));
        }
        DossierState::CapSkipped(scope) => {
            return Ok(row.no_buy(format!("cap_skipped:{scope}"), json!({"stage": "dossier"})));
        }
        DossierState::Stale => {
            return Ok(row.no_buy("stale", json!({"stage": "dossier_deadline"})));
        }
        DossierState::Error(e) => {
            return Ok(row.no_buy("dossier_error", json!({"error": e})));
        }
    };
    // The threshold the model is told: the maker limit at this view's side mid plus the margin. Without a
    // quote there is nothing to decide at (a sampled candidate with no price).
    let Some((limit_c, min_probability)) = review::buy_threshold(cand.direction, current_mid(m))
    else {
        return Ok(row.no_buy("prefilter:no_price", json!({})));
    };
    let hours = (m.close_ts - ctx.now()).div_euclid(3600);
    let side_mid = policy::side_price(cand.direction, current_mid(m).unwrap_or(f64::NAN));
    let card = dossier::card_for(side_mid, &cand.series_tag, Some(hours));
    let din = DecisionInput {
        investigation: ctx.input,
        dossier,
        limit_c,
        min_probability,
        card,
    };
    let before = ctx.now();
    let stored = match decide::run(
        ctx.llm,
        deps.conn,
        deps.log,
        cand.id,
        policy,
        &din,
        Some(ctx.deadline),
        before,
    )
    .await
    {
        Ok(stored) => stored,
        Err(LlmError::CapHit { scope }) => {
            let detail = json!({"stage": "decision", "dossier_id": dossier_id});
            return Ok(row.no_buy(format!("cap_skipped:{scope}"), detail));
        }
        Err(LlmError::Deadline) => {
            let detail = json!({"stage": "decision_deadline", "dossier_id": dossier_id});
            return Ok(row.no_buy("stale", detail));
        }
        Err(e) => {
            let detail = json!({"error": e.to_string(), "dossier_id": dossier_id});
            return Ok(row.no_buy("review_error", detail));
        }
    };
    row.llm_decision_id = Some(stored.id);
    let (decision, catalyst_used, probability) = match &stored.outcome {
        Outcome::Ok(reply) => (
            reply.decision.clone(),
            Some(reply.catalyst_used),
            Some(reply.probability),
        ),
        Outcome::BadOutput(_) => (
            "bad_output".to_string(),
            None,
            llm_probability(deps.conn, stored.id)?,
        ),
    };
    row.probability = probability;
    row.detail = json!({
        "dossier_id": dossier_id, "decision": decision, "catalyst_used": catalyst_used,
        "limit_shown_c": limit_c, "min_probability": min_probability,
    });
    if let Outcome::BadOutput(why) = &stored.outcome {
        row.detail["bad_output"] = json!(why);
    }

    if let Some(reason) = shadow {
        // Sampled candidate: what the policy would have done had R5 passed, and never a fill.
        let shadow_decision = match policy::decide(policy, Ok(()), Some(&stored.verdict), limit_c) {
            Ok(()) => json!({"shadow_decision": "shadow_buy"}),
            Err(reason) => {
                json!({"shadow_decision": "shadow_no_buy", "shadow_reason": reason.as_string()})
            }
        };
        return Ok(row.no_buy(reason, shadow_decision));
    }

    // The decision itself is taken on a fresh snapshot after the call.
    let markets = fetch_markets(deps, ctx.tickers).await?;
    let Some(m) = markets.get(&best.ticker) else {
        return Ok(row.no_buy("market_unavailable", json!({"ticker": best.ticker})));
    };
    let mut v = view(cand, best, m, ctx.now());
    row.seen(v.prefilter, v.side_mid_c);
    let review_s = ctx.now() - before;
    row.detail["review_s"] = json!(review_s);
    if let Some(mut why) = v.stale.take() {
        why["review_s"] = json!(review_s);
        return Ok(row.no_buy("stale", why));
    }
    let limit = v.side_mid_c.map(policy::limit_maker_c).unwrap_or(99);
    match policy::decide(policy, v.prefilter, Some(&stored.verdict), limit) {
        Ok(()) => open_fills(deps, cand, row, &best.ticker, &markets, ctx.now_fn).await,
        Err(reason) => Ok(row.no_buy(reason.as_string(), json!({}))),
    }
}

/// Add `extra`'s keys to the object `into` (a non-object `extra` goes under `refusal`).
fn merge_detail(into: &mut Value, extra: Value) {
    match (into.as_object_mut(), extra) {
        (Some(m), Value::Object(r)) => m.extend(r),
        (Some(m), other) => {
            m.insert("refusal".into(), other);
        }
        (None, _) => {}
    }
}

/// Buy `ticker` for `row.policy` with both shadow fills, and finish the row: the maker order first (a resting
/// order at the maker limit for the fixed-risk size; refused for exposure -> `no_buy` / `paper_event_exposure`
/// and no taker attempt), then the taker fill (a book walk to the taker limit; refused -> the buy stands as
/// `taker_refused:<why>` with the book detail and no `trade_id`).
async fn open_fills(
    deps: &Deps<'_>,
    cand: &Candidate,
    mut row: Row,
    ticker: &str,
    markets: &HashMap<String, Market>,
    now_fn: &dyn Fn() -> i64,
) -> Result<Row> {
    row.ticker = Some(ticker.to_string());
    let policy = row.policy;
    // A retried candidate whose earlier attempt opened this policy's taker trade but did not record the row:
    // the trade stands, the book is not touched again (the maker order is the one placed then).
    let existing_trade: Option<i64> = deps
        .conn
        .query_row(
            "SELECT id FROM paper_trades WHERE candidate_id = ?1 AND policy = ?2 AND fill_kind = 'taker'
             ORDER BY id LIMIT 1",
            params![cand.id, policy.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(trade_id) = existing_trade {
        let existing_order: Option<i64> = deps
            .conn
            .query_row(
                "SELECT id FROM maker_orders WHERE candidate_id = ?1 AND policy = ?2",
                params![cand.id, policy.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        let detail = json!({"reused_trade": true, "maker_order_id": existing_order});
        return Ok(row.bought(trade_id, detail));
    }
    let Some(m) = markets.get(ticker) else {
        return Ok(row.no_buy("no_price", json!({"ticker": ticker})));
    };
    let Some(side_mid) = current_mid(m).map(|mid| policy::side_price(cand.direction, mid)) else {
        return Ok(row.no_buy("no_price", json!({"ticker": ticker})));
    };
    row.side_mid_c = Some(side_mid);
    let size = policy::fixed_risk_contracts(side_mid);
    let limit_maker = policy::limit_maker_c(side_mid);
    let limit_taker = policy::limit_taker_c(side_mid);
    row.limit_c = Some(limit_maker);
    row.size = Some(size);
    let mut detail = json!({"limit_taker_c": limit_taker, "size": size,
                            "max_open_per_event": policy::MAX_OPEN_PER_EVENT});
    if size == 0 {
        return Ok(row.no_buy("size_too_small", detail));
    }
    // No paper position outside the run window (an investigation can start just before the run ends).
    let now = now_fn();
    if !matches!(
        crate::run::phase(deps.conn, now)?,
        crate::run::Phase::Active { .. }
    ) {
        return Ok(row.no_buy("run_ended", detail));
    }

    let order = maker::PlaceRequest {
        policy,
        candidate_id: cand.id,
        event_ticker: &cand.event_ticker,
        ticker,
        series_ticker: &m.series_ticker,
        side: cand.direction,
        limit_c: limit_maker,
        size,
        close_ts: m.close_ts,
        now,
    };
    match maker::place(deps.conn, deps.log, &order)? {
        PlaceOutcome::Placed(order_id) => detail["maker_order_id"] = json!(order_id),
        PlaceOutcome::Refused {
            why,
            detail: refusal,
        } => {
            merge_detail(&mut detail, refusal);
            return Ok(row.no_buy(format!("paper_{why}"), detail));
        }
    }

    let request = paper::OpenRequest {
        policy,
        candidate_id: cand.id,
        ticker,
        side: cand.direction,
        target: size,
        max_price_c: limit_taker,
        max_open_per_event: policy::MAX_OPEN_PER_EVENT,
        min_contracts: policy::MIN_CONTRACTS,
        now,
    };
    match paper::open_outcome(&deps.kalshi(), deps.conn, deps.log, &request).await? {
        OpenOutcome::Opened(trade_id) => Ok(row.bought(trade_id, detail)),
        OpenOutcome::Refused {
            why,
            detail: refusal,
        } => {
            // The refusal's own detail (for a book refusal: best ask, depth under the limit, top levels, raw
            // book path) is kept beside the fill detail; the maker order rests.
            merge_detail(&mut detail, refusal);
            Ok(row.bought_maker_only(why, detail))
        }
    }
}

/// What the dossier and the decisions are shown, built once per candidate: the member markets with their
/// live mids, the best member's bars from [`BARS_LEAD_MIN`] minutes before the move, its order flow, the
/// series tag and the best market's close time.
fn build_input(
    conn: &Connection,
    cand: &Candidate,
    members: &[Member],
    markets: &HashMap<String, Market>,
    now: i64,
) -> Result<Investigation> {
    let review_markets = members
        .iter()
        .map(|m| {
            let km = markets.get(&m.ticker);
            ReviewMarket {
                ticker: m.ticker.clone(),
                title: km.map(|k| k.title.clone()).unwrap_or_default(),
                subtitle: km.map(|k| k.subtitle.clone()).unwrap_or_default(),
                rules: km.map(|k| k.rules_primary.clone()).unwrap_or_default(),
                from_c: m.from_c,
                to_c: m.to_c,
                window_min: m.window_min,
                current_mid_c: km.and_then(current_mid),
            }
        })
        .collect();
    let best = &members[0];
    // Bars from 15 minutes before the move started up to now. `load_bars` reaches back 26 h from `now`, and a
    // policy is stale 20 minutes after the candidate was created, so the whole span is always loaded.
    let since = cand.move_start_ts - BARS_LEAD_MIN * 60;
    let bars = score::load_bars(conn, &best.ticker, now)?
        .into_iter()
        .filter(|b| b.ts >= since)
        .map(|b| ReviewBar {
            ts: b.ts,
            minute: (b.ts - cand.move_start_ts).div_euclid(60),
            mid_c: b.mid_c,
            volume: b.volume,
            taker_yes: b.taker_yes,
            taker_no: b.taker_no,
        })
        .collect();
    Ok(Investigation {
        direction: cand.direction,
        move_start_ts: cand.move_start_ts,
        now,
        markets: review_markets,
        bars_ticker: best.ticker.clone(),
        bars,
        flow: best.flow,
        series_tag: cand.series_tag.clone(),
        close_ts: markets.get(&best.ticker).map(|m| m.close_ts),
    })
}
