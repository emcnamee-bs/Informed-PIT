//! `informed-pit analysis`: the run-level tables of the day-15 analysis, read from the live database.
//!
//! Port of `scripts/analysis/run1_2.py` (the reference for the counterfactual and the buckets). Sections of
//! the JSON from [`build`]:
//!
//! - `funnel`: `candidates` created in the run window, how many are `decided`, how many passed Q0's
//!   prefilter (R5), how many real `dossiers` were built, and `buys` per policy: `buys` (policy rows with
//!   decision `buy`), `maker` and `taker` (paper trades of each fill kind) and `maker_unfilled` (maker orders
//!   that expired or closed unfilled).
//! - `policies`: keyed `"Q0 maker"`, `"Q0 taker"`, ... `"Q2 taker"`: that policy and fill kind's
//!   [`run::Verdict`] (`verdict`) plus `win_rate`, `avg_win_c` and `avg_loss_c` over its settled, non-void
//!   trades (`null` with none).
//! - `counterfactual`: what buying every candidate would have made. Each run-window candidate's best member
//!   (highest `score_json.total`) gives the price: [`COUNTERFACTUAL_CONTRACTS`] contracts on the candidate's
//!   direction at the member's `to_c` (yes) or `100 - to_c` (no), no slippage, [`kalshi::taker_fee_cents`] at
//!   the rounded price. Only candidates whose market resolved `yes` or `no` count; the rest are `unresolved`.
//!   Tables (each an ordered array of `{bucket, n, wins, win_rate, pnl_c, per_contract_c, avg_px}`):
//!   `by_policy_decision` (`Q0 buy`, `Q0 no_buy`, ... `Q2 no_buy`), `by_direction`, `by_series_tag`,
//!   `by_side_price` ([`SIDE_PRICE_BANDS`]), `by_max_print` ([`MAX_PRINT_BANDS`]) and `by_label`; `all` is the
//!   one overall row.
//! - `dossier`: the counterfactual bucketed by what the candidate's dossier said (candidates without a
//!   dossier are in no bucket): `by_catalyst` (`catalyst_before_close` / `no_catalyst`), `by_expectation`
//!   (`favours_move` / `against_move` / `silent`) and `by_already_explained` (`already_explained` /
//!   `not_explained`).
//! - `agreement`: over run-window candidates on which Q1 and Q2 both reached a model decision
//!   (`llm_decision_id` set on both policy rows): `n`, `agree` (same `buy` / `no_buy` call), `rate`,
//!   `q1_only_buys` (Q1 buy, Q2 not) and `q2_only_buys`.
//! - `selection`: per LLM policy (`Q1`, `Q2`), the counterfactual c/contract of the resolved candidates it
//!   bought (`n`, `policy_c_per_contract`) against the counterfactual c/contract of every resolved candidate
//!   Q0 bought (`q0_n`, `q0_c_per_contract`: the pool the policy chose from, since Q0 buys on R5 alone) and
//!   `diff_c`, the selection value. (A comparison on the same candidates would be the same number twice:
//!   both policies pay the same mid, so the pool is the baseline.)
//! - `maker_fills`: maker orders of run-window candidates: `orders`, `resolved` (not pending), `filled`
//!   (`filled` or `partial`), `unfilled`, `pending`, `fill_rate` (filled / resolved), `by_band` (the same per
//!   limit-price band, [`SIDE_PRICE_BANDS`]) and `by_time_to_fill` (filled orders by the time from placement
//!   to the filling print: `<15 min`, `15-60`, `60-240`; then `unfilled`).
//! - `labels`: candidate counts by derived label (every run-window candidate, resolved or not).
//! - `slippage`: keyed like `policies`, settled trades of resolved candidates: actual `pnl_c` against the
//!   counterfactual `pnl_c` of the same candidates, and `avg_slip_c`, the mean of `avg_price_c` minus the
//!   candidate's side price.
//! - `unresolved`, `fetch` (whether Kalshi was asked) and `fetch_errors` (lookups that failed this time).
//!
//! **Results cache.** A market's result is read from `kv` key `result:<ticker>`. When it is missing and
//! `fetch` is on, the market is fetched; a `yes` or `no` result (or any result on a `finalized`/`settled`
//! market, such as `scalar`) is stored there and never fetched again. Anything else (still open, no result
//! yet, a failed request) is not stored, so the next run asks again. Only `yes` and `no` enter the tables.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::kalshi;
use crate::labels::{self, Label};
use crate::policy::{FillKind, Policy};
use crate::run;

/// Contracts in the counterfactual position.
pub const COUNTERFACTUAL_CONTRACTS: i64 = 25;

/// Side-price buckets `[lo, hi)` in cents (same as `run1_2.py`).
pub const SIDE_PRICE_BANDS: [(i64, i64); 5] = [(0, 40), (40, 60), (60, 75), (75, 85), (85, 101)];

/// Biggest-single-print buckets `[lo, hi)` in contracts; `i64::MAX` is open-ended.
pub const MAX_PRINT_BANDS: [(i64, i64); 4] = [(0, 50), (50, 200), (200, 1000), (1000, i64::MAX)];

