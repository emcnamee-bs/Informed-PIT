//! Paper ledger (spec section 9): a confirmed buy becomes a paper trade filled by walking the real order
//! book, held to settlement. PAPER ONLY: this module only ever reads public market data. All money is
//! integer cents.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::db;
use crate::eventlog::EventLog;
use crate::http::Http;
use crate::kalshi::{taker_fee_cents, Client, OrderBook, Side};
use crate::policy::Policy;

/// No buy when the market closes in less than this many seconds.
pub const MIN_SECS_TO_CLOSE: i64 = 10 * 60;

/// The result of walking one side of the book.
#[derive(Debug, Clone, PartialEq)]
pub struct Fill {
    pub contracts: i64,
    pub cost_c: i64,
    /// `cost_c / contracts`; 0 when nothing filled.
    pub avg_price_c: f64,
    /// `(price in cents, contracts taken at that price)`, cheapest first.
    pub levels: Vec<(u32, i64)>,
}

fn side_str(side: Side) -> &'static str {
    match side {
        Side::Yes => "yes",
        Side::No => "no",
    }
}

/// Buy `side` as a taker: yes is bought from no bids (ask = 100 - bid) and no from yes bids. Takes the
/// cheapest levels first until `target` contracts are filled or the next price exceeds `max_price_c`.
pub fn walk_book(book: &OrderBook, side: Side, target: i64, max_price_c: u32) -> Fill {
    let bids = match side {
        Side::Yes => &book.no,
        Side::No => &book.yes,
    };
    // Best bid (highest) is the cheapest ask. Sort a copy so a mis-ordered book cannot overpay.
    let mut bids: Vec<(u32, i64)> = bids
        .iter()
        .copied()
        .filter(|&(bid, qty)| (1..100).contains(&bid) && qty > 0)
        .collect();
    bids.sort_by_key(|&(bid, _)| std::cmp::Reverse(bid));

    let mut levels = Vec::new();
    let (mut contracts, mut cost_c) = (0i64, 0i64);
    for (bid, qty) in bids {
        let price = 100 - bid;
        let want = target - contracts;
        if want <= 0 || price > max_price_c {
            break;
        }
        let take = qty.min(want);
        levels.push((price, take));
        contracts += take;
        cost_c += price as i64 * take;
    }
    Fill {
        contracts,
        cost_c,
        avg_price_c: if contracts > 0 {
            cost_c as f64 / contracts as f64
        } else {
            0.0
        },
        levels,
    }
}

fn refuse(log: &EventLog, req: &OpenRequest, reason: &str, detail: Value) {
    // Book refusals also surface the best ask and the depth under the limit at the top level of the line.
    let best_ask_c = detail.get("best_ask_c").cloned().unwrap_or(Value::Null);
    let depth = detail
        .get("depth_at_or_under_limit")
        .cloned()
        .unwrap_or(Value::Null);
    log.log(
        "paper_refused",
        Some(req.candidate_id),
        json!({
            "reason": reason, "policy": req.policy.as_str(), "ticker": req.ticker,
            "side": side_str(req.side), "best_ask_c": best_ask_c, "depth": depth, "detail": detail,
        }),
    );
}

/// Log the refusal and return it with its detail.
fn refused(log: &EventLog, req: &OpenRequest, why: &'static str, detail: Value) -> OpenOutcome {
    refuse(log, req, why, detail.clone());
    OpenOutcome::Refused { why, detail }
}

fn book_json(book: &OrderBook) -> Value {
    json!({"yes": book.yes, "no": book.no})
}

/// One paper buy to attempt: which policy it belongs to, what to buy, and the sizing and limits to apply.
#[derive(Debug, Clone, Copy)]
pub struct OpenRequest<'a> {
    pub policy: Policy,
    pub candidate_id: i64,
    pub ticker: &'a str,
    pub side: Side,
    /// Contracts to try to buy.
    pub target: i64,
    /// Highest price (cents) a level may have to be filled.
    pub max_price_c: u32,
    /// Refuse once this policy already holds this many open trades in the event.
    pub max_open_per_event: i64,
    /// Refuse (`size_too_small`) when the walk fills fewer contracts than this: [`crate::policy::MIN_CONTRACTS`]
    /// for the limit fill (spec section 7: fewer than 5 contracts is no trade).
    pub min_contracts: i64,
    pub now: i64,
}

