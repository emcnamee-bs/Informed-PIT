//! Resting (maker) order simulation (spec section 7): every buy places a `maker_orders` row at the maker limit,
//! and the minute task resolves it against the trade tape the watcher stores in `trades`. PAPER ONLY: no order
//! is ever sent to Kalshi. All money is integer cents.
//!
//! A print whose side price (`yes_price_c` for a YES order, `100 - yes_price_c` for NO) is at or under the
//! limit fills up to its `count` contracts at OUR limit price (conservative on price, size capped by the
//! print). The tape cursor is `trades.id` (insertion order), not `ts`: the watcher can store a print late with
//! an earlier `ts` (plan decision 2), so `ts > last_checked_ts` would skip it for good. Prints before
//! `placed_ts` and after `min(expires_ts, close_ts)` never count. The query is not bounded by `now`: a stored
//! print has already happened, and Kalshi pages newest-first, so a print whose `ts` is a little ahead of our
//! clock (skew) can get a lower id than an older print in the same tick; bounding by `now` would move the
//! cursor past it for good. `now` only drives the expiry and close transitions.
//!
//! Status transitions: `filled` (a trade for `size`), `partial` (at expiry with at least
//! [`MIN_CONTRACTS`] filled: a trade for `filled`), `unfilled` (reason `closed` when the market closed
//! first, else `expired`). Every transition is one transaction (order update, optional `paper_trades` row with
//! `fill_kind = 'maker'`, an `events` row `maker_order`) followed by a JSONL line; a failure is an `errors`
//! row (source `maker`) and the order stays pending for the next pass.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

use crate::db;
use crate::eventlog::EventLog;
use crate::kalshi::{maker_fee_cents, Side};
use crate::policy::{Policy, MAKER_WAIT_S, MAX_OPEN_PER_EVENT, MIN_CONTRACTS};

fn side_str(side: Side) -> &'static str {
    match side {
        Side::Yes => "yes",
        Side::No => "no",
    }
}

fn parse_side(s: &str) -> Side {
    if s == "yes" {
        Side::Yes
    } else {
        Side::No
    }
}

/// One resting order to place for a policy's buy.
#[derive(Debug, Clone, Copy)]
pub struct PlaceRequest<'a> {
    pub policy: Policy,
    pub candidate_id: i64,
    pub event_ticker: &'a str,
    pub ticker: &'a str,
    /// The maker fee list (`PIT_MAKER_FEE_SERIES`) is matched on this.
    pub series_ticker: &'a str,
    pub side: Side,
    /// Limit price in cents: [`crate::policy::limit_maker_c`] of the side mid.
    pub limit_c: u32,
    /// Contracts wanted: [`crate::policy::fixed_risk_contracts`].
    pub size: i64,
    /// The market's close; the order is `unfilled`/`closed` if it is still pending then.
    pub close_ts: i64,
    pub now: i64,
}

/// What [`place`] did: the order id (new, or the existing one on a retry), or a refusal with its reason
/// (`size_too_small`, `event_exposure`) and detail.
#[derive(Debug, Clone, PartialEq)]
pub enum PlaceOutcome {
    Placed(i64),
    Refused { why: &'static str, detail: Value },
}

/// Maker positions `policy` holds in `event_ticker`: open maker-filled trades plus pending orders.
pub fn maker_exposure(
    conn: &Connection,
    policy: Policy,
    event_ticker: &str,
) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM paper_trades
                 WHERE policy = ?1 AND event_ticker = ?2 AND fill_kind = 'maker' AND status = 'open')
              + (SELECT COUNT(*) FROM maker_orders
                 WHERE policy = ?1 AND event_ticker = ?2 AND status = 'pending')",
        params![policy.as_str(), event_ticker],
        |r| r.get(0),
    )
}

