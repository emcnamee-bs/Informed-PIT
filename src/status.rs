//! `status.json` for wall tile 15 (spec section 12): built from the database, written atomically every minute.
//!
//! Three policies are paper-traded side by side under the R5 prefilter: Q0 the rules alone, Q1 the rules plus a
//! Haiku dossier and a Sonnet decision, Q2 the same dossier and a Haiku decision. The headline `verdict` is
//! Q0's; `verdicts` and `policies[]` carry all three.
//!
//! Definitions the tile relies on:
//! - **lights** (`ok` / `warn` / `down`, or `off` when the phase switches the part off): the watcher, scorer,
//!   settlement and labeller are periodic, judged on the age of their last success (heartbeat in `kv`) against
//!   their period (ok within 3 periods and no error in the last hour, warn within 10 periods, else down). The
//!   labeller (period 60 s) writes no heartbeat while paused, not started or finished, so it is `off` then
//!   rather than down. RSS, Haiku, Sonnet and the search tool only run for candidates, so they are judged on
//!   the last hour: no failure is ok (idle included), failures next to successes warn, only failures is down.
//!   `search` is the activity of `llm_calls` rows with `search_count > 0`. An LLM call fails only when its
//!   status is not `ok` or `pause_turn` (a resumed server tool loop is a success). A missing key overrides
//!   that: no `ANTHROPIC_API_KEY` while the run is active puts Haiku and Sonnet at down (no investigation
//!   can work).
//! - **today**: candidates created on the current UTC day by status (`decided`, `stale`, `failed`, `queued`);
//!   `bought_by_policy` counts `policy_decisions` rows with decision `buy` for those candidates;
//!   `dedup_suppressed` counts suppressed repeat scores.
//! - **funnel** (run totals): `math_pit` candidates created in the run window, `prefilter_passed` of those the
//!   ones whose Q0 decision row has `prefilter_ok = 1`, `p3_buys` Q0 paper trades opened in the run window (the
//!   v2 key name, kept for the tile hook until the v3 status feed lands).
//! - **trades**: all-policy totals; `settled` counts every settlement, `voids` those that resolved neither
//!   yes nor no (R21: left out of a verdict's `n`, its range and the win rate). `policies[]` splits the same
//!   counts per policy (plus `open` and `pnl_c`) next to that policy's verdict.
//! - **labels**: run-window candidates by derived label (`labels::label_of`), and `labels` rows by status
//!   (`passes_pending` = `pending`, `passes_deferred` = `cap_deferred`).
//! - **spend**: LLM spend in USD and web searches (`llm_calls.search_count`) today and over the run;
//!   `search_allowed` is false once day or run spend passes 80 % of its cap (new dossiers stop).
//! - **series.days**: one point per UTC day of the run. `open_mtm_c` is the unrealised P&L of positions open at
//!   the end of that day, marked at the last stored mid (`contracts x mid - cost - fee`). `pnl_cum_c`,
//!   `win_rate_cum` and the `ci_*` fields are Q0's; `pnl_cum_c_by_policy` is the settled P&L up to that day's
//!   end for each policy. Spend is LLM spend; `net_after_costs_cum_c = pnl_cum_c - spend in cents`.
//! - **score_hist**: scores stored in the last 24 h in 10-point buckets from 40 (empty when there are none).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::config::Settings;
use crate::labels::{self, Label};
use crate::llm::Model;
use crate::policy::{FillKind, Policy};
use crate::run::{self, day_start, utc_date, Phase, DAY_S, KV_DEDUP_PREFIX, KV_HB_PREFIX};

const HOUR_S: i64 = 3600;

fn count(conn: &Connection, sql: &str, p: impl rusqlite::Params) -> rusqlite::Result<i64> {
    conn.query_row(sql, p, |r| r.get(0))
}

fn periodic_light(last: Option<i64>, errors_1h: i64, period: i64, now: i64) -> &'static str {
    match last {
        None => "down",
        Some(t) if now - t > 10 * period => "down",
        Some(t) if now - t > 3 * period || errors_1h > 0 => "warn",
        Some(_) => "ok",
    }
}

fn activity_light(ok_1h: i64, failed_1h: i64) -> &'static str {
    match (ok_1h, failed_1h) {
        (_, 0) => "ok",
        (0, _) => "down",
        _ => "warn",
    }
}

/// SQL fragment: an LLM call that did not fail (a `pause_turn` is a resumed tool loop, not a failure).
const LLM_OK: &str = "status IN ('ok', 'pause_turn')";

