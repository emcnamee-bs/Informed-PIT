use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use informed_pit::eventlog::EventLog;
use informed_pit::http::Http;
use informed_pit::kalshi::Client;
use informed_pit::llm::{
    web_fetch_tool, web_search_tool, CallMeta, CallOpts, Llm, Model, ANTHROPIC_BASE,
};
use informed_pit::{analysis, config, db, report, review, run, status, universe};

#[derive(Parser)]
#[command(
    name = "informed-pit",
    version,
    about = "Paper-trading Kalshi bot: surprise-move detector with news check"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The service: watcher, scorer, investigator, settlement and status.json (systemd runs this).
    Run {
        /// Universe rules file (a relative path not found in the working directory is also looked up next to
        /// the repo the binary was built in).
        #[arg(long, default_value = "config/universe.toml")]
        rules: PathBuf,
    },
    /// Start the 30-day run now (new candidates from now on). Refuses if a run was already started.
    Start {
        /// Required: starting freezes the run window and cannot be undone.
        #[arg(long)]
        confirm: bool,
    },
    /// Kill switch: no new investigations (kv flag and the PAUSE file in the data dir).
    Pause,
    /// Clear the kill switch (kv flag and PAUSE file).
    Resume,
    /// Copy the database to `<data dir>/backups/pit-YYYY-MM-DD.db` now (the service does this daily) and
    /// print the path; the 7 newest copies are kept.
    Backup,
    /// Print the status JSON (what status.json holds).
    Status,
    /// Print the whole trail of one candidate.
    Report {
        candidate_id: i64,
        /// JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Run-level tables: funnel, verdict per policy, what buying every candidate would have made (25 contracts
    /// at the candidate price) by bucket, labels and slippage. Asks Kalshi for missing results and caches the
    /// final ones in the database.
    Analysis {
        /// JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Read results from the cache only; make no Kalshi requests.
        #[arg(long)]
        no_fetch: bool,
    },
    /// Print the verdict on the settled paper trades (provisional until the last trade settles).
    Verdict,
    /// Build the market universe (the markets the watcher polls).
    Universe {
        /// Only print what would be kept; touch no data dir (uses a throw-away in-memory database).
        #[arg(long)]
        dry_run: bool,
        /// Universe rules file.
        #[arg(long, default_value = "config/universe.toml")]
        rules: PathBuf,
    },
    /// Four live calls (needs ANTHROPIC_API_KEY): a tiny Haiku and a tiny Sonnet JSON call, then one Sonnet
    /// and one Haiku call that each use the web search tool once (Sonnet also has web fetch). Prints per call
    /// the model served, tokens, searches billed, cost and latency, and ends with the total searches billed
    /// (expected 2) and the spend. Costs about 3 cents and counts against today's and the run's caps.
    LlmSmoke,
    /// One live P3 search review (needs ANTHROPIC_API_KEY) of TICKER with a synthetic move: the real
    /// SYSTEM_PROMPT_V2_SEARCH and user prompt, the same tools and limits as the service, on a 10 c rise to the
    /// current mid over 5 minutes that started 5 minutes ago. Writes only its `llm_calls` row(s), no review row.
    /// Prints the model served, tokens, searches billed, cost, latency, the number of text blocks in the final
    /// reply, whether the JSON parsed, and the decision, probability and explaining-source count. Costs roughly
    /// 10-50 cents and counts against the caps: run it before `start --confirm` to size the search limits.
    ReviewSmoke {
        /// Kalshi market ticker (an open market with a quote).
        ticker: String,
        /// Universe rules file (for the series tag).
        #[arg(long, default_value = "config/universe.toml")]
        rules: PathBuf,
    },
    /// One live Bing News RSS search for QUERY (no key needed). Prints the hit count and the newest and
    /// oldest hit age.
    NewsSmoke {
        /// Search text, used as the RSS `q` as given.
        query: String,
    },
}

