//! Maker order simulation: placement, exposure, and resolution against the trade tape.

use informed_pit::db;
use informed_pit::eventlog::EventLog;
use informed_pit::kalshi::Side;
use informed_pit::maker::{self, PlaceOutcome, PlaceRequest, ResolvePass};
use informed_pit::policy::{Policy, MAKER_WAIT_S, MAX_OPEN_PER_EVENT, MIN_CONTRACTS};
use rusqlite::{params, Connection, OptionalExtension};
use tempfile::TempDir;

/// 2026-11-18 14:00:00 UTC: orders are placed here.
const T: i64 = 1_795_010_400;
/// Markets close two days out unless a test says otherwise (R5 needs >= 24 h anyway).
const CLOSE: i64 = T + 2 * 86_400;

struct Fx {
    dir: TempDir,
    conn: Connection,
    log: EventLog,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    for id in 1..=6 {
        conn.execute(
            "INSERT INTO candidates (id, event_ticker, direction, move_start_ts, score, status, created_ts, updated_ts)
             VALUES (?1, 'EV', 'yes', ?2, 90, 'decided', 0, 0)",
            [id, T],
        )
        .unwrap();
    }
    let log = EventLog::new(dir.path());
    Fx { dir, conn, log }
}

/// One print on the tape, as the watcher stores it (`id` is the cursor, `ts` the Kalshi time).
fn trade(conn: &Connection, id: i64, ticker: &str, ts: i64, yes_price_c: f64, count: f64) {
    conn.execute(
        "INSERT INTO trades (id, trade_id, ticker, ts, yes_price_c, count, taker_side)
         VALUES (?1, 'tr-' || ?1, ?2, ?3, ?4, ?5, 'yes')",
        params![id, ticker, ts, yes_price_c, count],
    )
    .unwrap();
}

struct Spec<'a> {
    policy: Policy,
    candidate_id: i64,
    event: &'a str,
    ticker: &'a str,
    series: &'a str,
    side: Side,
    limit_c: u32,
    size: i64,
    close_ts: i64,
}

fn spec<'a>(candidate_id: i64, ticker: &'a str, side: Side, limit_c: u32, size: i64) -> Spec<'a> {
    Spec {
        policy: Policy::Q0,
        candidate_id,
        event: "EV",
        ticker,
        series: "KXBAR",
        side,
        limit_c,
        size,
        close_ts: CLOSE,
    }
}

fn place(fx: &Fx, s: &Spec<'_>) -> PlaceOutcome {
    let req = PlaceRequest {
        policy: s.policy,
        candidate_id: s.candidate_id,
        event_ticker: s.event,
        ticker: s.ticker,
        series_ticker: s.series,
        side: s.side,
        limit_c: s.limit_c,
        size: s.size,
        close_ts: s.close_ts,
        now: T,
    };
    maker::place(&fx.conn, &fx.log, &req).unwrap()
}

fn placed(fx: &Fx, s: &Spec<'_>) -> i64 {
    match place(fx, s) {
        PlaceOutcome::Placed(id) => id,
        other => panic!("expected Placed, got {other:?}"),
    }
}

fn resolve(fx: &Fx, now: i64) -> ResolvePass {
    maker::resolve_due(&fx.conn, &fx.log, &[], now)
}

/// `(status, filled, reason, trade_id, last_trade_id, resolved_ts)` of an order.
#[allow(clippy::type_complexity)]
fn order(
    conn: &Connection,
    id: i64,
) -> (String, i64, Option<String>, Option<i64>, i64, Option<i64>) {
    conn.query_row(
        "SELECT status, filled, reason, trade_id, last_trade_id, resolved_ts FROM maker_orders WHERE id = ?1",
        [id],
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
    .unwrap()
}

/// A `paper_trades` row as a maker fill writes it.
struct TradeRow {
    policy: String,
    event_ticker: String,
    side: String,
    contracts: i64,
    cost_c: i64,
    fee_c: i64,
    avg_price_c: f64,
    levels_json: String,
    book_raw_path: Option<String>,
    close_ts: i64,
    opened_ts: i64,
    status: String,
    fill_kind: String,
    maker_order_id: Option<i64>,
}

fn trade_row(conn: &Connection, trade_id: i64) -> TradeRow {
    conn.query_row(
        "SELECT policy, event_ticker, side, contracts, cost_c, fee_c, avg_price_c, levels_json, book_raw_path,
                close_ts, opened_ts, status, fill_kind, maker_order_id
         FROM paper_trades WHERE id = ?1",
        [trade_id],
        |r| {
            Ok(TradeRow {
                policy: r.get(0)?,
                event_ticker: r.get(1)?,
                side: r.get(2)?,
                contracts: r.get(3)?,
                cost_c: r.get(4)?,
                fee_c: r.get(5)?,
                avg_price_c: r.get(6)?,
                levels_json: r.get(7)?,
                book_raw_path: r.get(8)?,
                close_ts: r.get(9)?,
                opened_ts: r.get(10)?,
                status: r.get(11)?,
                fill_kind: r.get(12)?,
                maker_order_id: r.get(13)?,
            })
        },
    )
    .unwrap()
}

fn trade_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM paper_trades", [], |r| r.get(0))
        .unwrap()
}

