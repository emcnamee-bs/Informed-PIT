//! News search: Bing News RSS ([`rss`]).
//!
//! Informed-PIT 2 sends one RSS request per candidate on the best market's title ([`search_title`]), stored in
//! `searches` for the record; no model reads its hits (spec section 8.3).

pub mod rss;

use chrono::Utc;
use rusqlite::{params, Connection};
use serde_json::json;

use crate::eventlog::EventLog;
use crate::http::Http;

/// One article found by a search. `link` is as the service gave it (Bing News links are `apiclick.aspx` redirect URLs carrying the publisher URL; see [`bing_publisher_url`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub title: String,
    pub link: String,
    /// Publisher name; empty when the service gave none.
    pub source: String,
    /// RSS `pubDate` (UTC unix seconds), for RSS hits.
    pub rss_pub_ts: Option<i64>,
    pub snippet: String,
}

/// Base URL of Bing News; tests point it at a mock server.
#[derive(Debug, Clone)]
pub struct NewsEndpoints {
    pub rss_base: String,
}

impl Default for NewsEndpoints {
    fn default() -> NewsEndpoints {
        NewsEndpoints {
            rss_base: "https://www.bing.com".to_string(),
        }
    }
}

/// The publisher URL inside a Bing News click link (`bing.com/news/apiclick.aspx?...&url=<publisher>&...`):
/// the plain `url` query parameter, accepted only when it is an http(s) URL that is not itself on bing.com.
/// `None` for any other link.
pub fn bing_publisher_url(link: &reqwest::Url) -> Option<String> {
    let host = link.host_str()?.to_ascii_lowercase();
    if !(host == "bing.com" || host.ends_with(".bing.com"))
        || !link.path().eq_ignore_ascii_case("/news/apiclick.aspx")
    {
        return None;
    }
    let (_, target) = link.query_pairs().find(|(k, _)| k == "url")?;
    let target = reqwest::Url::parse(&target).ok()?;
    let target_host = target.host_str()?.to_ascii_lowercase();
    let on_bing = target_host == "bing.com" || target_host.ends_with(".bing.com");
    (matches!(target.scheme(), "http" | "https") && !on_bing).then(|| target.to_string())
}

/// Link used for deduplication: a Bing click link stands for its publisher URL (the click link's other
/// parameters differ per request); otherwise scheme and host lowercased. Fragment and `utm_*` parameters
/// are dropped.
pub fn canonical_link(link: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(link.trim()) else {
        return link.trim().to_string();
    };
    if let Some(publisher) = bing_publisher_url(&url) {
        if let Ok(p) = reqwest::Url::parse(&publisher) {
            url = p;
        }
    }
    url.set_fragment(None);
    if let Some(query) = url.query().map(str::to_string) {
        let kept: Vec<&str> = query
            .split('&')
            .filter(|kv| {
                let key = kv.split('=').next().unwrap_or("").to_ascii_lowercase();
                !kv.is_empty() && !key.starts_with("utm_")
            })
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            url.set_query(Some(&kept.join("&")));
        }
    }
    url.to_string()
}

/// One row of `searches`.
struct SearchRow<'a> {
    candidate_id: i64,
    source: &'static str,
    query: &'a str,
    url: &'a str,
    http_status: Option<u16>,
    n_results: Option<usize>,
    ok: bool,
    error: Option<&'a str>,
    raw_path: Option<&'a str>,
    latency_ms: Option<u64>,
}

fn insert_search(conn: &Connection, row: &SearchRow) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO searches (candidate_id, ts, source, query, url, http_status, n_results, ok, error, \
         raw_path, latency_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            row.candidate_id,
            Utc::now().timestamp(),
            row.source,
            row.query,
            row.url,
            row.http_status,
            row.n_results.map(|n| n as i64),
            row.ok,
            row.error,
            row.raw_path,
            row.latency_ms.map(|n| n as i64),
        ],
    )?;
    Ok(())
}

/// One Bing News RSS request for `title` (the best market's title), recorded as a `searches` row (and a
/// `news_search_done` or `rss_query_failed` line). Never fails: a failure is logged and the candidate goes on.
/// Returns whether the request succeeded. Nothing reads the hits; they stay in the stored raw body.
pub async fn search_title(
    http: &Http,
    conn: &Connection,
    log: &EventLog,
    ep: &NewsEndpoints,
    title: &str,
    candidate_id: i64,
) -> bool {
    let url = rss::request_url(ep, title);
    let url = url.as_str();
    match rss::search_detailed(http, ep, title, candidate_id).await {
        Ok(res) => {
            record(
                conn,
                log,
                &SearchRow {
                    candidate_id,
                    source: "rss",
                    query: title,
                    url,
                    http_status: Some(res.http_status),
                    n_results: Some(res.hits.len()),
                    ok: true,
                    error: None,
                    raw_path: Some(&res.raw_path),
                    latency_ms: Some(res.elapsed_ms),
                },
            );
            log.log(
                "news_search_done",
                Some(candidate_id),
                json!({"query": title, "hits": res.hits.len()}),
            );
            true
        }
        Err(e) => {
            let msg = e.to_string();
            record(
                conn,
                log,
                &SearchRow {
                    candidate_id,
                    source: "rss",
                    query: title,
                    url,
                    http_status: e.http_status,
                    n_results: None,
                    ok: false,
                    error: Some(&msg),
                    raw_path: e.raw_path.as_deref(),
                    latency_ms: e.elapsed_ms,
                },
            );
            log.log(
                "rss_query_failed",
                Some(candidate_id),
                json!({"query": title, "error": msg}),
            );
            false
        }
    }
}

/// Insert a `searches` row; a database failure is logged, never fatal.
fn record(conn: &Connection, log: &EventLog, row: &SearchRow) {
    if let Err(e) = insert_search(conn, row) {
        log.log(
            "search_log_failed",
            Some(row.candidate_id),
            json!({"source": row.source, "error": e.to_string()}),
        );
    }
}