fn refused(
    log: &EventLog,
    req: &PlaceRequest<'_>,
    why: &'static str,
    detail: Value,
) -> PlaceOutcome {
    log.log(
        "maker_refused",
        Some(req.candidate_id),
        json!({
            "reason": why, "policy": req.policy.as_str(), "ticker": req.ticker, "side": side_str(req.side),
            "limit_c": req.limit_c, "size": req.size, "detail": detail,
        }),
    );
    PlaceOutcome::Refused { why, detail }
}

/// Place a resting order for `req`: a pending `maker_orders` row expiring [`MAKER_WAIT_S`] after `now`, an
/// `events` row `maker_order` (`from` null, `to` pending) and a JSONL line. Refused (logged `maker_refused`)
/// when `size` is under [`MIN_CONTRACTS`] or the policy already holds [`MAX_OPEN_PER_EVENT`] maker positions
/// in the event. A retried candidate whose order already exists gets that order back as `Placed`.
pub fn place(conn: &Connection, log: &EventLog, req: &PlaceRequest<'_>) -> Result<PlaceOutcome> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM maker_orders WHERE candidate_id = ?1 AND policy = ?2",
            params![req.candidate_id, req.policy.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        return Ok(PlaceOutcome::Placed(id));
    }
    if req.size < MIN_CONTRACTS {
        let detail = json!({"size": req.size, "min": MIN_CONTRACTS});
        return Ok(refused(log, req, "size_too_small", detail));
    }
    let exposure = maker_exposure(conn, req.policy, req.event_ticker)?;
    if exposure >= MAX_OPEN_PER_EVENT {
        let detail =
            json!({"event_ticker": req.event_ticker, "open": exposure, "max": MAX_OPEN_PER_EVENT});
        return Ok(refused(log, req, "event_exposure", detail));
    }
    let expires_ts = req.now + MAKER_WAIT_S;
    let payload = json!({
        "from": Value::Null, "to": "pending", "policy": req.policy.as_str(), "ticker": req.ticker,
        "event_ticker": req.event_ticker, "side": side_str(req.side), "limit_c": req.limit_c,
        "size": req.size, "filled": 0, "placed_ts": req.now, "expires_ts": expires_ts, "close_ts": req.close_ts,
    });
    let (id, payload) = db::with_tx(conn, |tx| {
        tx.execute(
            "INSERT INTO maker_orders
                 (candidate_id, policy, event_ticker, ticker, series_ticker, side, limit_c, size, filled,
                  placed_ts, expires_ts, close_ts, last_checked_ts, last_trade_id, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11, ?9, 0, 'pending')",
            params![
                req.candidate_id,
                req.policy.as_str(),
                req.event_ticker,
                req.ticker,
                req.series_ticker,
                side_str(req.side),
                req.limit_c,
                req.size,
                req.now,
                expires_ts,
                req.close_ts,
            ],
        )
        .context("insert maker order")?;
        let id = tx.last_insert_rowid();
        let mut payload = payload;
        payload["order_id"] = json!(id);
        event_row(tx, "maker_order", req.candidate_id, req.now, &payload)?;
        Ok((id, payload))
    })?;
    log.log("maker_order", Some(req.candidate_id), payload);
    Ok(PlaceOutcome::Placed(id))
}

/// Price of `side` in a print quoted at `yes_price_c`: the yes price for a YES order, `100 - yes` for NO.
pub fn print_side_price(side: Side, yes_price_c: f64) -> f64 {
    match side {
        Side::Yes => yes_price_c,
        Side::No => 100.0 - yes_price_c,
    }
}

/// What one [`resolve_due`] pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResolvePass {
    /// Pending orders examined.
    pub checked: u32,
    pub filled: u32,
    pub partial: u32,
    pub unfilled: u32,
    /// Orders whose resolution failed (each an `errors` row, source `maker`; the order stays pending).
    pub failures: u32,
}

/// A pending order as read for resolution.
struct Order {
    id: i64,
    candidate_id: i64,
    policy: String,
    event_ticker: String,
    ticker: String,
    series_ticker: String,
    side: Side,
    limit_c: i64,
    size: i64,
    filled: i64,
    placed_ts: i64,
    expires_ts: i64,
    close_ts: i64,
    last_trade_id: i64,
}