/// Time-to-fill buckets `(name, lo, hi)` in seconds `[lo, hi)` for filled maker orders (then `unfilled`).
pub const TIME_TO_FILL_BUCKETS: [(&str, i64, i64); 3] = [
    ("<15 min", 0, 900),
    ("15-60", 900, 3600),
    ("60-240", 3600, i64::MAX),
];

/// The dossier's `public_expectation` values, in table order.
const EXPECTATIONS: [&str; 3] = ["favours_move", "against_move", "silent"];

/// The derived labels, in the order the tables list them.
const LABELS: [Label; 5] = [
    Label::ExplainedAtReview,
    Label::ExplainedBeforeMove,
    Label::ExplainedLater,
    Label::NeverExplained,
    Label::Incomplete,
];

const RESULT_KEY_PREFIX: &str = "result:";
const NO_SERIES_TAG: &str = "(none)";

/// A run-window candidate with the member the counterfactual prices.
struct Cand {
    id: i64,
    direction: String,
    series_tag: String,
    best: Option<Best>,
}

struct Best {
    ticker: String,
    to_c: f64,
    max_print: f64,
}

/// A candidate with a `yes`/`no` result and its counterfactual outcome.
struct Cf {
    id: i64,
    direction: String,
    series_tag: String,
    label: &'static str,
    max_print: f64,
    /// Side price in cents.
    px: f64,
    win: bool,
    pnl_c: f64,
    /// Policy name to its decision (`buy` / `no_buy`).
    decisions: BTreeMap<String, String>,
}

/// `value` rounded to `places` decimals; a whole number becomes a JSON integer.
fn num(value: f64, places: i32) -> Value {
    let scale = 10f64.powi(places);
    let r = (value * scale).round() / scale;
    if r.fract() == 0.0 && r.abs() < 9e15 {
        Value::from(r as i64)
    } else {
        Value::from(r)
    }
}

fn counterfactual_pnl(direction: &str, result: &str, to_c: f64) -> (f64, f64, bool) {
    let px = if direction == "yes" {
        to_c
    } else {
        100.0 - to_c
    };
    let win = result == direction;
    let payout = if win {
        100 * COUNTERFACTUAL_CONTRACTS
    } else {
        0
    } as f64;
    let fee = kalshi::taker_fee_cents(COUNTERFACTUAL_CONTRACTS, px.round().max(0.0) as u32) as f64;
    (px, payout - COUNTERFACTUAL_CONTRACTS as f64 * px - fee, win)
}

fn band_name((lo, hi): (i64, i64)) -> String {
    if hi == i64::MAX {
        format!("[{lo},inf)")
    } else {
        format!("[{lo},{hi})")
    }
}

