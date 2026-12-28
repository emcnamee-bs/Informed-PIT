//! `informed-pit report <candidate_id>`: the whole trail of one candidate, as JSON or readable text.
//!
//! Sections in pipeline order: `candidate`, `members` (its markets), the RSS `searches`, the Haiku `dossier`
//! (one row at most; `sources_json` and `catalyst_json` come parsed as `sources` and `catalyst`), the model
//! `decisions_llm` (Q1 then Q2), the three `policy_decisions` (Q0 to Q2, every column), the `maker_orders`
//! (Q0 to Q2), the `labels` (the stored passes and the `derived_label`), `llm_calls` (metering only, not the
//! prompt bodies, which stay in the table), `paper_trades`, `settlements`, `events` and `errors`.

use anyhow::{bail, Result};
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::labels;

/// Longest value printed in text mode (JSON mode prints everything).
const TEXT_MAX_CHARS: usize = 400;

const SECTIONS: &[(&str, &str)] = &[
    ("candidate", "SELECT * FROM candidates WHERE id = ?1"),
    (
        "members",
        "SELECT * FROM candidate_markets WHERE candidate_id = ?1 ORDER BY ticker",
    ),
    (
        "searches",
        "SELECT * FROM searches WHERE candidate_id = ?1 ORDER BY id",
    ),
    ("dossier", "SELECT * FROM dossiers WHERE candidate_id = ?1"),
    (
        "decisions_llm",
        "SELECT * FROM decisions_llm WHERE candidate_id = ?1 ORDER BY policy, id",
    ),
    (
        "policy_decisions",
        "SELECT * FROM policy_decisions WHERE candidate_id = ?1 ORDER BY policy, id",
    ),
    (
        "maker_orders",
        "SELECT * FROM maker_orders WHERE candidate_id = ?1 ORDER BY policy, id",
    ),
    (
        "labels",
        "SELECT * FROM labels WHERE candidate_id = ?1 ORDER BY pass",
    ),
    (
        "llm_calls",
        "SELECT id, ts, role, model_requested, model_used, status, error, input_tokens, output_tokens,
                cost_usd, latency_ms, search_count, resume_index
         FROM llm_calls WHERE candidate_id = ?1 ORDER BY id",
    ),
    (
        "paper_trades",
        "SELECT * FROM paper_trades WHERE candidate_id = ?1 ORDER BY id",
    ),
    (
        "settlements",
        "SELECT s.* FROM settlements s JOIN paper_trades p ON p.id = s.trade_id
         WHERE p.candidate_id = ?1 ORDER BY s.id",
    ),
    (
        "events",
        "SELECT * FROM events WHERE candidate_id = ?1 ORDER BY id",
    ),
    (
        "errors",
        "SELECT * FROM errors WHERE candidate_id = ?1 ORDER BY id",
    ),
];

fn rows(conn: &Connection, sql: &str, id: i64) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    let mut q = stmt.query([id])?;
    while let Some(r) = q.next()? {
        let mut obj = Map::new();
        for (i, name) in names.iter().enumerate() {
            let v = match r.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => Value::from(n),
                ValueRef::Real(f) => Value::from(f),
                ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(b) => Value::from(format!("<{} bytes>", b.len())),
            };
            obj.insert(name.clone(), v);
        }
        out.push(Value::Object(obj));
    }
    Ok(out)
}

/// The text column `from` becomes `to`, parsed as JSON (the text itself when it is not JSON, null when
/// absent).
fn parse_json_column(row: &mut Value, from: &str, to: &str) {
    let Some(obj) = row.as_object_mut() else {
        return;
    };
    let parsed = match obj.remove(from) {
        Some(Value::String(t)) => serde_json::from_str(&t).unwrap_or(Value::String(t)),
        _ => Value::Null,
    };
    obj.insert(to.to_string(), parsed);
}

/// A dossier row's `sources_json` becomes `sources` (`{"explaining": [...], "expectation": [...]}`) and its
/// `catalyst_json` becomes `catalyst`.
fn parse_dossier(row: &mut Value) {
    parse_json_column(row, "sources_json", "sources");
    parse_json_column(row, "catalyst_json", "catalyst");
}

/// The trail as one JSON object (one key per section; `candidate` is an object, `labels` is
/// `{passes: [...], derived_label}`, the rest arrays).
pub fn build(conn: &Connection, candidate_id: i64) -> Result<Value> {
    let mut out = Map::new();
    for (name, sql) in SECTIONS {
        let mut r = rows(conn, sql, candidate_id)?;
        let v = match *name {
            "candidate" => {
                if r.is_empty() {
                    bail!("no candidate {candidate_id}");
                }
                r.remove(0)
            }
            "dossier" => {
                r.iter_mut().for_each(parse_dossier);
                Value::Array(r)
            }
            "labels" => json!({
                "passes": r,
                "derived_label": labels::label_of(conn, candidate_id)?.as_str(),
            }),
            _ => Value::Array(r),
        };
        out.insert((*name).to_string(), v);
    }
    Ok(Value::Object(out))
}

fn short(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let s = s.replace('\n', " ");
    if s.chars().count() > TEXT_MAX_CHARS {
        format!(
            "{}... ({} chars)",
            s.chars().take(TEXT_MAX_CHARS).collect::<String>(),
            s.chars().count()
        )
    } else {
        s
    }
}

fn row_text(row: &Value) -> String {
    row.as_object()
        .map(|o| {
            o.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| format!("{k}={}", short(v)))
                .collect::<Vec<_>>()
                .join("  ")
        })
        .unwrap_or_default()
}

/// The trail as readable text: one header per section, one line per row (`column=value`, nulls left out,
/// long values cut at 400 characters). `labels` shows its derived label in the header, then the passes.
pub fn text(trail: &Value) -> String {
    let mut out = String::new();
    for (name, _) in SECTIONS {
        let v = &trail[*name];
        match v {
            Value::Array(rows) => {
                out.push_str(&format!("== {name} ({})\n", rows.len()));
                for r in rows {
                    out.push_str(&format!("  {}\n", row_text(r)));
                }
            }
            Value::Object(o) if *name == "labels" => {
                let passes = o.get("passes").and_then(Value::as_array);
                let derived = o.get("derived_label").map_or(String::new(), short);
                out.push_str(&format!(
                    "== {name} (derived_label={derived}, {} passes)\n",
                    passes.map_or(0, Vec::len)
                ));
                for r in passes.into_iter().flatten() {
                    out.push_str(&format!("  {}\n", row_text(r)));
                }
            }
            other => out.push_str(&format!("== {name}\n  {}\n", row_text(other))),
        }
    }
    out
}
