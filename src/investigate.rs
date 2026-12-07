//! Per-candidate investigation: the policy runner (spec sections 7 and 8.3).
//!
//! [`run_one`] takes one `queued` candidate to `decided` (or back to `queued` for a retry):
//!
//! queued -> investigating -> load, live markets, one Bing RSS request (stored, not read) -> P1, P0, P2, P3
//! ([`policy::RUN_ORDER`]: P1 needs no review and decides first) each decide into their own ledger -> decided
//! (reason `buys=<n>`).
//!
//! - **One row per policy.** Every policy writes exactly one `policy_decisions` row per candidate (with an
//!   `events` row `policy_decision` and a JSONL line), whatever happens to it: a buy with its `trade_id`, or a
//!   `no_buy` with its reason (`prefilter:<why>`, `sonnet_no_buy`, `probability`, `stale`,
//!   `cap_skipped:<scope>`, `review_error`, `market_unavailable`, `size_too_small`, `run_ended`,
//!   `paper_<why>`, ...). A retry skips the policies that already have their row.
//! - **Reviews.** P0 always gets the run-1 review ([`review::review_v1`]); P2 the v2 bars review and P3 the
//!   search review ([`review::review_v2`]), each only when the R4 prefilter passes, and P3 only while
//!   [`Deps::search_allowed`] (else `cap_skipped:search_pressure`). A review refused by the spend governor is
//!   that policy's `cap_skipped:<scope>`; a P2/P3 review whose tool loop or bad-JSON retry would start after the
//!   candidate's deadline (`created_ts + MAX_ELAPSED_S`) is that policy's `stale` (detail
//!   `{"stage":"review_deadline"}`); any other failed review is that policy's `review_error`. None is retried,
//!   nor does it stop the other policies.
//! - **Decision time and staleness** (spec section 7). Each policy decides on its own snapshot of the best
//!   market: at its turn, and again (fresh from Kalshi) when its review returns. The prefilter, the limit and
//!   the size use the live side mid of that snapshot. A policy that is stale at its decision time (more than
//!   [`MAX_ELAPSED_S`] after the candidate was created, or the best market's mid back at or past the move's
//!   starting price) records `no_buy` / `stale` for itself; the candidate and the other policies go on.
//! - **Other errors** (database, Kalshi market reads) re-queue the candidate with a backoff of 1, 4 and 16
//!   minutes ([`RETRY_BACKOFF_S`]; honoured by [`crate::candidates::next_queued`]); the fourth failure is
//!   `failed`. Every status change is a `candidate_state` row in `events` (and a JSONL line).
//!
//! Single-threaded by design: the SQLite connection is not `Send`, and candidates are handled one at a time.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::config::Settings;
use crate::decisions::{record, Row};
use crate::eventlog::EventLog;
use crate::features::{self, OrderFlow};
use crate::http::Http;
use crate::kalshi::{Client, Market, Side};
use crate::llm::{Llm, LlmError};
use crate::news::{self, NewsEndpoints};
use crate::paper::{self, OpenOutcome};
use crate::policy::{self, FillRule, Policy, PrefilterInput, ReviewKind, ReviewOutcome};
use crate::review::{self, Branch, Coverage, ReviewBar, ReviewInput, ReviewInputV2, ReviewMarket};
use crate::score;
use crate::watcher::mid_c;

/// A policy deciding later than this after the candidate was created is stale.
pub const MAX_ELAPSED_S: i64 = 20 * 60;
/// Wait before retry 1, 2 and 3 after a failed attempt; the failure after the third retry is final.
pub const RETRY_BACKOFF_S: [i64; 3] = [60, 4 * 60, 16 * 60];
/// Bars shown to Sonnet start this many minutes before the move started.
const BARS_LEAD_MIN: i64 = 15;
/// P0's run-1 fill: up to this many contracts, at no more than this price, one open trade per event.
const RUN1_TARGET: i64 = 25;
const RUN1_MAX_PRICE_C: u32 = 92;
const RUN1_MAX_OPEN_PER_EVENT: i64 = 1;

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
    /// P3's search review may run (the loop's search-pressure rule); `false` records P3 as
    /// `cap_skipped:search_pressure`.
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
/// `error` row (detail `{"reason":"restart"}`), so each failed candidate still has one row per policy. The
/// rows come first: a crash in between leaves the candidate `investigating` for the next boot to finish.
/// Returns how many candidates.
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
            "SELECT status, direction, move_start_ts, created_ts, attempts, COALESCE(series_tag, '')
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