fn lights(
    conn: &Connection,
    settings: &Settings,
    phase: Phase,
    paused: bool,
    now: i64,
) -> rusqlite::Result<Value> {
    let hour = now - HOUR_S;
    let errors = |source: &str| {
        count(
            conn,
            "SELECT COUNT(*) FROM errors WHERE source = ?1 AND ts >= ?2",
            params![source, hour],
        )
    };
    let hb = |part: &str| run::kv_i64(conn, &format!("{KV_HB_PREFIX}{part}"));
    let searches = |source: &str| -> rusqlite::Result<&'static str> {
        let ok = count(
            conn,
            "SELECT COUNT(*) FROM searches WHERE source = ?1 AND ts >= ?2 AND ok = 1",
            params![source, hour],
        )?;
        let failed = count(
            conn,
            "SELECT COUNT(*) FROM searches WHERE source = ?1 AND ts >= ?2 AND ok = 0",
            params![source, hour],
        )?;
        Ok(activity_light(ok, failed))
    };
    let llm = |model: Model| -> rusqlite::Result<&'static str> {
        if settings.anthropic_key.is_none() && matches!(phase, Phase::Active { .. }) {
            return Ok("down");
        }
        let ok = count(
            conn,
            &format!("SELECT COUNT(*) FROM llm_calls WHERE model_requested = ?1 AND ts >= ?2 AND {LLM_OK}"),
            params![model.id(), hour],
        )?;
        let failed = count(
            conn,
            &format!(
                "SELECT COUNT(*) FROM llm_calls WHERE model_requested = ?1 AND ts >= ?2 AND NOT ({LLM_OK})"
            ),
            params![model.id(), hour],
        )?;
        Ok(activity_light(ok, failed))
    };
    let search = || -> rusqlite::Result<&'static str> {
        let ok = count(
            conn,
            &format!(
                "SELECT COUNT(*) FROM llm_calls WHERE search_count > 0 AND ts >= ?1 AND {LLM_OK}"
            ),
            [hour],
        )?;
        let failed = count(
            conn,
            &format!(
                "SELECT COUNT(*) FROM llm_calls WHERE search_count > 0 AND ts >= ?1 AND NOT ({LLM_OK})"
            ),
            [hour],
        )?;
        Ok(activity_light(ok, failed))
    };
    let watching = phase.watching();
    let periodic = |part: &str, period: i64, on: bool| -> rusqlite::Result<&'static str> {
        Ok(if on {
            periodic_light(hb(part)?, errors(part)?, period, now)
        } else {
            "off"
        })
    };
    Ok(json!({
        "watcher": periodic("watcher", 60, watching)?,
        "scorer": periodic("scorer", 60, watching)?,
        "rss": searches("rss")?,
        "haiku": llm(Model::Haiku)?,
        "sonnet": llm(Model::Sonnet)?,
        "search": search()?,
        "labeller": periodic(
            "labeller",
            60,
            !paused && !matches!(phase, Phase::NotStarted | Phase::Finished),
        )?,
        "settlement": periodic("settlement", 600, phase != Phase::Finished)?,
    }))
}

fn today(conn: &Connection, now: i64) -> rusqlite::Result<Value> {
    let (from, to) = (day_start(now), day_start(now) + DAY_S);
    let by_status = |status: &str| {
        count(
            conn,
            "SELECT COUNT(*) FROM candidates WHERE created_ts >= ?1 AND created_ts < ?2 AND status = ?3",
            params![from, to, status],
        )
    };
    let bought = |policy: Policy| {
        count(
            conn,
            "SELECT COUNT(*) FROM policy_decisions d JOIN candidates c ON c.id = d.candidate_id
             WHERE c.created_ts >= ?1 AND c.created_ts < ?2 AND d.policy = ?3 AND d.decision = 'buy'",
            params![from, to, policy.as_str()],
        )
    };
    let mut bought_by_policy = serde_json::Map::new();
    for p in Policy::ALL {
        bought_by_policy.insert(p.as_str().to_string(), json!(bought(p)?));
    }
    let dedup = run::kv_i64(conn, &format!("{KV_DEDUP_PREFIX}{}", utc_date(now)))?.unwrap_or(0);
    Ok(json!({
        "candidates": count(
            conn,
            "SELECT COUNT(*) FROM candidates WHERE created_ts >= ?1 AND created_ts < ?2",
            params![from, to],
        )?,
        "decided": by_status("decided")?,
        "stale": by_status("stale")?,
        "failed": by_status("failed")?,
        "queued": by_status("queued")?,
        "bought_by_policy": bought_by_policy,
        "dedup_suppressed": dedup,
    }))
}