fn pending_orders(conn: &Connection) -> rusqlite::Result<Vec<Order>> {
    let mut stmt = conn.prepare(
        "SELECT id, candidate_id, policy, event_ticker, ticker, series_ticker, side, limit_c, size, filled,
                placed_ts, expires_ts, close_ts, last_trade_id
         FROM maker_orders WHERE status = 'pending' ORDER BY placed_ts, id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Order {
            id: r.get(0)?,
            candidate_id: r.get(1)?,
            policy: r.get(2)?,
            event_ticker: r.get(3)?,
            ticker: r.get(4)?,
            series_ticker: r.get(5)?,
            side: parse_side(&r.get::<_, String>(6)?),
            limit_c: r.get(7)?,
            size: r.get(8)?,
            filled: r.get(9)?,
            placed_ts: r.get(10)?,
            expires_ts: r.get(11)?,
            close_ts: r.get(12)?,
            last_trade_id: r.get(13)?,
        })
    })?;
    rows.collect()
}

/// A print on the order's ticker, in cursor order.
struct Print {
    id: i64,
    ts: i64,
    yes_price_c: f64,
    count: f64,
}

/// New prints for `o`: after the cursor, not before placement, not after `until`; by `ts` then `id`.
fn new_prints(conn: &Connection, o: &Order, until: i64) -> rusqlite::Result<Vec<Print>> {
    let mut stmt = conn.prepare(
        "SELECT id, ts, yes_price_c, count FROM trades
         WHERE ticker = ?1 AND id > ?2 AND ts >= ?3 AND ts <= ?4 ORDER BY ts, id",
    )?;
    let rows = stmt.query_map(
        params![o.ticker, o.last_trade_id, o.placed_ts, until],
        |r| {
            Ok(Print {
                id: r.get(0)?,
                ts: r.get(1)?,
                yes_price_c: r.get(2)?,
                count: r.get(3)?,
            })
        },
    )?;
    rows.collect()
}

fn event_row(
    tx: &Transaction<'_>,
    kind: &str,
    candidate_id: i64,
    ts: i64,
    payload: &Value,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO events (ts, kind, candidate_id, payload) VALUES (?1, ?2, ?3, ?4)",
        params![ts, kind, candidate_id, payload.to_string()],
    )?;
    Ok(())
}

/// The `print_ts` of the order's latest `maker_fill` event, if any.
fn last_fill_event_ts(tx: &Transaction<'_>, order_id: i64) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        "SELECT MAX(json_extract(payload, '$.print_ts')) FROM events
         WHERE kind = 'maker_fill' AND json_extract(payload, '$.order_id') = ?1",
        [order_id],
        |r| r.get(0),
    )
}

/// The new status of a resolved order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transition {
    Filled,
    Partial,
    Unfilled(&'static str),
}

impl Transition {
    fn as_str(self) -> &'static str {
        match self {
            Transition::Filled => "filled",
            Transition::Partial => "partial",
            Transition::Unfilled(_) => "unfilled",
        }
    }

    fn reason(self) -> Option<&'static str> {
        match self {
            Transition::Unfilled(why) => Some(why),
            _ => None,
        }
    }
}

/// What [`resolve_one`] wrote: the JSONL lines to emit after the commit, and the transition if any.
struct Resolved {
    fills: Vec<Value>,
    transition: Option<(Transition, Value)>,
}

/// Open the maker paper trade for `o`'s `filled` contracts at the limit price; returns the trade id.
fn open_trade(
    tx: &Transaction<'_>,
    o: &Order,
    filled: i64,
    opened_ts: i64,
    fee_series: &[String],
) -> Result<i64> {
    let cost_c = filled * o.limit_c;
    let fee_c = maker_fee_cents(filled, o.limit_c as u32, &o.series_ticker, fee_series);
    let levels_json = json!([[o.limit_c, filled]]).to_string();
    tx.execute(
        "INSERT INTO paper_trades
             (candidate_id, policy, event_ticker, ticker, side, contracts, cost_c, fee_c, avg_price_c,
              levels_json, book_raw_path, close_ts, opened_ts, status, fill_kind, maker_order_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11, ?12, 'open', 'maker', ?13)",
        params![
            o.candidate_id,
            o.policy,
            o.event_ticker,
            o.ticker,
            side_str(o.side),
            filled,
            cost_c,
            fee_c,
            o.limit_c as f64,
            levels_json,
            o.close_ts,
            opened_ts,
            o.id,
        ],
    )
    .context("insert maker paper trade")?;
    Ok(tx.last_insert_rowid())
}