// Futures that hold a rusqlite connection are not Send, so the service runs on one thread.
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Run { rules } => run_cmd(&rules).await,
        Command::Start { confirm } => start_cmd(confirm),
        Command::Pause => pause_cmd(true),
        Command::Resume => pause_cmd(false),
        Command::Status => status_cmd(),
        Command::Report { candidate_id, json } => report_cmd(candidate_id, json),
        Command::Analysis { json, no_fetch } => analysis_cmd(json, !no_fetch).await,
        Command::Verdict => verdict_cmd(),
        Command::Backup => backup_cmd(),
        Command::Universe { dry_run, rules } => universe_cmd(dry_run, &rules).await,
        Command::LlmSmoke => llm_smoke_cmd().await,
        Command::ReviewSmoke { ticker, rules } => review_smoke_cmd(&ticker, &rules).await,
        Command::NewsSmoke { query } => news_smoke_cmd(&query).await,
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn open_db(settings: &config::Settings) -> Result<rusqlite::Connection> {
    let path = settings.data_dir.join("pit.db");
    db::open(&path).with_context(|| format!("open {}", path.display()))
}

/// `path` as given when it exists or is absolute, else the same relative path under the source tree the
/// binary sits in (`<repo>/target/release/informed-pit` -> `<repo>/<path>`), so the unit's working directory
/// does not matter.
fn resolve_rules(path: &std::path::Path) -> PathBuf {
    if path.exists() || path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent()?.parent()?.parent().map(|repo| repo.join(path)))
        .filter(|p| p.exists())
        .unwrap_or_else(|| path.to_path_buf())
}

async fn run_cmd(rules_path: &std::path::Path) -> Result<()> {
    let rules_path = resolve_rules(rules_path);
    let rules = universe::UniverseRules::load(&rules_path)
        .with_context(|| format!("load {}", rules_path.display()))?;
    run::serve(config::Settings::from_env(), rules).await
}

fn start_cmd(confirm: bool) -> Result<()> {
    anyhow::ensure!(
        confirm,
        "starting the 30-day run cannot be undone; re-run as `informed-pit start --confirm`"
    );
    let settings = config::Settings::from_env();
    let conn = open_db(&settings)?;
    let (start, end) = run::start(&conn, &EventLog::new(&settings.data_dir), now())?;
    println!(
        "run started {} UTC (ts {start}); new candidates until {} UTC (ts {end})",
        chrono::DateTime::from_timestamp(start, 0).unwrap_or_default(),
        chrono::DateTime::from_timestamp(end, 0).unwrap_or_default()
    );
    Ok(())
}

fn pause_cmd(paused: bool) -> Result<()> {
    let settings = config::Settings::from_env();
    let conn = open_db(&settings)?;
    let log = EventLog::new(&settings.data_dir);
    run::set_paused(&conn, &log, &settings.data_dir, paused, now())?;
    println!(
        "{}",
        if paused {
            "paused: no new investigations or label passes (watching, scoring and settlement continue)"
        } else {
            "resumed"
        }
    );
    Ok(())
}

fn backup_cmd() -> Result<()> {
    let settings = config::Settings::from_env();
    let conn = open_db(&settings)?;
    let path = db::backup(&conn, &settings.data_dir, now())?;
    println!("{}", path.display());
    Ok(())
}

fn status_cmd() -> Result<()> {
    let settings = config::Settings::from_env();
    let conn = open_db(&settings)?;
    let value = status::build(&conn, &settings, now())?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

fn report_cmd(candidate_id: i64, json: bool) -> Result<()> {
    let settings = config::Settings::from_env();
    let conn = open_db(&settings)?;
    let trail = report::build(&conn, candidate_id)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&trail)?);
    } else {
        print!("{}", report::text(&trail));
    }
    Ok(())
}

async fn analysis_cmd(json: bool, fetch: bool) -> Result<()> {
    let settings = config::Settings::from_env();
    let conn = open_db(&settings)?;
    let http = Http::new(EventLog::new(&settings.data_dir));
    // Hundreds of one-off market reads: keep their bodies out of the data dir's raw/ store.
    let client = Client::new(&http).without_raw_bodies();
    let v = analysis::build(&client, &conn, now(), fetch).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print!("{}", analysis::text(&v));
    }
    Ok(())
}

