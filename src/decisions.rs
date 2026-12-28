//! `policy_decisions` rows (spec section 7): one per candidate and policy, each with a `policy_decision` event
//! and a JSONL line. The investigator builds a [`Row`] per policy and writes it with [`record`].

use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::eventlog::EventLog;
use crate::kalshi::Side;
use crate::policy::Policy;
use crate::review::side_str;

/// One `policy_decisions` row being built.
pub(crate) struct Row {
    pub policy: Policy,
    pub prefilter: Option<Result<(), &'static str>>,
    pub buy: bool,
    pub reason: String,
    pub ticker: Option<String>,
    pub side_mid_c: Option<f64>,
    pub limit_c: Option<u32>,
    pub size: Option<i64>,
    /// The `decisions_llm` row the policy decided on (Q1/Q2).
    pub llm_decision_id: Option<i64>,
    pub trade_id: Option<i64>,
    /// The model's probability (Q1/Q2), when the reply carried one.
    pub probability: Option<f64>,
    /// A failed-R5 candidate in the shadow sample (`PIT_SAMPLE_NON_R5`).
    pub sampled: bool,
    pub detail: Value,
}

impl Row {
    pub fn new(policy: Policy) -> Row {
        Row {
            policy,
            prefilter: None,
            buy: false,
            reason: String::new(),
            ticker: None,
            side_mid_c: None,
            limit_c: None,
            size: None,
            llm_decision_id: None,
            trade_id: None,
            probability: None,
            sampled: false,
            detail: json!({}),
        }
    }

    /// The prefilter result and side mid the policy decided on.
    pub fn seen(&mut self, prefilter: Result<(), &'static str>, side_mid_c: Option<f64>) {
        self.prefilter = Some(prefilter);
        self.side_mid_c = side_mid_c;
    }

    /// End as `no_buy` with `reason`; `detail`'s keys are added to the row's detail.
    pub fn no_buy(self, reason: impl Into<String>, detail: Value) -> Row {
        self.end(false, reason.into(), detail)
    }

    /// End as a `buy` (reason `ok`) of trade `trade_id`.
    pub fn bought(mut self, trade_id: i64, detail: Value) -> Row {
        self.trade_id = Some(trade_id);
        self.end(true, "ok".into(), detail)
    }

    /// End as a `buy` whose taker shadow fill was refused for `why` (reason `taker_refused:<why>`): the policy
    /// did buy and its maker order rests, but `trade_id` stays NULL. `detail` (the book refusal's detail merged
    /// with the fill detail) is added to the row's detail.
    pub fn bought_maker_only(self, why: &str, detail: Value) -> Row {
        self.end(true, format!("taker_refused:{why}"), detail)
    }

    fn end(mut self, buy: bool, reason: String, detail: Value) -> Row {
        self.buy = buy;
        self.reason = reason;
        if let (Some(d), Some(extra)) = (self.detail.as_object_mut(), detail.as_object()) {
            d.extend(extra.clone());
        }
        self
    }
}

/// Write `row` for candidate `candidate_id` (whose move went `direction`) and its `policy_decision` event in one
/// transaction, then the JSONL line, at `now`.
pub(crate) fn record(
    conn: &Connection,
    log: &EventLog,
    candidate_id: i64,
    direction: Side,
    row: Row,
    now: i64,
) -> Result<()> {
    let payload = crate::db::with_tx(conn, |tx| insert(tx, candidate_id, direction, row, now))?;
    log.log("policy_decision", Some(candidate_id), payload);
    Ok(())
}

/// The inserts of [`record`] (the `policy_decisions` row and its `policy_decision` event) inside the caller's
/// transaction `tx`; returns the event payload, for the caller to write to the JSONL log after commit.
pub(crate) fn insert(
    tx: &Connection,
    candidate_id: i64,
    direction: Side,
    row: Row,
    now: i64,
) -> Result<Value> {
    let (prefilter_ok, prefilter_reason) = match row.prefilter {
        Some(Ok(())) => (Some(true), None),
        Some(Err(why)) => (Some(false), Some(why)),
        None => (None, None),
    };
    let decision = if row.buy { "buy" } else { "no_buy" };
    let payload = json!({
        "policy": row.policy.as_str(), "decision": decision, "reason": row.reason,
        "prefilter_ok": prefilter_ok, "prefilter_reason": prefilter_reason, "ticker": row.ticker,
        "side_mid_c": row.side_mid_c, "limit_c": row.limit_c, "size": row.size,
        "llm_decision_id": row.llm_decision_id, "trade_id": row.trade_id,
        "probability": row.probability, "sampled": row.sampled, "detail": row.detail,
    });
    {
        tx.execute(
            "INSERT INTO policy_decisions (candidate_id, policy, ts, prefilter_ok, prefilter_reason, decision,
                 reason, side, ticker, side_mid_c, limit_c, size, llm_decision_id, trade_id, probability,
                 sampled, detail_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                candidate_id,
                row.policy.as_str(),
                now,
                prefilter_ok,
                prefilter_reason,
                decision,
                row.reason,
                side_str(direction),
                row.ticker,
                row.side_mid_c,
                row.limit_c,
                row.size,
                row.llm_decision_id,
                row.trade_id,
                row.probability,
                row.sampled,
                row.detail.to_string(),
            ],
        )?;
        tx.execute(
            "INSERT INTO events (ts, kind, candidate_id, payload) VALUES (?1, 'policy_decision', ?2, ?3)",
            params![now, candidate_id, payload.to_string()],
        )?;
    }
    Ok(payload)
}