/// Funnel counts for run-window candidates and trades whose event (creation, trade opening) falls in
/// `[from, to)`.
fn funnel(conn: &Connection, window: (i64, i64), from: i64, to: i64) -> rusqlite::Result<Value> {
    let (start, end) = window;
    Ok(json!({
        "math_pit": count(
            conn,
            "SELECT COUNT(*) FROM candidates WHERE created_ts >= ?1 AND created_ts < ?2
             AND created_ts >= ?3 AND created_ts < ?4",
            params![start, end, from, to],
        )?,
        "prefilter_passed": count(
            conn,
            "SELECT COUNT(*) FROM candidates c WHERE c.created_ts >= ?1 AND c.created_ts < ?2
             AND c.created_ts >= ?3 AND c.created_ts < ?4
             AND EXISTS (SELECT 1 FROM policy_decisions d
                         WHERE d.candidate_id = c.id AND d.policy = 'Q0' AND d.prefilter_ok = 1)",
            params![start, end, from, to],
        )?,
        "p3_buys": count(
            conn,
            "SELECT COUNT(*) FROM paper_trades WHERE policy = 'Q0' AND opened_ts >= ?1 AND opened_ts < ?2
             AND opened_ts >= ?3 AND opened_ts < ?4",
            params![start, end, from, to],
        )?,
    }))
}

/// Unrealised P&L (cents) of the positions open at `at`, marked at the last stored mid before `at`.
fn open_mtm_c(conn: &Connection, at: i64) -> rusqlite::Result<i64> {
    let mut stmt = conn.prepare(
        "SELECT p.side, p.contracts, p.cost_c, p.fee_c, p.avg_price_c,
                (SELECT s.mid_c FROM snapshots s WHERE s.ticker = p.ticker AND s.ts < ?1
                 AND s.mid_c IS NOT NULL ORDER BY s.ts DESC LIMIT 1)
         FROM paper_trades p LEFT JOIN settlements st ON st.trade_id = p.id
         WHERE p.opened_ts < ?1 AND (st.id IS NULL OR st.settled_ts >= ?1)",
    )?;
    let rows = stmt.query_map([at], |r| {
        let side: String = r.get(0)?;
        let contracts: i64 = r.get(1)?;
        let cost: i64 = r.get(2)?;
        let fee: i64 = r.get(3)?;
        let avg: f64 = r.get(4)?;
        let mid: Option<f64> = r.get(5)?;
        let price = match (mid, side.as_str()) {
            (Some(m), "no") => 100.0 - m,
            (Some(m), _) => m,
            (None, _) => avg,
        };
        Ok(contracts as f64 * price - cost as f64 - fee as f64)
    })?;
    let mut total = 0.0;
    for r in rows {
        total += r?;
    }
    Ok(total.round() as i64)
}

fn series(conn: &Connection, phase: Phase, now: i64) -> rusqlite::Result<Vec<Value>> {
    let Some((start, end)) = run::run_window(conn)? else {
        return Ok(Vec::new());
    };
    if now < start {
        return Ok(Vec::new());
    }
    let last = if phase == Phase::Finished {
        let last_settled: Option<i64> =
            conn.query_row("SELECT MAX(settled_ts) FROM settlements", [], |r| r.get(0))?;
        end.max(last_settled.unwrap_or(end))
    } else {
        now
    };
    let mut days = Vec::new();
    let mut d = day_start(start);
    while d <= last {
        let day_end = (d + DAY_S).min(last + 1);
        let f = funnel(conn, (start, end), d, d + DAY_S)?;
        // The verdict figures are on maker fills (spec section 7); Task 9 adds the taker figures beside them.
        let settled = run::settled_trades(conn, Some(Policy::Q0), Some(FillKind::Maker), day_end)?;
        let v = run::verdict(&settled);
        // Voids are not wins or losses (ruling R21).
        let decided: Vec<_> = settled.iter().filter(|t| !t.void).collect();
        let wins = decided.iter().filter(|t| t.pnl_c > 0).count();
        let win_rate = (!decided.is_empty()).then(|| wins as f64 / decided.len() as f64);
        let spend = run::spend_between(conn, start, day_end)?;
        let mut by_policy = serde_json::Map::new();
        for p in Policy::ALL {
            let pnl: i64 = if p == Policy::Q0 {
                v.pnl_c
            } else {
                run::settled_trades(conn, Some(p), Some(FillKind::Maker), day_end)?
                    .iter()
                    .map(|t| t.pnl_c)
                    .sum()
            };
            by_policy.insert(p.as_str().to_string(), json!(pnl));
        }
        days.push(json!({
            "date": utc_date(d),
            "math_pit": f["math_pit"],
            "prefilter_passed": f["prefilter_passed"],
            "p3_buys": f["p3_buys"],
            "pnl_cum_c": v.pnl_c,
            "pnl_cum_c_by_policy": by_policy,
            "open_mtm_c": open_mtm_c(conn, day_end)?,
            "win_rate_cum": win_rate,
            "pnl_per_contract_cum_c": v.mean_c_per_contract,
            "ci_lo_c": v.ci_lo,
            "ci_hi_c": v.ci_hi,
            "spend_cum_usd": spend,
            "net_after_costs_cum_c": v.pnl_c - (spend * 100.0).round() as i64,
        }));
        d += DAY_S;
    }
    Ok(days)
}