/// Open a paper trade for `req` against the production API.
pub async fn open(
    http: &Http,
    conn: &Connection,
    log: &EventLog,
    req: &OpenRequest<'_>,
) -> Result<Option<i64>> {
    open_with(&Client::new(http), conn, log, req).await
}

/// [`open`] against an explicit client (tests point it at a mock server).
///
/// Returns the new trade id, or `Ok(None)` when the buy is skipped; every skip is logged as a
/// `paper_refused` event with its reason: `market_unavailable`, `event_exposure`, `closes_too_soon`,
/// `book_unavailable`, `no_liquidity` (nothing offered at or below the price limit) or `size_too_small` (the
/// walk filled fewer than [`OpenRequest::min_contracts`]).
pub async fn open_with(
    client: &Client<'_>,
    conn: &Connection,
    log: &EventLog,
    req: &OpenRequest<'_>,
) -> Result<Option<i64>> {
    Ok(match open_outcome(client, conn, log, req).await? {
        OpenOutcome::Opened(id) => Some(id),
        OpenOutcome::Refused { .. } => None,
    })
}

/// What [`open_outcome`] did: opened a trade, or refused with one of the reasons listed on [`open_with`].
///
/// A refusal carries its `detail`: for `no_liquidity` and `size_too_small` it describes the book (best ask,
/// depth under the limit, the cheapest levels, the raw book path), so the analysis can tell how far the
/// market sat from the limit.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenOutcome {
    Opened(i64),
    Refused { why: &'static str, detail: Value },
}

/// What the book looked like when a fill was refused. The raw book is stored exactly as for a fill.
fn book_refusal_detail(
    log: &EventLog,
    req: &OpenRequest<'_>,
    book: &OrderBook,
    fill: &Fill,
) -> Value {
    let (asks_from, own_bids) = match req.side {
        Side::Yes => (&book.no, &book.yes),
        Side::No => (&book.yes, &book.no),
    };
    let valid = |&&(bid, qty): &&(u32, i64)| (1..100).contains(&bid) && qty > 0;
    // Asks on the side bought, cheapest first: price = 100 - opposite bid.
    let mut asks: Vec<(u32, i64)> = asks_from
        .iter()
        .filter(valid)
        .map(|&(bid, qty)| (100 - bid, qty))
        .collect();
    asks.sort_by_key(|&(price, _)| price);
    let depth: i64 = asks
        .iter()
        .filter(|&&(price, _)| price <= req.max_price_c)
        .map(|&(_, qty)| qty)
        .sum();
    let best_bid = own_bids.iter().filter(valid).map(|&(bid, _)| bid).max();
    let top: Vec<Value> = asks.iter().take(5).map(|&(p, q)| json!([p, q])).collect();
    let book_path = log.store_raw(
        &format!("book-{}", req.ticker),
        book_json(book).to_string().as_bytes(),
    );
    json!({
        "book_raw_path": book_path,
        "max_price_c": req.max_price_c,
        "min_contracts": req.min_contracts,
        "best_ask_c": asks.first().map(|&(p, _)| p),
        "best_bid_c": best_bid,
        "depth_at_or_under_limit": depth,
        "top_levels": top,
        "filled": fill.contracts,
    })
}