/// Load, search once, then let every policy without a decision decide. Returns the candidate's buys.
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
    let todo: Vec<Policy> = policy::RUN_ORDER
        .into_iter()
        .filter(|p| !done.contains(p.as_str()))
        .collect();

    let markets = fetch_markets(deps, &tickers).await?;
    let Some(best_market) = markets.get(&members[0].ticker) else {
        // Nothing to decide on: every policy records it, and the candidate is done (not retried).
        for policy in todo {
            let detail = json!({"ticker": members[0].ticker});
            let row = Row::new(policy).no_buy("market_unavailable", detail);
            record(deps.conn, deps.log, cand.id, cand.direction, row, now_fn())?;
        }
        return Ok(count_buys(conn, id)?);
    };

    // One Bing request on the market title, for the record (a retry does not repeat it).
    let searched: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM searches WHERE candidate_id = ?1)",
        [id],
        |r| r.get(0),
    )?;
    if !searched {
        news::search_title(deps.http, conn, deps.log, deps.news, &best_market.title, id).await;
    }
    // P0's run-1 prompt reports the search as run 1 did for a candidate with no kept articles.
    let rss_ok: bool = conn.query_row(
        "SELECT COALESCE((SELECT ok FROM searches WHERE candidate_id = ?1 ORDER BY id DESC LIMIT 1), 0)",
        [id],
        |r| r.get(0),
    )?;
    let coverage = Coverage {
        rss_ok: u32::from(rss_ok),
        rss_failed: u32::from(!rss_ok),
        ..Coverage::default()
    };

    let input = build_input(conn, cand, &members, &markets, now_fn())?;
    let mut first = Some(markets);
    for policy in todo {
        // The first policy decides on the snapshot just read; each later one reads its own.
        let markets = match first.take() {
            Some(m) => m,
            None => fetch_markets(deps, &tickers).await?,
        };
        let row = run_policy(
            deps, llm, cand, &members, &input, &coverage, policy, markets, now_fn,
        )
        .await?;
        record(deps.conn, deps.log, cand.id, cand.direction, row, now_fn())?;
    }
    Ok(count_buys(conn, id)?)
}

/// What a policy sees of the best market at one moment.
struct View {
    /// Mid of the move's side, in cents (`None` without a quote).
    side_mid_c: Option<f64>,
    prefilter: Result<(), &'static str>,
    /// `Some(why)` when the policy is stale now.
    stale: Option<Value>,
}

/// The view of `best` (whose live market is `m`) at `now`. The prefilter reads the live side mid, the close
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