/// One entry per policy, Q0 first: settled and open trades, voids, settled P&L and the verdict.
fn policies(conn: &Connection, verdicts: &BTreeMap<Policy, run::Verdict>) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for p in Policy::ALL {
        let settled = |extra: &str| {
            count(
                conn,
                &format!(
                    "SELECT COUNT(*) FROM settlements s JOIN paper_trades t ON t.id = s.trade_id
                     WHERE t.policy = ?1 {extra}"
                ),
                [p.as_str()],
            )
        };
        out.push(json!({
            "policy": p.as_str(),
            "settled": settled("")?,
            "open": count(
                conn,
                "SELECT COUNT(*) FROM paper_trades WHERE policy = ?1 AND status = 'open'",
                [p.as_str()],
            )?,
            "voids": settled("AND s.result NOT IN ('yes', 'no')")?,
            "pnl_c": count(
                conn,
                "SELECT COALESCE(SUM(s.pnl_c), 0) FROM settlements s JOIN paper_trades t ON t.id = s.trade_id
                 WHERE t.policy = ?1",
                [p.as_str()],
            )?,
            "verdict": serde_json::to_value(&verdicts[&p])?,
        }));
    }
    Ok(out)
}

/// Derived labels of the run-window candidates and the label passes still to run.
fn label_counts(conn: &Connection, window: Option<(i64, i64)>) -> rusqlite::Result<Value> {
    let (start, end) = window.unwrap_or((0, 0));
    let mut stmt =
        conn.prepare("SELECT id FROM candidates WHERE created_ts >= ?1 AND created_ts < ?2")?;
    let ids = stmt
        .query_map([start, end], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut n: BTreeMap<&'static str, i64> = BTreeMap::new();
    for id in ids {
        *n.entry(labels::label_of(conn, id)?.as_str()).or_default() += 1;
    }
    let get = |l: Label| n.get(l.as_str()).copied().unwrap_or(0);
    let passes = |status: &str| {
        count(
            conn,
            "SELECT COUNT(*) FROM labels l JOIN candidates c ON c.id = l.candidate_id
             WHERE l.status = ?1 AND c.created_ts >= ?2 AND c.created_ts < ?3",
            params![status, start, end],
        )
    };
    Ok(json!({
        "explained_at_review": get(Label::ExplainedAtReview),
        "explained_before_move": get(Label::ExplainedBeforeMove),
        "explained_later": get(Label::ExplainedLater),
        "never_explained": get(Label::NeverExplained),
        "incomplete": get(Label::Incomplete),
        "passes_pending": passes("pending")?,
        "passes_deferred": passes("cap_deferred")?,
    }))
}

/// Web searches (`llm_calls.search_count`) with `since <= ts < until`.
fn searches_between(conn: &Connection, since: i64, until: i64) -> rusqlite::Result<i64> {
    count(
        conn,
        "SELECT COALESCE(SUM(search_count), 0) FROM llm_calls WHERE ts >= ?1 AND ts < ?2",
        params![since, until],
    )
}

fn score_hist(conn: &Connection, now: i64) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT MIN(CAST(score / 10 AS INTEGER), 9) * 10 AS b, COUNT(*) FROM scores
         WHERE ts > ?1 AND ts <= ?2 GROUP BY b ORDER BY b",
    )?;
    let found: Vec<(i64, i64)> = stmt
        .query_map(params![now - DAY_S, now], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    Ok((4..10)
        .map(|b| {
            let n = found
                .iter()
                .find(|(k, _)| *k == b * 10)
                .map_or(0, |(_, n)| *n);
            let to = if b == 9 { 100 } else { b * 10 + 10 };
            json!({"from": b * 10, "to": to, "n": n})
        })
        .collect())
}