/// Resolve one pending order against the tape in one transaction (see the module docs).
fn resolve_one(conn: &Connection, o: &Order, fee_series: &[String], now: i64) -> Result<Resolved> {
    // Not `now`: see the module docs (a stored print has happened; the cursor must not skip a skewed one).
    let until = o.expires_ts.min(o.close_ts);
    let prints = new_prints(conn, o, until)?;
    db::with_tx(conn, |tx| {
        let mut filled = o.filled;
        let mut last_trade_id = o.last_trade_id;
        let mut last_fill_ts: Option<i64> = None;
        let mut fills = Vec::new();
        for p in &prints {
            last_trade_id = last_trade_id.max(p.id);
            let remaining = o.size - filled;
            if remaining <= 0 {
                continue;
            }
            let side_c = print_side_price(o.side, p.yes_price_c);
            if side_c.is_nan() || side_c > o.limit_c as f64 {
                continue;
            }
            let take = (p.count.round() as i64).min(remaining);
            if take <= 0 {
                continue;
            }
            filled += take;
            last_fill_ts = Some(p.ts);
            let payload = json!({
                "order_id": o.id, "trade_id": p.id, "policy": o.policy, "ticker": o.ticker, "print_ts": p.ts,
                "print_side_c": side_c, "take": take, "filled": filled, "size": o.size,
            });
            event_row(tx, "maker_fill", o.candidate_id, now, &payload)?;
            fills.push(payload);
        }
        tx.execute(
            "UPDATE maker_orders SET filled = ?2, last_trade_id = ?3, last_checked_ts = ?4 WHERE id = ?1",
            params![o.id, filled, last_trade_id, now],
        )?;

        let transition = if filled >= o.size {
            Some(Transition::Filled)
        } else if now >= o.close_ts {
            Some(Transition::Unfilled("closed"))
        } else if now >= o.expires_ts {
            if filled >= MIN_CONTRACTS {
                Some(Transition::Partial)
            } else {
                Some(Transition::Unfilled("expired"))
            }
        } else {
            None
        };
        let Some(t) = transition else {
            return Ok(Resolved {
                fills,
                transition: None,
            });
        };
        let trade_id = match t {
            Transition::Filled | Transition::Partial => {
                // The last filling print's time: from this pass, else from the order's earlier `maker_fill`
                // events (a partial fill at expiry usually filled in an earlier pass).
                let opened_ts = match last_fill_ts {
                    Some(ts) => ts,
                    None => last_fill_event_ts(tx, o.id)?.unwrap_or(now),
                };
                Some(open_trade(tx, o, filled, opened_ts, fee_series)?)
            }
            Transition::Unfilled(_) => None,
        };
        tx.execute(
            "UPDATE maker_orders SET status = ?2, reason = ?3, trade_id = ?4, resolved_ts = ?5 WHERE id = ?1",
            params![o.id, t.as_str(), t.reason(), trade_id, now],
        )?;
        let payload = json!({
            "order_id": o.id, "from": "pending", "to": t.as_str(), "policy": o.policy, "ticker": o.ticker,
            "side": side_str(o.side), "limit_c": o.limit_c, "filled": filled, "size": o.size,
            "reason": t.reason(), "trade_id": trade_id,
        });
        event_row(tx, "maker_order", o.candidate_id, now, &payload)?;
        Ok(Resolved {
            fills,
            transition: Some((t, payload)),
        })
    })
}