fn event_count(conn: &Connection, kind: &str) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM events WHERE kind = ?1", [kind], |r| {
        r.get(0)
    })
    .unwrap()
}

fn log_text(fx: &Fx) -> String {
    let mut out = String::new();
    if let Ok(rd) = std::fs::read_dir(fx.dir.path().join("logs")) {
        for e in rd.flatten() {
            out.push_str(&std::fs::read_to_string(e.path()).unwrap());
        }
    }
    out
}

#[test]
fn no_order_fills_on_side_price_at_or_under_limit_only() {
    // REVIEW FOCUS 1: a NO order at 42 c fills on yes 58 (side 42), not on yes 57 (side 43).
    let fx = fx();
    let id = placed(&fx, &spec(1, "M-1", Side::No, 42, 10));
    trade(&fx.conn, 1, "M-1", T + 60, 57.0, 4.0);
    let pass = resolve(&fx, T + 120);
    assert_eq!(
        pass,
        ResolvePass {
            checked: 1,
            ..ResolvePass::default()
        }
    );
    let (status, filled, ..) = order(&fx.conn, id);
    assert_eq!((status.as_str(), filled), ("pending", 0));
    assert_eq!(event_count(&fx.conn, "maker_fill"), 0);

    trade(&fx.conn, 2, "M-1", T + 180, 58.0, 4.0);
    let pass = resolve(&fx, T + 240);
    assert_eq!(pass.checked, 1);
    let (status, filled, _, trade_id, last_trade_id, _) = order(&fx.conn, id);
    assert_eq!((status.as_str(), filled), ("pending", 4));
    assert_eq!(trade_id, None);
    assert_eq!(last_trade_id, 2);
    assert_eq!(event_count(&fx.conn, "maker_fill"), 1);
    assert_eq!(
        trade_count(&fx.conn),
        0,
        "no trade until the order resolves"
    );
    let log = log_text(&fx);
    assert!(
        log.contains("\"kind\":\"maker_fill\"") && log.contains("\"print_side_c\":42.0"),
        "{log}"
    );
}

#[test]
fn fills_accumulate_and_a_big_print_fills_only_the_remainder() {
    let fx = fx();
    let id = placed(&fx, &spec(1, "M-1", Side::Yes, 44, 10));
    trade(&fx.conn, 1, "M-1", T + 60, 44.0, 3.0);
    trade(&fx.conn, 2, "M-1", T + 120, 43.0, 4.0);
    trade(&fx.conn, 3, "M-1", T + 180, 40.0, 50.0);
    let pass = resolve(&fx, T + 200);
    assert_eq!(
        pass,
        ResolvePass {
            checked: 1,
            filled: 1,
            ..ResolvePass::default()
        }
    );
    let (status, filled, reason, trade_id, last_trade_id, resolved_ts) = order(&fx.conn, id);
    assert_eq!((status.as_str(), filled), ("filled", 10));
    assert_eq!(reason, None);
    assert_eq!(last_trade_id, 3);
    assert_eq!(resolved_ts, Some(T + 200));
    let trade_id = trade_id.expect("trade opened");

    let row = trade_row(&fx.conn, trade_id);
    assert_eq!(row.policy, "Q0");
    assert_eq!(row.event_ticker, "EV");
    assert_eq!(row.side, "yes");
    assert_eq!(
        row.contracts, 10,
        "the 50-contract print fills only the remaining 3"
    );
    assert_eq!(row.cost_c, 440, "every contract at our limit");
    assert_eq!(row.fee_c, 0, "series not on the maker fee list");
    assert!((row.avg_price_c - 44.0).abs() < 1e-9);
    assert_eq!(row.levels_json, "[[44,10]]");
    assert_eq!(row.book_raw_path, None, "no book for a maker fill");
    assert_eq!(row.close_ts, CLOSE);
    assert_eq!(row.opened_ts, T + 180, "opened at the filling print's time");
    assert_eq!(row.status, "open");
    assert_eq!(row.fill_kind, "maker");
    assert_eq!(row.maker_order_id, Some(id));

    // Three fills, one state change (plus the placement row).
    assert_eq!(event_count(&fx.conn, "maker_fill"), 3);
    let transitions: i64 = fx
        .conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'maker_order' AND json_extract(payload, '$.to') = 'filled'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(transitions, 1);
    assert_eq!(event_count(&fx.conn, "maker_order"), 2);
    let log = log_text(&fx);
    assert_eq!(log.matches("\"kind\":\"maker_fill\"").count(), 3, "{log}");
    assert!(
        log.contains("\"to\":\"filled\"") && log.contains("\"to\":\"pending\""),
        "{log}"
    );
    // Nothing left to do: the next pass checks nothing.
    assert_eq!(resolve(&fx, T + 300), ResolvePass::default());
}