/// One policy's decision on the candidate, as its `policy_decisions` row. `markets` is the snapshot the
/// policy starts from. Per-policy problems (a failed or refused review, staleness, a refused fill) are rows;
/// only database and Kalshi read errors are `Err`.
#[allow(clippy::too_many_arguments)]
async fn run_policy(
    deps: &Deps<'_>,
    llm: &Llm<'_>,
    cand: &Candidate,
    members: &[Member],
    input: &ReviewInputV2,
    coverage: &Coverage,
    policy: Policy,
    mut markets: HashMap<String, Market>,
    now_fn: &dyn Fn() -> i64,
) -> Result<Row> {
    let best = &members[0];
    let mut row = Row::new(policy);
    let unavailable = || json!({"ticker": best.ticker});
    let Some(m) = markets.get(&best.ticker) else {
        return Ok(row.no_buy("market_unavailable", unavailable()));
    };
    let mut v = view(cand, best, m, now_fn());
    row.seen(v.prefilter, v.side_mid_c);
    if let Some(why) = v.stale.take() {
        return Ok(row.no_buy("stale", why));
    }

    // The review, if the policy has one and the prefilter lets it run.
    let mut outcome: Option<ReviewOutcome> = None;
    let mut review_ticker: Option<String> = None;
    if let Some(kind) = policy.review_kind() {
        let gated = kind != ReviewKind::BarsV1;
        if !(gated && v.prefilter.is_err()) {
            if kind == ReviewKind::Search && !deps.search_allowed {
                return Ok(row.no_buy("cap_skipped:search_pressure", json!({})));
            }
            let started = now_fn();
            match review(llm, deps.conn, cand, members, input, coverage, kind).await {
                Ok(r) => {
                    row.review_id = Some(r.review_id);
                    row.detail = json!({"review": r.detail});
                    outcome = Some(r.outcome);
                    review_ticker = r.ticker;
                }
                Err(LlmError::CapHit { scope }) => {
                    return Ok(row.no_buy(format!("cap_skipped:{scope}"), json!({})));
                }
                Err(LlmError::Deadline) => {
                    return Ok(row.no_buy("stale", json!({"stage": "review_deadline"})));
                }
                Err(e) => {
                    return Ok(row.no_buy("review_error", json!({"error": e.to_string()})));
                }
            }
            // The policy decides when its review returns, on a fresh snapshot.
            markets = fetch_markets(deps, &member_tickers(members)).await?;
            let Some(m) = markets.get(&best.ticker) else {
                return Ok(row.no_buy("market_unavailable", unavailable()));
            };
            v = view(cand, best, m, now_fn());
            row.seen(v.prefilter, v.side_mid_c);
            if let Some(mut why) = v.stale.take() {
                why["review_s"] = json!(now_fn() - started);
                return Ok(row.no_buy("stale", why));
            }
        }
    }

    // The policy rules. The limit only matters to P2/P3's probability margin, which needs a price (the
    // prefilter fails without one).
    let limit = v.side_mid_c.map(policy::limit_c).unwrap_or(99);
    if let Err(reason) = policy::decide(policy, v.prefilter, outcome.as_ref(), limit) {
        return Ok(row.no_buy(reason.as_string(), json!({})));
    }
    let ticker = match policy.review_kind() {
        None => best.ticker.clone(),
        // `decide` only buys on a review naming a member ticker.
        Some(_) => review_ticker.unwrap_or_else(|| best.ticker.clone()),
    };
    row.ticker = Some(ticker.clone());
    // The prefilter and the margin were checked on the best member; a filtered policy buying another member
    // checks them again on that member's own price, close time and largest print (P0 has no prefilter).
    if policy.uses_prefilter() && ticker != best.ticker {
        let chosen = members
            .iter()
            .find(|m| m.ticker == ticker)
            .expect("decide only buys a member ticker");
        let Some(m) = markets.get(&ticker) else {
            return Ok(row.no_buy("market_unavailable", json!({"ticker": ticker})));
        };
        let cv = view(cand, chosen, m, now_fn());
        row.seen(cv.prefilter, cv.side_mid_c);
        let limit = cv.side_mid_c.map(policy::limit_c).unwrap_or(99);
        if let Err(reason) = policy::decide(policy, cv.prefilter, outcome.as_ref(), limit) {
            return Ok(row.no_buy(
                reason.as_string(),
                json!({"best_member_passed": true, "best_ticker": best.ticker}),
            ));
        }
    }
    open_trade(deps, cand, row, &ticker, &markets, now_fn).await
}