fn band_names(bands: &[(i64, i64)]) -> Vec<String> {
    bands.iter().map(|b| band_name(*b)).collect()
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// `"Q0 maker"`, the key of the per-policy, per-kind tables.
fn kind_key(policy: Policy, kind: FillKind) -> String {
    format!("{} {}", policy.as_str(), kind.as_str())
}

/// A fraction rounded to four places, kept a float (so `1.0` stays `1.0`).
fn frac(num: f64, den: f64) -> Value {
    if den == 0.0 {
        Value::Null
    } else {
        Value::from((num / den * 1e4).round() / 1e4)
    }
}

fn band_of(v: f64, bands: &[(i64, i64)]) -> Vec<String> {
    bands
        .iter()
        .filter(|(lo, hi)| v >= *lo as f64 && v < *hi as f64)
        .map(|b| band_name(*b))
        .collect()
}

/// `{n, wins, win_rate, pnl_c, per_contract_c, avg_px}` of a set of counterfactual outcomes.
fn bucket_row(items: &[&Cf]) -> Map<String, Value> {
    let n = items.len();
    let wins = items.iter().filter(|c| c.win).count();
    let pnl: f64 = items.iter().map(|c| c.pnl_c).sum();
    let px: f64 = items.iter().map(|c| c.px).sum();
    let ratio = |x: f64, places| {
        if n == 0 {
            Value::Null
        } else {
            num(x, places)
        }
    };
    let mut m = Map::new();
    m.insert("n".into(), json!(n));
    m.insert("wins".into(), json!(wins));
    m.insert("win_rate".into(), ratio(wins as f64 / n as f64, 4));
    m.insert("pnl_c".into(), num(pnl, 2));
    m.insert(
        "per_contract_c".into(),
        ratio(pnl / (COUNTERFACTUAL_CONTRACTS as f64 * n as f64), 2),
    );
    m.insert("avg_px".into(), ratio(px / n as f64, 2));
    m
}

/// One row per name in `names`, in that order, holding the items whose `keys` include the name.
fn grouped(items: &[Cf], names: &[String], keys: impl Fn(&Cf) -> Vec<String>) -> Value {
    Value::Array(
        names
            .iter()
            .map(|name| {
                let sub: Vec<&Cf> = items.iter().filter(|c| keys(c).contains(name)).collect();
                let mut row = bucket_row(&sub);
                row.insert("bucket".into(), json!(name));
                Value::Object(row)
            })
            .collect(),
    )
}

fn cacheable_result(m: &kalshi::Market) -> Option<String> {
    let result = m.result.as_deref().filter(|r| !r.is_empty())?;
    let settled = matches!(m.status.as_str(), "finalized" | "settled");
    (matches!(result, "yes" | "no") || settled).then(|| result.to_string())
}

/// Cached (and, with `fetch`, fetched) results for `tickers`, plus how many fetches failed.
async fn load_results(
    client: &kalshi::Client<'_>,
    conn: &Connection,
    tickers: &BTreeSet<String>,
    fetch: bool,
) -> Result<(BTreeMap<String, String>, usize)> {
    let mut results = BTreeMap::new();
    let mut errors = 0;
    for ticker in tickers {
        let key = format!("{RESULT_KEY_PREFIX}{ticker}");
        if let Some(r) = run::kv_get(conn, &key)? {
            results.insert(ticker.clone(), r);
        } else if fetch {
            match client.get_market(ticker).await {
                Ok(m) => {
                    if let Some(r) = cacheable_result(&m) {
                        run::kv_set(conn, &key, &r)?;
                        results.insert(ticker.clone(), r);
                    }
                }
                Err(_) => errors += 1,
            }
        }
    }
    Ok((results, errors))
}

fn load_candidates(conn: &Connection, start: i64, end: i64) -> Result<Vec<Cand>> {
    let mut stmt = conn.prepare(
        "SELECT id, direction, COALESCE(series_tag, '') FROM candidates
         WHERE created_ts >= ?1 AND created_ts < ?2 ORDER BY id",
    )?;
    let rows = stmt
        .query_map([start, end], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut members = conn.prepare(
        "SELECT ticker, score_json FROM candidate_markets WHERE candidate_id = ?1 ORDER BY ticker",
    )?;
    let mut out = Vec::new();
    for (id, direction, tag) in rows {
        let mut best: Option<(f64, Best)> = None;
        let ms = members
            .query_map([id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (ticker, json) in ms {
            let Some(v) = json.and_then(|j| serde_json::from_str::<Value>(&j).ok()) else {
                continue;
            };
            let (Some(total), Some(to_c)) = (v["total"].as_f64(), v["to_c"].as_f64()) else {
                continue;
            };
            if best.as_ref().is_none_or(|(t, _)| total > *t) {
                best = Some((
                    total,
                    Best {
                        ticker,
                        to_c,
                        max_print: v["max_print"].as_f64().unwrap_or(0.0),
                    },
                ));
            }
        }
        out.push(Cand {
            id,
            direction,
            series_tag: if tag.is_empty() {
                NO_SERIES_TAG.to_string()
            } else {
                tag
            },
            best: best.map(|(_, b)| b),
        });
    }
    Ok(out)
}

/// Count of rows for a query with `?1 = start`, `?2 = end`.
fn count(conn: &Connection, sql: &str, start: i64, end: i64) -> rusqlite::Result<i64> {
    conn.query_row(sql, params![start, end], |r| r.get(0))
}

fn funnel(conn: &Connection, start: i64, end: i64) -> Result<Value> {
    let in_window = "c.created_ts >= ?1 AND c.created_ts < ?2";
    let per_policy = |sql: &str, policy: Policy| -> rusqlite::Result<i64> {
        conn.query_row(sql, params![start, end, policy.as_str()], |r| r.get(0))
    };
    let mut buys = Map::new();
    for p in Policy::ALL {
        let trades = |kind: FillKind| {
            per_policy(
                &format!(
                    "SELECT COUNT(*) FROM paper_trades t JOIN candidates c ON c.id = t.candidate_id
                     WHERE {in_window} AND t.policy = ?3 AND t.fill_kind = '{}'",
                    kind.as_str()
                ),
                p,
            )
        };
        buys.insert(
            p.as_str().to_string(),
            json!({
                "buys": per_policy(
                    &format!(
                        "SELECT COUNT(*) FROM policy_decisions d JOIN candidates c ON c.id = d.candidate_id
                         WHERE {in_window} AND d.policy = ?3 AND d.decision = 'buy'"
                    ),
                    p,
                )?,
                "maker": trades(FillKind::Maker)?,
                "taker": trades(FillKind::Taker)?,
                "maker_unfilled": per_policy(
                    &format!(
                        "SELECT COUNT(*) FROM maker_orders o JOIN candidates c ON c.id = o.candidate_id
                         WHERE {in_window} AND o.policy = ?3 AND o.status = 'unfilled'"
                    ),
                    p,
                )?,
            }),
        );
    }
    Ok(json!({
        "candidates": count(conn, &format!("SELECT COUNT(*) FROM candidates c WHERE {in_window}"), start, end)?,
        "decided": count(conn, &format!("SELECT COUNT(*) FROM candidates c WHERE {in_window} AND c.status = 'decided'"), start, end)?,
        "prefilter_passed": count(
            conn,
            &format!(
                "SELECT COUNT(*) FROM candidates c WHERE {in_window}
                 AND EXISTS (SELECT 1 FROM policy_decisions d
                             WHERE d.candidate_id = c.id AND d.policy = 'Q0' AND d.prefilter_ok = 1)"
            ),
            start,
            end,
        )?,
        "dossiers": count(
            conn,
            &format!(
                "SELECT COUNT(*) FROM dossiers d JOIN candidates c ON c.id = d.candidate_id
                 WHERE {in_window} AND d.sampled = 0"
            ),
            start,
            end,
        )?,
        "buys": buys,
    }))
}

fn policies(conn: &Connection, now: i64) -> Result<Value> {
    let verdicts = run::load_verdicts_by_kind(conn, now)?;
    let mut out = Map::new();
    for ((policy, kind), verdict) in verdicts {
        let settled: Vec<_> = run::settled_trades(conn, Some(policy), Some(kind), i64::MAX)?
            .into_iter()
            .filter(|t| !t.void)
            .collect();
        let wins: Vec<f64> = settled
            .iter()
            .filter(|t| t.pnl_c > 0)
            .map(|t| t.pnl_c as f64)
            .collect();
        let losses: Vec<f64> = settled
            .iter()
            .filter(|t| t.pnl_c <= 0)
            .map(|t| t.pnl_c as f64)
            .collect();
        let mean =
            |v: &[f64]| (!v.is_empty()).then(|| num(v.iter().sum::<f64>() / v.len() as f64, 2));
        out.insert(
            kind_key(policy, kind),
            json!({
                "verdict": verdict,
                "win_rate": (!settled.is_empty()).then(|| num(wins.len() as f64 / settled.len() as f64, 4)),
                "avg_win_c": mean(&wins),
                "avg_loss_c": mean(&losses),
            }),
        );
    }
    Ok(Value::Object(out))
}

/// Actual settled P&L against the counterfactual of the same candidates, per policy and fill kind.
fn slippage(conn: &Connection, cfs: &BTreeMap<i64, &Cf>) -> Result<Value> {
    #[derive(Default)]
    struct Acc {
        n: usize,
        actual: i64,
        counterfactual: f64,
        slip: f64,
    }
    let mut acc: BTreeMap<String, Acc> = Policy::ALL
        .iter()
        .flat_map(|p| FillKind::ALL.map(|k| (kind_key(*p, k), Acc::default())))
        .collect();
    let mut stmt = conn.prepare(
        "SELECT t.policy || ' ' || t.fill_kind, t.candidate_id, t.avg_price_c, s.pnl_c FROM paper_trades t
         JOIN settlements s ON s.trade_id = t.id WHERE s.result IN ('yes', 'no') ORDER BY t.id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (key, candidate_id, avg_price_c, pnl_c) in rows {
        let Some(cf) = cfs.get(&candidate_id) else {
            continue;
        };
        let a = acc.entry(key).or_default();
        a.n += 1;
        a.actual += pnl_c;
        a.counterfactual += cf.pnl_c;
        a.slip += avg_price_c - cf.px;
    }
    Ok(Value::Object(
        acc.into_iter()
            .map(|(policy, a)| {
                (
                    policy,
                    json!({
                        "n": a.n,
                        "actual_pnl_c": a.actual,
                        "counterfactual_pnl_c": num(a.counterfactual, 2),
                        "diff_c": num(a.actual as f64 - a.counterfactual, 2),
                        "avg_slip_c": (a.n > 0).then(|| num(a.slip / a.n as f64, 2)),
                    }),
                )
            })
            .collect(),
    ))
}

fn decisions_of(
    conn: &Connection,
    candidate_id: i64,
) -> rusqlite::Result<BTreeMap<String, String>> {
    let mut stmt = conn.prepare(
        "SELECT policy, decision FROM policy_decisions WHERE candidate_id = ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([candidate_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// What a candidate's dossier said (the fields the cross-tabs bucket on).
struct DossierInfo {
    already_explained: bool,
    catalyst_before_close: bool,
    expectation: String,
}

fn load_dossiers(
    conn: &Connection,
    start: i64,
    end: i64,
) -> rusqlite::Result<BTreeMap<i64, DossierInfo>> {
    let mut stmt = conn.prepare(
        "SELECT d.candidate_id, d.already_explained, d.catalyst_before_close, d.public_expectation
         FROM dossiers d JOIN candidates c ON c.id = d.candidate_id
         WHERE c.created_ts >= ?1 AND c.created_ts < ?2",
    )?;
    let rows = stmt.query_map([start, end], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            DossierInfo {
                already_explained: r.get::<_, i64>(1)? == 1,
                catalyst_before_close: r.get::<_, i64>(2)? == 1,
                expectation: r.get(3)?,
            },
        ))
    })?;
    rows.collect()
}

/// The counterfactual bucketed by the dossier's answers (candidates without a dossier fall in no bucket).
fn dossier_tables(cfs: &[Cf], infos: &BTreeMap<i64, DossierInfo>) -> Value {
    let pick = |c: &Cf, f: &dyn Fn(&DossierInfo) -> String| -> Vec<String> {
        infos.get(&c.id).map(|d| vec![f(d)]).unwrap_or_default()
    };
    let yes_no = |flag: bool, yes: &str, no: &str| if flag { yes } else { no }.to_string();
    json!({
        "by_catalyst": grouped(cfs, &names(&["catalyst_before_close", "no_catalyst"]), |c| {
            pick(c, &|d: &DossierInfo| yes_no(d.catalyst_before_close, "catalyst_before_close", "no_catalyst"))
        }),
        "by_expectation": grouped(cfs, &names(&EXPECTATIONS), |c| {
            pick(c, &|d: &DossierInfo| d.expectation.clone())
        }),
        "by_already_explained": grouped(cfs, &names(&["already_explained", "not_explained"]), |c| {
            pick(c, &|d: &DossierInfo| yes_no(d.already_explained, "already_explained", "not_explained"))
        }),
    })
}

/// Q1 against Q2 on the run-window candidates where both reached a model decision.
fn agreement(conn: &Connection, start: i64, end: i64) -> rusqlite::Result<Value> {
    let mut stmt = conn.prepare(
        "SELECT q1.decision, q2.decision FROM candidates c
         JOIN policy_decisions q1 ON q1.candidate_id = c.id AND q1.policy = 'Q1' AND q1.llm_decision_id IS NOT NULL
         JOIN policy_decisions q2 ON q2.candidate_id = c.id AND q2.policy = 'Q2' AND q2.llm_decision_id IS NOT NULL
         WHERE c.created_ts >= ?1 AND c.created_ts < ?2",
    )?;
    let pairs = stmt
        .query_map([start, end], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let n = pairs.len();
    let agree = pairs.iter().filter(|(a, b)| a == b).count();
    let only = |first: bool| {
        pairs
            .iter()
            .filter(|(a, b)| {
                if first {
                    a == "buy" && b != "buy"
                } else {
                    b == "buy" && a != "buy"
                }
            })
            .count()
    };
    Ok(json!({
        "n": n,
        "agree": agree,
        "rate": frac(agree as f64, n as f64),
        "q1_only_buys": only(true),
        "q2_only_buys": only(false),
    }))
}

/// Per LLM policy, the counterfactual c/contract of what it bought against Q0's pool (see the module docs).
fn selection(cfs: &[Cf]) -> Value {
    let bought = |c: &&Cf, p: Policy| c.decisions.get(p.as_str()).is_some_and(|d| d == "buy");
    let per_contract = |items: &[&Cf]| {
        (!items.is_empty()).then(|| {
            items.iter().map(|c| c.pnl_c).sum::<f64>()
                / (COUNTERFACTUAL_CONTRACTS as f64 * items.len() as f64)
        })
    };
    let q0: Vec<&Cf> = cfs.iter().filter(|c| bought(c, Policy::Q0)).collect();
    let q0_pc = per_contract(&q0);
    let mut out = Map::new();
    for p in Policy::ALL.into_iter().filter(|p| p.uses_llm()) {
        let mine: Vec<&Cf> = cfs.iter().filter(|c| bought(c, p)).collect();
        let pc = per_contract(&mine);
        out.insert(
            p.as_str().to_string(),
            json!({
                "n": mine.len(),
                "policy_c_per_contract": pc.map(|x| num(x, 2)),
                "q0_n": q0.len(),
                "q0_c_per_contract": q0_pc.map(|x| num(x, 2)),
                "diff_c": pc.zip(q0_pc).map(|(a, b)| num(a - b, 2)),
            }),
        );
    }
    Value::Object(out)
}

/// Maker orders of run-window candidates: fill rate overall, by limit-price band and by time to fill.
fn maker_fills(conn: &Connection, start: i64, end: i64) -> rusqlite::Result<Value> {
    #[derive(Default)]
    struct Tally {
        orders: usize,
        resolved: usize,
        filled: usize,
        unfilled: usize,
    }
    impl Tally {
        fn add(&mut self, status: &str) {
            self.orders += 1;
            match status {
                "filled" | "partial" => {
                    self.resolved += 1;
                    self.filled += 1;
                }
                "unfilled" => {
                    self.resolved += 1;
                    self.unfilled += 1;
                }
                _ => {}
            }
        }
        fn json(&self, bucket: Option<&str>) -> Value {
            let mut m = Map::new();
            if let Some(b) = bucket {
                m.insert("bucket".into(), json!(b));
            }
            m.insert("orders".into(), json!(self.orders));
            m.insert("resolved".into(), json!(self.resolved));
            m.insert("filled".into(), json!(self.filled));
            m.insert("unfilled".into(), json!(self.unfilled));
            m.insert(
                "fill_rate".into(),
                frac(self.filled as f64, self.resolved as f64),
            );
            Value::Object(m)
        }
    }
    let mut stmt = conn.prepare(
        "SELECT o.limit_c, o.status, t.opened_ts - o.placed_ts
         FROM maker_orders o JOIN candidates c ON c.id = o.candidate_id
         LEFT JOIN paper_trades t ON t.id = o.trade_id
         WHERE c.created_ts >= ?1 AND c.created_ts < ?2 ORDER BY o.id",
    )?;
    let rows = stmt
        .query_map([start, end], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut all = Tally::default();
    let mut bands: Vec<(String, Tally)> = band_names(&SIDE_PRICE_BANDS)
        .into_iter()
        .map(|b| (b, Tally::default()))
        .collect();
    let mut ttf: Vec<usize> = vec![0; TIME_TO_FILL_BUCKETS.len()];
    for (limit_c, status, fill_s) in &rows {
        all.add(status);
        for name in band_of(*limit_c as f64, &SIDE_PRICE_BANDS) {
            if let Some((_, t)) = bands.iter_mut().find(|(b, _)| *b == name) {
                t.add(status);
            }
        }
        if let (Some(s), "filled" | "partial") = (fill_s, status.as_str()) {
            for (i, (_, lo, hi)) in TIME_TO_FILL_BUCKETS.iter().enumerate() {
                if *s >= *lo && *s < *hi {
                    ttf[i] += 1;
                }
            }
        }
    }
    let mut by_time: Vec<Value> = TIME_TO_FILL_BUCKETS
        .iter()
        .zip(&ttf)
        .map(|((name, _, _), n)| json!({"bucket": name, "n": n}))
        .collect();
    by_time.push(json!({"bucket": "unfilled", "n": all.unfilled}));
    let mut out = all.json(None);
    let o = out.as_object_mut().expect("object");
    o.insert("pending".into(), json!(all.orders - all.resolved));
    o.insert(
        "by_band".into(),
        Value::Array(
            bands
                .iter()
                .map(|(b, t)| t.json(Some(b.as_str())))
                .collect(),
        ),
    );
    o.insert("by_time_to_fill".into(), Value::Array(by_time));
    Ok(out)
}

/// The analysis as one JSON object (see the module docs). With `fetch` on, missing results are requested from
/// Kalshi through `client` (its rate gate applies) and the final ones are cached in `kv`; with it off only the
/// cache is read.
pub async fn build(
    client: &kalshi::Client<'_>,
    conn: &Connection,
    now: i64,
    fetch: bool,
) -> Result<Value> {
    let (start, end) = run::run_window(conn)?.unwrap_or((i64::MIN, i64::MAX));
    let cands = load_candidates(conn, start, end)?;
    let tickers: BTreeSet<String> = cands
        .iter()
        .filter_map(|c| c.best.as_ref().map(|b| b.ticker.clone()))
        .collect();
    let (results, fetch_errors) = load_results(client, conn, &tickers, fetch).await?;

    let mut label_counts: BTreeMap<&str, usize> = LABELS.iter().map(|l| (l.as_str(), 0)).collect();
    let mut cfs: Vec<Cf> = Vec::new();
    for c in &cands {
        let label = labels::label_of(conn, c.id)?.as_str();
        *label_counts.entry(label).or_default() += 1;
        let Some(best) = &c.best else { continue };
        let Some(result) = results
            .get(&best.ticker)
            .filter(|r| matches!(r.as_str(), "yes" | "no"))
        else {
            continue;
        };
        let (px, pnl_c, win) = counterfactual_pnl(&c.direction, result, best.to_c);
        cfs.push(Cf {
            id: c.id,
            direction: c.direction.clone(),
            series_tag: c.series_tag.clone(),
            label,
            max_print: best.max_print,
            px,
            win,
            pnl_c,
            decisions: decisions_of(conn, c.id)?,
        });
    }
    let unresolved = cands.len() - cfs.len();

    let decision_names: Vec<String> = Policy::ALL
        .iter()
        .flat_map(|p| ["buy", "no_buy"].map(|d| format!("{} {d}", p.as_str())))
        .collect();
    let tag_names: Vec<String> = cfs
        .iter()
        .map(|c| c.series_tag.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let label_names: Vec<String> = LABELS.iter().map(|l| l.as_str().to_string()).collect();
    let all: Vec<&Cf> = cfs.iter().collect();
    let counterfactual = json!({
        "contracts": COUNTERFACTUAL_CONTRACTS,
        "candidates": cands.len(),
        "resolved": cfs.len(),
        "unresolved": unresolved,
        "all": Value::Object(bucket_row(&all)),
        "by_policy_decision": grouped(&cfs, &decision_names, |c| {
            c.decisions.iter().map(|(p, d)| format!("{p} {d}")).collect()
        }),
        "by_direction": grouped(&cfs, &["yes".to_string(), "no".to_string()], |c| vec![c.direction.clone()]),
        "by_series_tag": grouped(&cfs, &tag_names, |c| vec![c.series_tag.clone()]),
        "by_side_price": grouped(&cfs, &band_names(&SIDE_PRICE_BANDS), |c| band_of(c.px, &SIDE_PRICE_BANDS)),
        "by_max_print": grouped(&cfs, &band_names(&MAX_PRINT_BANDS), |c| band_of(c.max_print, &MAX_PRINT_BANDS)),
        "by_label": grouped(&cfs, &label_names, |c| vec![c.label.to_string()]),
    });
    let by_id: BTreeMap<i64, &Cf> = cfs.iter().map(|c| (c.id, c)).collect();
    let dossiers = load_dossiers(conn, start, end)?;
    Ok(json!({
        "funnel": funnel(conn, start, end)?,
        "policies": policies(conn, now)?,
        "counterfactual": counterfactual,
        "dossier": dossier_tables(&cfs, &dossiers),
        "agreement": agreement(conn, start, end)?,
        "selection": selection(&cfs),
        "maker_fills": maker_fills(conn, start, end)?,
        "labels": label_counts,
        "slippage": slippage(conn, &by_id)?,
        "unresolved": unresolved,
        "fetch": fetch,
        "fetch_errors": fetch_errors,
    }))
}

// ---------------------------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------------------------

/// A cell: `-` for null, integers as is, other numbers with two decimals, strings as is.
fn cell(v: &Value) -> String {
    match v {
        Value::Null => "-".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        Value::Number(n) => format!("{:.2}", n.as_f64().unwrap_or(0.0)),
        other => other.to_string(),
    }
}

/// A number with two decimals always (`-` for null), so a column of averages lines up.
fn dec(v: &Value) -> String {
    v.as_f64().map_or("-".to_string(), |f| format!("{f:.2}"))
}

/// A fraction as a whole percent (`-` for null).
fn pct(v: &Value) -> String {
    v.as_f64()
        .map_or("-".to_string(), |f| format!("{:.0}%", 100.0 * f))
}

/// Aligned columns: the first left-aligned, the rest right-aligned, two spaces apart, indented two spaces.
fn table(out: &mut String, headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (w, c) in widths.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let parts: Vec<String> = cells
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(i, (c, w))| {
                if i == 0 {
                    format!("{c:<w$}")
                } else {
                    format!("{c:>w$}")
                }
            })
            .collect();
        format!("  {}\n", parts.join("  ").trim_end())
    };
    out.push_str(&line(headers.to_vec()));
    for r in rows {
        out.push_str(&line(r.iter().map(String::as_str).collect()));
    }
}

const BUCKET_HEADERS: [&str; 7] = [
    "bucket",
    "n",
    "wins",
    "win%",
    "pnl_c",
    "c/contract",
    "avg_px",
];

fn bucket_cells(r: &Value) -> Vec<String> {
    vec![
        cell(&r["bucket"]),
        cell(&r["n"]),
        cell(&r["wins"]),
        pct(&r["win_rate"]),
        cell(&r["pnl_c"]),
        dec(&r["per_contract_c"]),
        dec(&r["avg_px"]),
    ]
}

fn rows_of(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// The six `"Q0 maker"` .. `"Q2 taker"` keys, in table order.
fn kind_keys() -> Vec<String> {
    Policy::ALL
        .iter()
        .flat_map(|p| FillKind::ALL.map(|k| kind_key(*p, k)))
        .collect()
}

/// The analysis as readable text: a header per section (`FUNNEL`, `POLICIES`, `COUNTERFACTUAL (25 contracts at
/// the candidate price)`, `DOSSIER`, `AGREEMENT`, `SELECTION`, `MAKER FILLS`, `LABELS`, `SLIPPAGE`), aligned
/// columns, then the unresolved count and the fetch mode.
pub fn text(v: &Value) -> String {
    let mut out = String::new();

    out.push_str("FUNNEL\n");
    let f = &v["funnel"];
    table(
        &mut out,
        &["candidates", "decided", "prefilter_passed", "dossiers"],
        &[vec![
            cell(&f["candidates"]),
            cell(&f["decided"]),
            cell(&f["prefilter_passed"]),
            cell(&f["dossiers"]),
        ]],
    );
    let rows: Vec<Vec<String>> = Policy::ALL
        .iter()
        .map(|p| {
            let b = &f["buys"][p.as_str()];
            vec![
                p.as_str().to_string(),
                cell(&b["buys"]),
                cell(&b["maker"]),
                cell(&b["taker"]),
                cell(&b["maker_unfilled"]),
            ]
        })
        .collect();
    table(
        &mut out,
        &[
            "policy",
            "buys",
            "maker_fills",
            "taker_fills",
            "maker_unfilled",
        ],
        &rows,
    );

    out.push_str("\nPOLICIES\n");
    let rows: Vec<Vec<String>> = kind_keys()
        .iter()
        .map(|key| {
            let pv = &v["policies"][key.as_str()];
            let vd = &pv["verdict"];
            vec![
                key.clone(),
                cell(&vd["label"]),
                cell(&vd["n"]),
                cell(&vd["voids"]),
                cell(&vd["events"]),
                cell(&vd["pnl_c"]),
                dec(&vd["mean_c_per_contract"]),
                dec(&vd["ci_lo"]),
                dec(&vd["ci_hi"]),
                pct(&pv["win_rate"]),
                dec(&pv["avg_win_c"]),
                dec(&pv["avg_loss_c"]),
                if vd["provisional"] == true {
                    "yes"
                } else {
                    "no"
                }
                .to_string(),
            ]
        })
        .collect();
    table(
        &mut out,
        &[
            "policy",
            "verdict",
            "n",
            "voids",
            "events",
            "pnl_c",
            "c/contract",
            "ci_lo",
            "ci_hi",
            "win%",
            "avg_win_c",
            "avg_loss_c",
            "provisional",
        ],
        &rows,
    );

    let cf = &v["counterfactual"];
    out.push_str("\nCOUNTERFACTUAL (25 contracts at the candidate price)\n");
    out.push_str(&format!(
        "  {} of {} candidates resolved yes or no\n",
        cell(&cf["resolved"]),
        cell(&cf["candidates"])
    ));
    let mut overall = cf["all"].clone();
    overall["bucket"] = json!("all");
    table(&mut out, &BUCKET_HEADERS, &[bucket_cells(&overall)]);
    for (key, title) in [
        ("by_policy_decision", "by policy decision"),
        ("by_direction", "by direction"),
        ("by_series_tag", "by series tag"),
        ("by_side_price", "by side price (cents)"),
        ("by_max_print", "by biggest single print (contracts)"),
    ] {
        out.push_str(&format!("\n  {title}\n"));
        let rows: Vec<Vec<String>> = rows_of(&cf[key]).iter().map(bucket_cells).collect();
        table(&mut out, &BUCKET_HEADERS, &rows);
    }

    out.push_str("\nDOSSIER (counterfactual by what the dossier said)\n");
    let d = &v["dossier"];
    for (key, title) in [
        ("by_catalyst", "by catalyst before close"),
        ("by_expectation", "by public expectation"),
        ("by_already_explained", "by already explained"),
    ] {
        out.push_str(&format!("  {title}\n"));
        let rows: Vec<Vec<String>> = rows_of(&d[key]).iter().map(bucket_cells).collect();
        table(&mut out, &BUCKET_HEADERS, &rows);
    }

    out.push_str("\nAGREEMENT (Q1 vs Q2 where both reached a model decision)\n");
    let a = &v["agreement"];
    table(
        &mut out,
        &["n", "agree", "rate", "q1_only_buys", "q2_only_buys"],
        &[vec![
            cell(&a["n"]),
            cell(&a["agree"]),
            pct(&a["rate"]),
            cell(&a["q1_only_buys"]),
            cell(&a["q2_only_buys"]),
        ]],
    );

    out.push_str(
        "\nSELECTION (counterfactual c/contract of the policy's buys against Q0's pool)\n",
    );
    let rows: Vec<Vec<String>> = Policy::ALL
        .iter()
        .filter(|p| p.uses_llm())
        .map(|p| {
            let s = &v["selection"][p.as_str()];
            vec![
                p.as_str().to_string(),
                cell(&s["n"]),
                dec(&s["policy_c_per_contract"]),
                cell(&s["q0_n"]),
                dec(&s["q0_c_per_contract"]),
                dec(&s["diff_c"]),
            ]
        })
        .collect();
    table(
        &mut out,
        &[
            "policy",
            "n",
            "c/contract",
            "q0_n",
            "q0 c/contract",
            "diff_c",
        ],
        &rows,
    );

    out.push_str("\nMAKER FILLS\n");
    let m = &v["maker_fills"];
    out.push_str(&format!(
        "  {} orders, {} resolved, {} filled, {} unfilled, {} pending, fill rate {}\n",
        cell(&m["orders"]),
        cell(&m["resolved"]),
        cell(&m["filled"]),
        cell(&m["unfilled"]),
        cell(&m["pending"]),
        pct(&m["fill_rate"])
    ));
    out.push_str("  by limit price (cents)\n");
    let rows: Vec<Vec<String>> = rows_of(&m["by_band"])
        .iter()
        .map(|r| {
            vec![
                cell(&r["bucket"]),
                cell(&r["orders"]),
                cell(&r["resolved"]),
                cell(&r["filled"]),
                cell(&r["unfilled"]),
                pct(&r["fill_rate"]),
            ]
        })
        .collect();
    table(
        &mut out,
        &[
            "bucket", "orders", "resolved", "filled", "unfilled", "fill%",
        ],
        &rows,
    );
    out.push_str("  by time to fill (minutes)\n");
    let rows: Vec<Vec<String>> = rows_of(&m["by_time_to_fill"])
        .iter()
        .map(|r| vec![cell(&r["bucket"]), cell(&r["n"])])
        .collect();
    table(&mut out, &["bucket", "n"], &rows);

    out.push_str("\nLABELS\n");
    let rows: Vec<Vec<String>> = rows_of(&cf["by_label"])
        .iter()
        .map(|r| {
            let mut cells = bucket_cells(r);
            // The label's candidate count (every run-window candidate) goes in front of its counterfactual.
            let name = cells[0].clone();
            cells.insert(1, cell(&v["labels"][name.as_str()]));
            cells
        })
        .collect();
    table(
        &mut out,
        &[
            "label",
            "candidates",
            "resolved",
            "wins",
            "win%",
            "pnl_c",
            "c/contract",
            "avg_px",
        ],
        &rows,
    );

    out.push_str("\nSLIPPAGE\n");
    let rows: Vec<Vec<String>> = kind_keys()
        .iter()
        .map(|key| {
            let s = &v["slippage"][key.as_str()];
            vec![
                key.clone(),
                cell(&s["n"]),
                cell(&s["actual_pnl_c"]),
                cell(&s["counterfactual_pnl_c"]),
                cell(&s["diff_c"]),
                dec(&s["avg_slip_c"]),
            ]
        })
        .collect();
    table(
        &mut out,
        &[
            "policy",
            "n",
            "actual_pnl_c",
            "counterfactual_pnl_c",
            "diff_c",
            "avg_slip_c",
        ],
        &rows,
    );

    out.push_str(&format!(
        "\nunresolved: {} (no yes/no result, left out of the counterfactual)\n",
        cell(&v["unresolved"])
    ));
    let errors = v["fetch_errors"].as_u64().unwrap_or(0);
    out.push_str(&if v["fetch"] == true {
        format!("fetch: on (missing results asked of Kalshi, final ones cached; {errors} lookups failed)\n")
    } else {
        "fetch: off (cache only)\n".to_string()
    });
    out
}