fn current_task(conn: &Connection, phase: Phase, paused: bool) -> rusqlite::Result<String> {
    let investigating: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, event_ticker FROM candidates WHERE status = 'investigating' ORDER BY id LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    if let Some((id, event)) = investigating {
        return Ok(format!("investigating candidate {id} ({event})"));
    }
    let markets = count(conn, "SELECT COUNT(*) FROM markets WHERE active = 1", [])?;
    let open = run::open_trades(conn)?;
    Ok(match phase {
        Phase::Active { .. } if paused => {
            format!("paused: watching {markets} markets, no new investigations")
        }
        Phase::NotStarted => format!("warm-up: watching {markets} markets (run not started)"),
        Phase::Active { .. } => format!("watching {markets} markets"),
        Phase::SettlementOnly => format!("settlement only: {open} open trades"),
        Phase::Finished => "finished".to_string(),
    })
}

/// Everything the tile shows, as of `now` (UTC unix seconds).
pub fn build(conn: &Connection, settings: &Settings, now: i64) -> Result<Value> {
    let phase = run::phase(conn, now)?;
    let window = run::run_window(conn)?;
    let paused = run::is_paused(conn, &settings.data_dir)?;
    let day = window
        .filter(|(s, _)| now >= *s)
        .map(|(s, _)| (now - s) / DAY_S + 1);
    let funnel_total = match window {
        Some(w) => funnel(conn, w, i64::MIN, i64::MAX)?,
        None => json!({"math_pit": 0, "prefilter_passed": 0, "p3_buys": 0}),
    };
    let verdicts = run::load_verdicts(conn, now)?;
    let verdicts_json: BTreeMap<&str, &run::Verdict> =
        verdicts.iter().map(|(p, v)| (p.as_str(), v)).collect();
    let run_since = window.map_or(0, |w| w.0);
    Ok(json!({
        "phase": phase.as_str(),
        "day": day,
        "run_start": window.map(|w| w.0),
        "run_end": window.map(|w| w.1),
        "paused": paused,
        "cap_hit": run::cap_hit(conn, settings, now)?,
        "lights": lights(conn, settings, phase, paused, now)?,
        "today": today(conn, now)?,
        "trades": {
            "open": run::open_trades(conn)?,
            "settled": count(conn, "SELECT COUNT(*) FROM settlements", [])?,
            "voids": count(
                conn,
                "SELECT COUNT(*) FROM settlements WHERE result NOT IN ('yes', 'no')",
                [],
            )?,
            "pnl_c": count(conn, "SELECT COALESCE(SUM(pnl_c), 0) FROM settlements", [])?,
        },
        "verdict": serde_json::to_value(&verdicts[&Policy::Q0])?,
        "verdicts": serde_json::to_value(&verdicts_json)?,
        "policies": policies(conn, &verdicts)?,
        "labels": label_counts(conn, window)?,
        "search_allowed": run::search_allowed(conn, settings, now)?,
        "spend": {
            "today_usd": run::spend_today(conn, now)?,
            "run_usd": run::spend_run(conn, now)?,
            "day_cap": settings.daily_usd_cap,
            "run_cap": settings.run_usd_cap,
            "searches_today": searches_between(conn, day_start(now), day_start(now) + DAY_S)?,
            "searches_run": searches_between(conn, run_since, now + 1)?,
        },
        "funnel": funnel_total,
        "series": {"days": series(conn, phase, now)?},
        "score_hist": score_hist(conn, now)?,
        "current_task": current_task(conn, phase, paused)?,
        "updated_ts": now,
    }))
}

/// Build and write `<data_dir>/status.json` atomically (temp file, then rename).
pub fn write(conn: &Connection, settings: &Settings, now: i64) -> Result<()> {
    let value = build(conn, settings, now)?;
    write_to(&settings.data_dir, &value)
}

fn write_to(dir: &Path, value: &Value) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join("status.json.tmp");
    let path = dir.join("status.json");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(())
}