fn verdict_cmd() -> Result<()> {
    let settings = config::Settings::from_env();
    let conn = open_db(&settings)?;
    // JSON object keyed "P0".."P3".
    let v: std::collections::BTreeMap<&str, _> = run::load_verdicts(&conn, now())?
        .into_iter()
        .map(|(p, v)| (p.as_str(), v))
        .collect();
    println!("{}", serde_json::to_string_pretty(&v)?);
    Ok(())
}

async fn universe_cmd(dry_run: bool, rules_path: &std::path::Path) -> Result<()> {
    let rules = universe::UniverseRules::load(rules_path)?;
    let now = chrono::Utc::now().timestamp();
    if dry_run {
        let tmp = tempdir_for_dry_run()?;
        let http = Http::new(EventLog::new(&tmp));
        let conn = rusqlite::Connection::open_in_memory()?;
        // Same schema as the real database, so the category cache (kv) works.
        conn.execute_batch("CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);")?;
        let plan = universe::plan(&Client::new(&http), &conn, &rules, now).await?;
        print_summary(&plan);
        let _ = std::fs::remove_dir_all(&tmp);
        return Ok(());
    }
    let settings = config::Settings::from_env();
    let conn = db::open(&settings.data_dir.join("pit.db")).context("open pit.db")?;
    let log = EventLog::new(&settings.data_dir);
    let http = Http::new(EventLog::new(&settings.data_dir));
    let id = universe::refresh(&http, &conn, &log, &rules, now).await?;
    println!("universe run {id} recorded");
    Ok(())
}

async fn llm_smoke_cmd() -> Result<()> {
    let settings = config::Settings::from_env();
    anyhow::ensure!(
        settings.anthropic_key.is_some(),
        "ANTHROPIC_API_KEY is not set (put it in ~/.config/informed-pit/env)"
    );
    let conn = db::open(&settings.data_dir.join("pit.db")).context("open pit.db")?;
    let log = EventLog::new(&settings.data_dir);
    let http = Http::new(EventLog::new(&settings.data_dir));
    let llm = Llm::new(&http, &conn, &log, &settings, ANTHROPIC_BASE);
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"answer": {"type": "string"}},
        "required": ["answer"],
        "additionalProperties": false
    });
    let mut searches = 0;
    for model in [Model::Haiku, Model::Sonnet] {
        let (value, meta) = llm
            .json_call(
                model,
                "smoke",
                None,
                "Reply with the JSON object asked for, nothing else.",
                "Put the word pong in the answer field.",
                schema.clone(),
                300,
            )
            .await
            .with_context(|| format!("{} call", model.id()))?;
        searches += meta.search_count;
        print_smoke_call("json", model, &meta, &value);
    }
    // The two kinds of tool call the service makes, each shrunk to one search: a search review (Sonnet, search
    // and fetch) and a label pass (Haiku, search only).
    let system = "Reply with a JSON object only";
    let user = "Search the web once for the current UTC date on a news site, then reply with \
                {\"date\": \"<YYYY-MM-DD>\", \"source\": \"<url>\"} as the last text.";
    let sonnet_opts = CallOpts {
        tools: vec![web_search_tool(1), web_fetch_tool(1, 4_000)],
        effort: Some("low"),
        search_max_uses: 1,
        deadline_ts: None,
        timeout: None,
    };
    let haiku_opts = CallOpts {
        tools: vec![web_search_tool(1)],
        effort: None,
        search_max_uses: 1,
        deadline_ts: None,
        timeout: None,
    };
    for (label, model, max_tokens, opts) in [
        ("search+fetch", Model::Sonnet, 2_000, &sonnet_opts),
        ("search", Model::Haiku, 800, &haiku_opts),
    ] {
        let (value, meta) = llm
            .tool_json_call(model, "smoke", None, system, user, max_tokens, opts)
            .await
            .with_context(|| format!("{} {label} call", model.id()))?;
        searches += meta.search_count;
        print_smoke_call(label, model, &meta, &value);
    }
    println!("searches billed in total: {searches} (expected 2)");
    println!(
        "spend today ${:.6}, this run ${:.6}",
        informed_pit::llm::spend_today(&conn),
        informed_pit::llm::spend_run(&conn)
    );
    Ok(())
}