/// Record a resolution failure: an `errors` row (source `maker`) and a `maker_error` log line.
fn maker_error(
    conn: &Connection,
    log: &EventLog,
    candidate_id: Option<i64>,
    detail: Value,
    now: i64,
) {
    let _ = conn.execute(
        "INSERT INTO errors (ts, source, candidate_id, message) VALUES (?1, 'maker', ?2, ?3)",
        params![now, candidate_id, detail.to_string()],
    );
    log.log("maker_error", candidate_id, detail);
}

/// Resolve every pending order (oldest first) against the prints stored since its last check. Never fails:
/// a broken order is an `errors` row and a `failures` count, and the next pass retries it.
pub fn resolve_due(
    conn: &Connection,
    log: &EventLog,
    fee_series: &[String],
    now: i64,
) -> ResolvePass {
    let mut pass = ResolvePass::default();
    let orders = match pending_orders(conn) {
        Ok(o) => o,
        Err(e) => {
            maker_error(conn, log, None, json!({"error": e.to_string()}), now);
            pass.failures += 1;
            return pass;
        }
    };
    for o in &orders {
        pass.checked += 1;
        match resolve_one(conn, o, fee_series, now) {
            Ok(r) => {
                for fill in r.fills {
                    log.log("maker_fill", Some(o.candidate_id), fill);
                }
                if let Some((t, payload)) = r.transition {
                    match t {
                        Transition::Filled => pass.filled += 1,
                        Transition::Partial => pass.partial += 1,
                        Transition::Unfilled(_) => pass.unfilled += 1,
                    }
                    log.log("maker_order", Some(o.candidate_id), payload);
                }
            }
            Err(e) => {
                maker_error(
                    conn,
                    log,
                    Some(o.candidate_id),
                    json!({"order_id": o.id, "ticker": o.ticker, "error": format!("{e:#}")}),
                    now,
                );
                pass.failures += 1;
            }
        }
    }
    pass
}

/// Resolve the pending order of (`candidate_id`, `policy`), if there is one, as `unfilled` with `reason`
/// (no trade, whatever was filled so far): one transaction with an `events` row `maker_order` of the same
/// shape as the tape transitions, then a JSONL line. Used by the investigator's boot recovery for an order
/// placed by a policy that never recorded its row (`restart`). Returns whether an order was cancelled.
pub fn cancel_pending(
    conn: &Connection,
    log: &EventLog,
    candidate_id: i64,
    policy: Policy,
    reason: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let order: Option<(i64, String, String, i64, i64, i64)> = tx
        .query_row(
            "SELECT id, ticker, side, limit_c, size, filled FROM maker_orders
             WHERE candidate_id = ?1 AND policy = ?2 AND status = 'pending'",
            params![candidate_id, policy.as_str()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((id, ticker, side, limit_c, size, filled)) = order else {
        return Ok(false);
    };
    tx.execute(
        "UPDATE maker_orders SET status = 'unfilled', reason = ?2, trade_id = NULL, resolved_ts = ?3
         WHERE id = ?1",
        params![id, reason, now],
    )?;
    let payload = json!({
        "order_id": id, "from": "pending", "to": "unfilled", "policy": policy.as_str(), "ticker": ticker,
        "side": side, "limit_c": limit_c, "filled": filled, "size": size, "reason": reason,
        "trade_id": Value::Null,
    });
    event_row(&tx, "maker_order", candidate_id, now, &payload)?;
    tx.commit()?;
    log.log("maker_order", Some(candidate_id), payload);
    Ok(true)
}

/// How many orders are still pending.
pub fn pending(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM maker_orders WHERE status = 'pending'",
        [],
        |r| r.get(0),
    )
}

/// On service start: count the pending orders and log `maker_orders_pending`. Nothing is changed; the next
/// minute pass resolves them from the tape as usual.
pub fn recover_on_boot(conn: &Connection, log: &EventLog) -> rusqlite::Result<usize> {
    let n = pending(conn)? as usize;
    log.log("maker_orders_pending", None, json!({"n": n}));
    Ok(n)
}