/// [`open_with`], also returning the refusal reason (the investigator records it on the candidate).
pub async fn open_outcome(
    client: &Client<'_>,
    conn: &Connection,
    log: &EventLog,
    req: &OpenRequest<'_>,
) -> Result<OpenOutcome> {
    let (ticker, side, now) = (req.ticker, req.side, req.now);
    let market = match client.get_market(ticker).await {
        Ok(m) => m,
        Err(e) => {
            let detail = json!(format!("{e:#}"));
            return Ok(refused(log, req, "market_unavailable", detail));
        }
    };
    // The taker shadow counts its own trades only; maker positions are counted by `maker::maker_exposure`.
    let open_in_event: i64 = conn.query_row(
        "SELECT COUNT(*) FROM paper_trades
         WHERE policy = ?1 AND event_ticker = ?2 AND fill_kind = 'taker' AND status = 'open'",
        params![req.policy.as_str(), market.event_ticker],
        |r| r.get(0),
    )?;
    if open_in_event >= req.max_open_per_event {
        let detail = json!({"event_ticker": market.event_ticker, "open": open_in_event, "max": req.max_open_per_event});
        return Ok(refused(log, req, "event_exposure", detail));
    }
    if market.close_ts - now < MIN_SECS_TO_CLOSE {
        let detail = json!({"close_ts": market.close_ts, "now": now});
        return Ok(refused(log, req, "closes_too_soon", detail));
    }
    let book = match client.get_orderbook(ticker).await {
        Ok(b) => b,
        Err(e) => {
            let detail = json!(format!("{e:#}"));
            return Ok(refused(log, req, "book_unavailable", detail));
        }
    };
    let fill = walk_book(&book, side, req.target, req.max_price_c);
    if fill.contracts == 0 {
        let detail = book_refusal_detail(log, req, &book, &fill);
        return Ok(refused(log, req, "no_liquidity", detail));
    }
    if fill.contracts < req.min_contracts {
        let detail = book_refusal_detail(log, req, &book, &fill);
        return Ok(refused(log, req, "size_too_small", detail));
    }
    let fee_c = taker_fee_cents(fill.contracts, fill.avg_price_c.round() as u32);
    let book_path = log.store_raw(
        &format!("book-{ticker}"),
        book_json(&book).to_string().as_bytes(),
    );
    let levels_json = serde_json::to_string(&fill.levels)?;
    let id = conn
        .execute(
            "INSERT INTO paper_trades
                 (candidate_id, policy, event_ticker, ticker, side, contracts, cost_c, fee_c, avg_price_c,
                  levels_json, book_raw_path, close_ts, opened_ts, status, fill_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'open', 'taker')",
            params![
                req.candidate_id,
                req.policy.as_str(),
                market.event_ticker,
                ticker,
                side_str(side),
                fill.contracts,
                fill.cost_c,
                fee_c,
                fill.avg_price_c,
                levels_json,
                book_path,
                market.close_ts,
                now
            ],
        )
        .map(|_| conn.last_insert_rowid())
        .context("insert paper trade")?;
    log.log(
        "paper_opened",
        Some(req.candidate_id),
        json!({
            "trade_id": id, "policy": req.policy.as_str(), "ticker": ticker, "side": side_str(side),
            "contracts": fill.contracts, "cost_c": fill.cost_c, "fee_c": fee_c,
            "avg_price_c": fill.avg_price_c, "levels": fill.levels, "book": book_path,
        }),
    );
    Ok(OpenOutcome::Opened(id))
}

/// What one settlement pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SettlePass {
    /// Trades settled in this pass.
    pub settled: u32,
    /// Failures: the open-trade query, a market fetch, or a settlement write. Each one is also an `errors`
    /// row with source `settlement`.
    pub failures: u32,
}

/// Record a settlement failure: an `errors` row (source `settlement`) and a `paper_settle_error` log line.
fn settle_error(
    conn: &Connection,
    log: &EventLog,
    candidate_id: Option<i64>,
    detail: Value,
    now: i64,
) {
    let _ = conn.execute(
        "INSERT INTO errors (ts, source, candidate_id, message) VALUES (?1, 'settlement', ?2, ?3)",
        params![now, candidate_id, detail.to_string()],
    );
    log.log("paper_settle_error", candidate_id, detail);
}

/// Settle every open trade whose market has closed and published a result, against the production API.
pub async fn settle_due(http: &Http, conn: &Connection, log: &EventLog, now: i64) -> SettlePass {
    settle_due_with(&Client::new(http), conn, log, now).await
}

struct OpenTrade {
    id: i64,
    candidate_id: i64,
    policy: String,
    ticker: String,
    side: String,
    contracts: i64,
    cost_c: i64,
    fee_c: i64,
    /// `maker` or `taker`; both kinds settle the same way.
    fill_kind: String,
}