/// Buy `ticker` for `row.policy` with the policy's fill rule, and finish the row.
async fn open_trade(
    deps: &Deps<'_>,
    cand: &Candidate,
    mut row: Row,
    ticker: &str,
    markets: &HashMap<String, Market>,
    now_fn: &dyn Fn() -> i64,
) -> Result<Row> {
    row.ticker = Some(ticker.to_string());
    // A retried candidate whose earlier attempt opened this policy's trade but did not record the row: the
    // trade stands, the book is not touched again.
    let existing: Option<i64> = deps
        .conn
        .query_row(
            "SELECT id FROM paper_trades WHERE candidate_id = ?1 AND policy = ?2 ORDER BY id LIMIT 1",
            params![cand.id, row.policy.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(trade_id) = existing {
        return Ok(row.bought(trade_id, json!({"reused_trade": true})));
    }
    let Some(side_mid) = markets
        .get(ticker)
        .and_then(current_mid)
        .map(|mid| policy::side_price(cand.direction, mid))
    else {
        return Ok(row.no_buy("no_price", json!({"ticker": ticker})));
    };
    row.side_mid_c = Some(side_mid);
    let (fill, target, max_price_c, max_open, min_contracts) = match row.policy.fill() {
        FillRule::Run1BookWalk => (
            "run1_book_walk",
            RUN1_TARGET,
            RUN1_MAX_PRICE_C,
            RUN1_MAX_OPEN_PER_EVENT,
            1,
        ),
        FillRule::Limit => (
            "limit",
            policy::fixed_risk_contracts(side_mid),
            policy::limit_c(side_mid),
            policy::MAX_OPEN_PER_EVENT,
            policy::MIN_CONTRACTS,
        ),
    };
    row.limit_c = Some(max_price_c);
    row.size = Some(target);
    let detail = json!({"fill": fill, "max_open_per_event": max_open});
    if target == 0 {
        return Ok(row.no_buy("size_too_small", detail));
    }
    // No paper trade outside the run window (an investigation can start just before the run ends).
    let now = now_fn();
    if !matches!(
        crate::run::phase(deps.conn, now)?,
        crate::run::Phase::Active { .. }
    ) {
        return Ok(row.no_buy("run_ended", detail));
    }
    let request = paper::OpenRequest {
        policy: row.policy,
        candidate_id: cand.id,
        ticker,
        side: cand.direction,
        target,
        max_price_c,
        max_open_per_event: max_open,
        min_contracts,
        now,
    };
    match paper::open_outcome(&deps.kalshi(), deps.conn, deps.log, &request).await? {
        OpenOutcome::Opened(trade_id) => Ok(row.bought(trade_id, detail)),
        OpenOutcome::Refused {
            why,
            detail: refusal,
        } => {
            // The refusal's own detail (for a book refusal: best ask, depth under the limit, top levels, raw
            // book path) is merged into what the row stores; a non-object detail goes under `refusal`.
            let mut merged = detail;
            match (merged.as_object_mut(), refusal) {
                (Some(m), Value::Object(r)) => m.extend(r),
                (Some(m), other) => {
                    m.insert("refusal".into(), other);
                }
                (None, _) => {}
            }
            Ok(row.no_buy(format!("paper_{why}"), merged))
        }
    }
}

fn member_tickers(members: &[Member]) -> Vec<String> {
    members.iter().map(|m| m.ticker.clone()).collect()
}

/// A review's result in the terms the runner needs.
struct Reviewed {
    review_id: i64,
    outcome: ReviewOutcome,
    /// The market Sonnet named.
    ticker: Option<String>,
    /// What to keep on the decision row.
    detail: Value,
}

/// Run the `kind` review. P0's `bars_v1` is the run-1 prompt with no articles (what run 1 sent when it kept
/// none): branch `unexplained`, no verdicts, `coverage` from the one Bing request (nothing kept or dropped),
/// no evidence fingerprint.
async fn review(
    llm: &Llm<'_>,
    conn: &Connection,
    cand: &Candidate,
    members: &[Member],
    input: &ReviewInputV2,
    coverage: &Coverage,
    kind: ReviewKind,
) -> Result<Reviewed, LlmError> {
    let tickers = member_tickers(members);
    match kind {
        ReviewKind::BarsV1 => {
            let v1 = ReviewInput {
                branch: Branch::Unexplained,
                direction: cand.direction,
                move_start_ts: cand.move_start_ts,
                markets: input.markets.clone(),
                bars_ticker: input.bars_ticker.clone(),
                bars: input.bars.clone(),
                verdicts: Vec::new(),
                relevant_articles: Vec::new(),
                coverage: coverage.clone(),
                evidence_fp: String::new(),
            };
            let r = review::review_v1(llm, conn, cand.id, &v1).await?;
            let review_id: i64 = conn.query_row(
                "SELECT MAX(id) FROM sonnet_reviews WHERE candidate_id = ?1 AND kind = 'bars_v1'",
                [cand.id],
                |row| row.get(0),
            )?;
            Ok(Reviewed {
                review_id,
                outcome: review::outcome_v1(&r, cand.direction, &tickers),
                ticker: r.ticker.clone(),
                detail: json!({"kind": "bars_v1", "decision": r.decision, "ticker": r.ticker,
                               "hallucination_found": r.hallucination_found,
                               "explained_by_public_info": r.explained_by_public_info}),
            })
        }
        ReviewKind::BarsV2 | ReviewKind::Search => {
            // No resume or retry starts after the moment the policy would be stale anyway.
            let deadline = cand.created_ts + MAX_ELAPSED_S;
            let (review_id, r) =
                review::review_v2_until(llm, conn, cand.id, kind, input, Some(deadline)).await?;
            Ok(Reviewed {
                review_id,
                outcome: review::outcome_v2(&r, cand.direction, &tickers),
                ticker: r.ticker.clone(),
                detail: json!({"kind": if kind == ReviewKind::Search { "search" } else { "bars_v2" },
                               "decision": r.decision, "ticker": r.ticker, "probability": r.probability,
                               "explained_by_public_info": r.explained_by_public_info}),
            })
        }
    }
}

/// What every review is shown, built once per candidate: the member markets with their live mids, the best
/// member's bars from [`BARS_LEAD_MIN`] minutes before the move, its order flow and the series tag.
fn build_input(
    conn: &Connection,
    cand: &Candidate,
    members: &[Member],
    markets: &HashMap<String, Market>,
    now: i64,
) -> Result<ReviewInputV2> {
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
    Ok(ReviewInputV2 {
        direction: cand.direction,
        move_start_ts: cand.move_start_ts,
        now,
        markets: review_markets,
        bars_ticker: best.ticker.clone(),
        bars,
        flow: best.flow,
        series_tag: cand.series_tag.clone(),
    })
}
