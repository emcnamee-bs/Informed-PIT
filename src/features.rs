//! Order-flow features of a score's move window, read from `trades`: how big the largest single print was,
//! how many prints there were, and how much of the volume the largest print carries. Stored beside every
//! score (`scores.parts_json`, `candidate_markets.score_json`) and on `candidates.features_json`, so a later
//! analysis can ask whether one big print (an informed taker) separates real moves from noise.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Seconds before `from_ts` a trade may sit and still count: the scorer attributes a trade to the bar
/// after it (see `score::load_bars`), so the window's first bar reads the minute before `from_ts`.
const LEAD_S: i64 = 60;

/// Print-size summary of a window. All zero when the window holds no trades.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct OrderFlow {
    /// Contracts in the largest single print.
    pub max_print: i64,
    /// Number of prints.
    pub n_prints: i64,
    /// `max_print` over the window's total contracts (0.0 when there are none).
    pub top_share: f64,
}

/// The order flow of `ticker` over trades with `from_ts - 60 <= ts <= to_ts`. Counts are contracts as
/// `trades.count` stores them (REAL), rounded to whole contracts per print.
pub fn order_flow(
    conn: &Connection,
    ticker: &str,
    from_ts: i64,
    to_ts: i64,
) -> rusqlite::Result<OrderFlow> {
    let mut stmt =
        conn.prepare("SELECT count FROM trades WHERE ticker = ?1 AND ts >= ?2 AND ts <= ?3")?;
    let rows = stmt.query_map(params![ticker, from_ts - LEAD_S, to_ts], |r| {
        r.get::<_, f64>(0)
    })?;
    let (mut max_print, mut n_prints, mut sum) = (0_i64, 0_i64, 0_i64);
    for row in rows {
        let count = row?.round() as i64;
        max_print = max_print.max(count);
        n_prints += 1;
        sum += count;
    }
    let top_share = if sum > 0 {
        max_print as f64 / sum as f64
    } else {
        0.0
    };
    Ok(OrderFlow {
        max_print,
        n_prints,
        top_share,
    })
}

/// Read the flow back from a stored score JSON (`scores.parts_json` / `candidate_markets.score_json`).
/// Missing keys, such as on scores stored before this was added, read as 0.
pub fn from_score_json(v: &Value) -> OrderFlow {
    OrderFlow {
        max_print: v["max_print"].as_i64().unwrap_or(0),
        n_prints: v["n_prints"].as_i64().unwrap_or(0),
        top_share: v["top_share"].as_f64().unwrap_or(0.0),
    }
}