fn due_trades(conn: &Connection, now: i64) -> rusqlite::Result<Vec<OpenTrade>> {
    let mut stmt = conn.prepare(
        "SELECT id, candidate_id, policy, ticker, side, contracts, cost_c, fee_c, fill_kind FROM paper_trades
         WHERE status = 'open' AND close_ts < ?1 ORDER BY ticker, id",
    )?;
    let rows = stmt.query_map([now], |r| {
        Ok(OpenTrade {
            id: r.get(0)?,
            candidate_id: r.get(1)?,
            policy: r.get(2)?,
            ticker: r.get(3)?,
            side: r.get(4)?,
            contracts: r.get(5)?,
            cost_c: r.get(6)?,
            fee_c: r.get(7)?,
            fill_kind: r.get(8)?,
        })
    })?;
    rows.collect()
}

/// [`settle_due`] against an explicit client (tests point it at a mock server). Returns how many trades
/// were settled in this pass and how many steps failed.
///
/// A result of `yes`/`no` pays `contracts * 100` cents when it equals the trade's side, else 0, and
/// `pnl_c = payout_c - cost_c - fee_c`. Any other result (void, scalar) is recorded as that result with the
/// cost refunded (`payout_c = cost_c`, `pnl_c = 0`; whether Kalshi also refunds the fee is unknown) and a
/// `paper_void` event so it is visible. A market with no result yet, or one that cannot be fetched, is left
/// open and retried on the next pass. Settling is idempotent: a trade settles once.
pub async fn settle_due_with(
    client: &Client<'_>,
    conn: &Connection,
    log: &EventLog,
    now: i64,
) -> SettlePass {
    let mut pass = SettlePass::default();
    let trades = match due_trades(conn, now) {
        Ok(t) => t,
        Err(e) => {
            settle_error(conn, log, None, json!({"error": e.to_string()}), now);
            pass.failures += 1;
            return pass;
        }
    };
    // Several trades (one per policy, or more) can sit on the same market: read it once.
    let mut by_ticker: BTreeMap<String, Vec<OpenTrade>> = BTreeMap::new();
    for t in trades {
        by_ticker.entry(t.ticker.clone()).or_default().push(t);
    }
    for (ticker, group) in by_ticker {
        let market = match client.get_market(&ticker).await {
            Ok(m) => m,
            Err(e) => {
                for t in &group {
                    settle_error(
                        conn,
                        log,
                        Some(t.candidate_id),
                        json!({"trade_id": t.id, "ticker": ticker, "error": format!("{e:#}")}),
                        now,
                    );
                    pass.failures += 1;
                }
                continue;
            }
        };
        let Some(result) = market.result else {
            continue;
        };
        for t in group {
            settle_one(conn, log, &t, &result, now, &mut pass);
        }
    }
    pass
}

/// Settle one open trade against its market's `result`, recording the settlement row and the log line.
fn settle_one(
    conn: &Connection,
    log: &EventLog,
    t: &OpenTrade,
    result: &str,
    now: i64,
    pass: &mut SettlePass,
) {
    let (payout_c, pnl_c) = match result {
        "yes" | "no" => {
            let payout = if result == t.side {
                t.contracts * 100
            } else {
                0
            };
            (payout, payout - t.cost_c - t.fee_c)
        }
        _ => {
            log.log(
                "paper_void",
                Some(t.candidate_id),
                json!({"trade_id": t.id, "ticker": t.ticker, "result": result, "refunded_c": t.cost_c}),
            );
            (t.cost_c, 0)
        }
    };
    let written = db::with_tx(conn, |tx| {
        tx.execute(
            "INSERT INTO settlements (trade_id, result, payout_c, pnl_c, settled_ts)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![t.id, result, payout_c, pnl_c, now],
        )?;
        tx.execute(
            "UPDATE paper_trades SET status = 'settled' WHERE id = ?1",
            [t.id],
        )?;
        Ok(())
    });
    match written {
        Ok(()) => {
            pass.settled += 1;
            log.log(
                "paper_settled",
                Some(t.candidate_id),
                json!({
                    "trade_id": t.id, "policy": t.policy, "fill_kind": t.fill_kind, "ticker": t.ticker,
                    "side": t.side, "result": result, "payout_c": payout_c, "pnl_c": pnl_c,
                }),
            );
        }
        Err(e) => {
            settle_error(
                conn,
                log,
                Some(t.candidate_id),
                json!({"trade_id": t.id, "error": format!("{e:#}")}),
                now,
            );
            pass.failures += 1;
        }
    }
}