/// `review-smoke`: see the command's doc. Costs roughly 10-50 cents; run it before `start --confirm` to size
/// the search limits (`max_uses`, `max_content_tokens`).
async fn review_smoke_cmd(ticker: &str, rules_path: &std::path::Path) -> Result<()> {
    let settings = config::Settings::from_env();
    anyhow::ensure!(
        settings.anthropic_key.is_some(),
        "ANTHROPIC_API_KEY is not set (put it in ~/.config/informed-pit/env)"
    );
    let rules_path = resolve_rules(rules_path);
    let rules = universe::UniverseRules::load(&rules_path)
        .with_context(|| format!("load {}", rules_path.display()))?;
    let conn = open_db(&settings)?;
    let log = EventLog::new(&settings.data_dir);
    let http = Http::new(EventLog::new(&settings.data_dir));
    let client = Client::new(&http);
    let market = client
        .get_market(ticker)
        .await
        .with_context(|| format!("market {ticker}"))?;
    let mid = informed_pit::watcher::mid_c(market.yes_bid_c, market.yes_ask_c, market.last_c)
        .with_context(|| format!("{ticker} has no quote"))?;
    let mid_c = (mid.round() as i64).clamp(1, 99) as u32;
    let from_c = (mid_c as i64 - 10).clamp(1, 99) as u32;
    let category = client
        .get_event_category(&conn, &market.event_ticker)
        .await
        .unwrap_or(None);
    let series_tag = universe::tag_for(&rules, &market.series_ticker, category.as_deref());
    let now = now();
    let input = review::ReviewInputV2 {
        direction: informed_pit::kalshi::Side::Yes,
        move_start_ts: now - 300,
        now,
        markets: vec![review::ReviewMarket {
            ticker: market.ticker.clone(),
            title: market.title.clone(),
            subtitle: market.subtitle.clone(),
            rules: market.rules_primary.clone(),
            from_c,
            to_c: mid_c,
            window_min: 5,
            current_mid_c: Some(mid),
        }],
        bars_ticker: market.ticker.clone(),
        bars: Vec::new(),
        flow: informed_pit::features::OrderFlow {
            max_print: 300,
            n_prints: 5,
            top_share: 0.5,
        },
        series_tag: series_tag.to_string(),
    };
    println!(
        "{ticker}: {} (series tag {series_tag}), synthetic move {from_c} -> {mid_c} c over 5 min",
        market.title
    );
    let llm = Llm::new(&http, &conn, &log, &settings, ANTHROPIC_BASE);
    let result = llm
        .tool_json_call(
            Model::Sonnet,
            "review_smoke",
            None,
            review::SYSTEM_PROMPT_V2_SEARCH,
            &review::user_prompt_v2(&input),
            review::SEARCH_MAX_TOKENS,
            &review::search_call_opts(),
        )
        .await;
    // The final reply is the newest review_smoke row; count its text blocks (citations split the answer).
    let (calls, last_response): (i64, Option<String>) = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM llm_calls WHERE role = 'review_smoke' AND ts >= ?1),
                (SELECT response_json FROM llm_calls WHERE role = 'review_smoke' ORDER BY id DESC LIMIT 1)",
        [now],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let text_blocks = last_response
        .as_deref()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        .and_then(|v| v["content"].as_array().cloned())
        .map(|c| c.iter().filter(|b| b["type"] == "text").count())
        .unwrap_or(0);
    match result {
        Ok((value, meta)) => {
            println!(
                "served by {}, {} in / {} out tokens, {} searches billed, ${:.4}, {} ms, {} request(s)",
                meta.model_used,
                meta.usage.input_tokens,
                meta.usage.output_tokens,
                meta.search_count,
                meta.cost_usd,
                meta.latency_ms,
                meta.call_ids.len(),
            );
            println!("text blocks in the final reply: {text_blocks}");
            println!("JSON parsed: yes");
            let explaining = value["explaining_sources"].as_array().map_or(0, Vec::len);
            println!(
                "decision {}, probability {}, explaining_sources {explaining}",
                value["decision"], value["probability"]
            );
            Ok(())
        }
        Err(e) => {
            let spent: f64 = conn.query_row(
                "SELECT COALESCE(SUM(cost_usd), 0) FROM llm_calls WHERE role = 'review_smoke' AND ts >= ?1",
                [now],
                |r| r.get(0),
            )?;
            println!("{calls} request(s), ${spent:.4} spent");
            println!("text blocks in the final reply: {text_blocks}");
            println!("JSON parsed: no ({e})");
            Err(anyhow::anyhow!("review smoke failed: {e}"))
        }
    }
}