#[test]
fn expiry_four_filled_is_unfilled_five_is_partial() {
    // REVIEW FOCUS 1: at expiry 4 contracts filled is unfilled, 5 is a partial trade.
    let fx = fx();
    let a = placed(&fx, &spec(1, "M-A", Side::Yes, 44, 20));
    let b = placed(&fx, &spec(2, "M-B", Side::Yes, 44, 20));
    trade(&fx.conn, 1, "M-A", T + 60, 40.0, 4.0);
    trade(&fx.conn, 2, "M-B", T + 90, 40.0, 5.0);
    let pass = resolve(&fx, T + 120);
    assert_eq!(
        pass,
        ResolvePass {
            checked: 2,
            ..ResolvePass::default()
        }
    );
    assert_eq!(order(&fx.conn, a).1, 4);
    assert_eq!(order(&fx.conn, b).1, 5);
    assert_eq!(maker::pending(&fx.conn).unwrap(), 2);
    assert_eq!(maker::recover_on_boot(&fx.conn, &fx.log).unwrap(), 2);
    assert!(log_text(&fx).contains("\"kind\":\"maker_orders_pending\""));

    // One second short of expiry: still pending.
    let pass = resolve(&fx, T + MAKER_WAIT_S - 1);
    assert_eq!(
        pass,
        ResolvePass {
            checked: 2,
            ..ResolvePass::default()
        }
    );
    assert_eq!(order(&fx.conn, a).0, "pending");

    let pass = resolve(&fx, T + MAKER_WAIT_S);
    assert_eq!(
        pass,
        ResolvePass {
            checked: 2,
            partial: 1,
            unfilled: 1,
            ..ResolvePass::default()
        }
    );
    let (status, filled, reason, trade_id, _, resolved_ts) = order(&fx.conn, a);
    assert_eq!((status.as_str(), filled), ("unfilled", 4));
    assert_eq!(reason.as_deref(), Some("expired"));
    assert_eq!(trade_id, None);
    assert_eq!(resolved_ts, Some(T + MAKER_WAIT_S));
    let (status, filled, reason, trade_id, _, _) = order(&fx.conn, b);
    assert_eq!((status.as_str(), filled), ("partial", 5));
    assert_eq!(reason, None);
    let trade_id = trade_id.expect("partial opens a trade");
    let (contracts, cost_c, opened_ts, kind): (i64, i64, i64, String) = fx
        .conn
        .query_row(
            "SELECT contracts, cost_c, opened_ts, fill_kind FROM paper_trades WHERE id = ?1",
            [trade_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((contracts, cost_c, kind.as_str()), (5, 220, "maker"));
    assert_eq!(
        opened_ts,
        T + 90,
        "the last filling print's time, from an earlier pass"
    );
    assert_eq!(trade_count(&fx.conn), 1);
    assert_eq!(maker::pending(&fx.conn).unwrap(), 0);
    let log = log_text(&fx);
    assert!(
        log.contains("\"to\":\"partial\"") && log.contains("\"reason\":\"expired\""),
        "{log}"
    );
    assert_eq!(filled, MIN_CONTRACTS);
}

#[test]
fn market_close_before_expiry_is_unfilled_closed() {
    let fx = fx();
    let mut s = spec(1, "M-1", Side::Yes, 44, 10);
    s.close_ts = T + 3600;
    let id = placed(&fx, &s);
    // A print after the close never counts, even under the limit.
    trade(&fx.conn, 1, "M-1", T + 3601, 40.0, 10.0);
    let pass = resolve(&fx, T + 7200);
    assert_eq!(
        pass,
        ResolvePass {
            checked: 1,
            unfilled: 1,
            ..ResolvePass::default()
        }
    );
    let (status, filled, reason, trade_id, _, resolved_ts) = order(&fx.conn, id);
    assert_eq!((status.as_str(), filled), ("unfilled", 0));
    assert_eq!(reason.as_deref(), Some("closed"));
    assert_eq!(trade_id, None);
    assert_eq!(resolved_ts, Some(T + 7200));
    assert_eq!(trade_count(&fx.conn), 0);
    assert_eq!(event_count(&fx.conn, "maker_fill"), 0);
    assert!(log_text(&fx).contains("\"reason\":\"closed\""));
}

#[test]
fn other_tickers_and_prints_before_placement_never_count() {
    let fx = fx();
    let id = placed(&fx, &spec(1, "M-1", Side::Yes, 44, 10));
    trade(&fx.conn, 1, "OTHER", T + 60, 40.0, 10.0);
    trade(&fx.conn, 2, "M-1", T - 1, 40.0, 10.0);
    resolve(&fx, T + 120);
    let (status, filled, ..) = order(&fx.conn, id);
    assert_eq!((status.as_str(), filled), ("pending", 0));
    // A print in the placement second counts.
    trade(&fx.conn, 3, "M-1", T, 40.0, 2.0);
    resolve(&fx, T + 180);
    assert_eq!(order(&fx.conn, id).1, 2);
}

#[test]
fn late_arriving_prints_are_not_skipped() {
    // Plan decision 2: the cursor is trades.id, so a print stored later with an earlier ts still fills.
    let fx = fx();
    let id = placed(&fx, &spec(1, "M-1", Side::Yes, 44, 10));
    trade(&fx.conn, 1, "M-1", T + 30, 44.0, 2.0);
    resolve(&fx, T + 60);
    assert_eq!(order(&fx.conn, id).1, 2);
    trade(&fx.conn, 2, "M-1", T + 45, 44.0, 3.0);
    resolve(&fx, T + 120);
    let (status, filled, _, _, last_trade_id, _) = order(&fx.conn, id);
    assert_eq!((status.as_str(), filled, last_trade_id), ("pending", 5, 2));
    assert_eq!(event_count(&fx.conn, "maker_fill"), 2);
}

#[test]
fn print_timestamped_ahead_of_the_clock_still_fills() {
    // Kalshi pages newest-first and the watcher stores in that order, so in one tick the newer print (ts
    // T+40, a little ahead of our clock) gets the lower id. A query bounded by `now` would return only the
    // older print and move the cursor past the newer one for good.
    let fx = fx();
    let id = placed(&fx, &spec(1, "M-1", Side::Yes, 44, 10));
    trade(&fx.conn, 10, "M-1", T + 40, 44.0, 3.0);
    trade(&fx.conn, 11, "M-1", T + 20, 43.0, 4.0);
    let pass = resolve(&fx, T + 30);
    assert_eq!(
        pass,
        ResolvePass {
            checked: 1,
            ..ResolvePass::default()
        }
    );
    let (status, filled, _, _, last_trade_id, _) = order(&fx.conn, id);
    assert_eq!(
        (status.as_str(), filled, last_trade_id),
        ("pending", 7, 11),
        "both prints fill and the cursor is past both"
    );
    assert_eq!(event_count(&fx.conn, "maker_fill"), 2);

    // Nothing new once the clock has passed the skewed print.
    let pass = resolve(&fx, T + 60);
    assert_eq!(pass.checked, 1);
    let (status, filled, _, _, last_trade_id, _) = order(&fx.conn, id);
    assert_eq!((status.as_str(), filled, last_trade_id), ("pending", 7, 11));
    assert_eq!(event_count(&fx.conn, "maker_fill"), 2);
}

#[test]
fn maker_fee_applies_to_listed_series_on_fill() {
    let fx = fx();
    let fee_series = vec!["KXFOO".to_string()];
    let mut listed = spec(1, "KXFOO-26DEC-A", Side::Yes, 42, 33);
    listed.series = "KXFOO";
    let a = placed(&fx, &listed);
    let mut unlisted = spec(2, "KXBAR-26DEC-A", Side::Yes, 42, 33);
    unlisted.policy = Policy::Q1;
    unlisted.series = "KXBAR";
    let b = placed(&fx, &unlisted);
    trade(&fx.conn, 1, "KXFOO-26DEC-A", T + 60, 42.0, 33.0);
    trade(&fx.conn, 2, "KXBAR-26DEC-A", T + 60, 42.0, 33.0);
    let pass = maker::resolve_due(&fx.conn, &fx.log, &fee_series, T + 120);
    assert_eq!((pass.checked, pass.filled), (2, 2));
    let fee = |order_id: i64| -> i64 {
        let trade_id = order(&fx.conn, order_id).3.expect("filled");
        fx.conn
            .query_row(
                "SELECT fee_c FROM paper_trades WHERE id = ?1",
                [trade_id],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(fee(a), 15, "ceil(1.75 * 33 * 42 * 58 / 10000) cents");
    assert_eq!(fee(b), 0);
}

#[test]
fn exposure_counts_pending_and_open_maker_positions_per_policy_and_event() {
    // REVIEW FOCUS 6: two pending orders block the third; a filled order plus a pending one also block.
    let fx = fx();
    let first = placed(&fx, &spec(1, "M-1", Side::Yes, 44, 10));
    placed(&fx, &spec(2, "M-2", Side::Yes, 44, 10));
    assert_eq!(
        maker::maker_exposure(&fx.conn, Policy::Q0, "EV").unwrap(),
        2
    );
    let out = place(&fx, &spec(3, "M-3", Side::Yes, 44, 10));
    let PlaceOutcome::Refused { why, detail } = out else {
        panic!("expected a refusal, got {out:?}");
    };
    assert_eq!(why, "event_exposure");
    assert_eq!(detail["open"], 2, "{detail}");
    assert_eq!(detail["max"], MAX_OPEN_PER_EVENT, "{detail}");
    assert_eq!(detail["event_ticker"], "EV", "{detail}");
    let log = log_text(&fx);
    assert!(
        log.contains("\"kind\":\"maker_refused\"") && log.contains("event_exposure"),
        "{log}"
    );

    // Q1 has its own count on the same event.
    let mut q1 = spec(3, "M-3", Side::Yes, 44, 10);
    q1.policy = Policy::Q1;
    placed(&fx, &q1);
    assert_eq!(
        maker::maker_exposure(&fx.conn, Policy::Q1, "EV").unwrap(),
        1
    );

    // Fill the first Q0 order: an open maker trade plus a pending order is still 2.
    trade(&fx.conn, 1, "M-1", T + 60, 40.0, 10.0);
    assert_eq!(resolve(&fx, T + 120).filled, 1);
    assert_eq!(order(&fx.conn, first).0, "filled");
    assert_eq!(
        maker::maker_exposure(&fx.conn, Policy::Q0, "EV").unwrap(),
        2
    );
    assert!(matches!(
        place(&fx, &spec(4, "M-4", Side::Yes, 44, 10)),
        PlaceOutcome::Refused {
            why: "event_exposure",
            ..
        }
    ));

    // Another event is free.
    let mut ev2 = spec(5, "M-5", Side::Yes, 44, 10);
    ev2.event = "EV2";
    placed(&fx, &ev2);

    // Under MIN_CONTRACTS is refused before the exposure check.
    let out = place(&fx, &spec(6, "M-6", Side::Yes, 44, MIN_CONTRACTS - 1));
    assert!(
        matches!(
            out,
            PlaceOutcome::Refused {
                why: "size_too_small",
                ..
            }
        ),
        "{out:?}"
    );

    // A retry of a placed (candidate, policy) gets the same order back, even when the event is full.
    assert_eq!(
        place(&fx, &spec(1, "M-1", Side::Yes, 44, 10)),
        PlaceOutcome::Placed(first)
    );
    let orders: i64 = fx
        .conn
        .query_row("SELECT COUNT(*) FROM maker_orders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(orders, 4, "Q0 x2 in EV, Q1 in EV, Q0 in EV2");
    let refused: Option<i64> = fx
        .conn
        .query_row(
            "SELECT id FROM maker_orders WHERE candidate_id = 3 AND policy = 'Q0'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(refused, None);
}
