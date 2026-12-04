use informed_pit::db;
use informed_pit::features::{from_score_json, order_flow, OrderFlow};
use rusqlite::{params, Connection};
use serde_json::json;

const FROM: i64 = 1_800_000_000;
const TO: i64 = FROM + 600;

fn conn() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let c = db::open(&dir.path().join("pit.db")).unwrap();
    (dir, c)
}

fn trade(c: &Connection, id: &str, ticker: &str, ts: i64, count: f64) {
    c.execute(
        "INSERT INTO trades (trade_id, ticker, ts, yes_price_c, count, taker_side) VALUES (?1, ?2, ?3, 50, ?4, 'yes')",
        params![id, ticker, ts, count],
    )
    .unwrap();
}

#[test]
fn order_flow_counts_prints_in_window() {
    let (_d, c) = conn();
    trade(&c, "a", "T", FROM - 60, 300.0); // the window's first second: FROM - 60
    trade(&c, "b", "T", FROM + 100, 100.4); // rounds to 100
    trade(&c, "c", "T", TO, 50.0); // the window's last second
    trade(&c, "d", "T", FROM - 61, 999.0); // before the window
    trade(&c, "e", "T", TO + 1, 999.0); // after the window
    trade(&c, "f", "OTHER", FROM + 5, 999.0); // another market
    let f = order_flow(&c, "T", FROM, TO).unwrap();
    assert_eq!((f.max_print, f.n_prints), (300, 3));
    assert!((f.top_share - 300.0 / 450.0).abs() < 1e-12);
}

#[test]
fn order_flow_empty_window_is_zero() {
    let (_d, c) = conn();
    trade(&c, "a", "T", FROM - 3_600, 80.0);
    assert_eq!(order_flow(&c, "T", FROM, TO).unwrap(), OrderFlow::default());
    assert_eq!(OrderFlow::default().top_share, 0.0);
}

#[test]
fn from_score_json_reads_keys_and_defaults_to_zero() {
    let v = json!({"max_print": 7, "n_prints": 2, "top_share": 0.7});
    assert_eq!(
        from_score_json(&v),
        OrderFlow {
            max_print: 7,
            n_prints: 2,
            top_share: 0.7
        }
    );
    assert_eq!(
        from_score_json(&json!({"total": 50.0})),
        OrderFlow::default()
    );
}