fn print_smoke_call(label: &str, model: Model, meta: &CallMeta, value: &serde_json::Value) {
    println!(
        "{label}: {} served by {}, {} in / {} out tokens, {} searches billed, ${:.6}, {} ms -> {value}",
        model.id(),
        meta.model_used,
        meta.usage.input_tokens,
        meta.usage.output_tokens,
        meta.search_count,
        meta.cost_usd,
        meta.latency_ms,
    );
}

async fn news_smoke_cmd(query: &str) -> Result<()> {
    let tmp = tempdir_for_dry_run()?;
    let http = Http::new(EventLog::new(&tmp));
    let ep = informed_pit::news::NewsEndpoints::default();
    let result = informed_pit::news::rss::search_detailed(&http, &ep, query, 0).await;
    let res = match result {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(anyhow::anyhow!("{e} (url {})", e.url));
        }
    };
    println!(
        "{} hits (http {}, {} ms)",
        res.hits.len(),
        res.http_status,
        res.elapsed_ms
    );
    let now = chrono::Utc::now().timestamp();
    let ages: Vec<i64> = res
        .hits
        .iter()
        .filter_map(|h| h.rss_pub_ts)
        .map(|t| now - t)
        .collect();
    if let (Some(min), Some(max)) = (ages.iter().min(), ages.iter().max()) {
        println!(
            "article age: newest {:.1} h, oldest {:.1} h ({} of {} hits dated)",
            *min as f64 / 3600.0,
            *max as f64 / 3600.0,
            ages.len(),
            res.hits.len()
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

fn tempdir_for_dry_run() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("informed-pit-dry-run-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn print_summary(plan: &universe::Plan) {
    let sel = &plan.selection;
    println!(
        "fetched {} open markets, looked up {} series ({} lookup failures)",
        plan.fetched, plan.series_looked_up, plan.lookup_failures
    );
    println!("kept {}", sel.kept.len());
    let mut reasons: Vec<_> = sel.reject_counts().into_iter().collect();
    reasons.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    for (reason, n) in reasons {
        println!("  rejected {n:>6}  {reason}");
    }
    let mut by_category: std::collections::BTreeMap<String, usize> = Default::default();
    let kept: std::collections::HashSet<&str> = sel.kept.iter().map(String::as_str).collect();
    for mc in plan
        .candidates
        .iter()
        .filter(|mc| kept.contains(mc.market.ticker.as_str()))
    {
        *by_category
            .entry(mc.category.clone().unwrap_or_default())
            .or_insert(0) += 1;
    }
    println!("kept by category: {by_category:?}");
    let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
    for mc in &plan.candidates {
        if let Some(c) = &mc.category {
            *seen.entry(c.clone()).or_insert(0) += 1;
        }
    }
    println!("categories seen (markets that reached the category lookup): {seen:?}");
}
