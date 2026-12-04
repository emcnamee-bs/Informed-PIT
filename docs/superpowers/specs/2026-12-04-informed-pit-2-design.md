# Informed-PIT 2: design

**Date:** 2026-12-04 · **Status:** draft for owner approval · **Repo:** github.com/emcnamee-bs/Informed-PIT (public) ·
**Supersedes:** the run-1 design (`2026-11-18-informed-pit-design.md`) for everything it contradicts; what it does not
mention stays as built. **Evidence:** `docs/analysis/2026-12-04-run1-day15-analysis.md`.

Owner decisions are marked **(owner)**; choices the author made and the owner can overturn are **(proposal)**.

## 1. Intent

Run 1 (started 2026-11-19) is being retired on day 15 at -$44.76 because its news leg never worked: 29 of 5,996
articles fell in the time window, the EXPLAINED branch fired zero times, and Sonnet decided from minute bars alone.
The thesis (a sharp, one-sided Kalshi move that no public information explains is worth following with a paper buy)
is therefore untested, not disproven.

Version 2 restarts the 30-day paper run from scratch **(owner)** with three changes: the news leg is rebuilt on
Anthropic's server-side web search and web fetch tools so a review actually reads the news; every candidate is
re-checked at 2, 12 and 48 hours so "unexplained at minute 6, explained later" (the insider signature) becomes a
stored label; and the same stream of candidates feeds four paper policies side by side, each with its own ledger
and verdict, so the run says whether the rules, Sonnet, and the search each earn their keep **(owner)**.

**Success (owner, unchanged):** a policy is kept if its settled paper P&L after fees is positive with at least 30
settled trades; voids excluded. Each policy gets its own verdict. The verdict rule and the policies are fixed before
the run starts and not changed during it.

## 2. Goals, non-goals, anti-goals

Goals
- A review that searches, reads and dates the news itself, one agentic call per filtered candidate.
- A label on every candidate: explained at minute 6, explained later (with the source and its publish time), or
  never explained within 48 hours.
- Four policies on one candidate stream, separate ledgers, one tile (slot 15) showing them side by side.
- Fills that cannot pay 44 c of slippage; sizing that cannot risk $22 to win $2.75.
- Spend hard-capped at **$5 per UTC day and $100 per run (owner)**, search fees included.
- Everything logged as in run 1; a nightly database backup; a run-level analysis command.

Non-goals
- No real orders, no Kalshi key. No X / Twitter in this version (a later gated add-on, Politics series only).
- No change to how candidates are found: the watcher, scorer, threshold, dedup and daily cap stay as in run 1 so
  the control policy is faithful and the four policies see identical candidates.
- No learned model, no backtest.

Anti-goals
- A day or run that spends past its cap, or a search fee the governor did not reserve.
- A "no_buy because explained" or an "explained later" label with no source URL and publish time behind it.
- A labelling pass silently skipped (cap, error) without a row saying so.
- Policies changed, or a policy's rules tuned, after the run has started.
- Secrets, article text or logs in the public repo.

## 3. Constraints

- Host, language, deploy: mini-mac, Rust, systemd user unit, bare repo + `deploy` branch, as in run 1.
- Models: `claude-sonnet-5-5` for reviews, `claude-haiku-5-5` for labels. Sonnet 5.5 rejects forced `tool_choice`;
  Haiku calls send `thinking: {type: "disabled"}` as now.
- Tools: `web_search_20260209` ($10 per 1,000 searches, billed per search, failed searches not billed; results carry
  `url`, `title`, `page_age`, `encrypted_content`) and `web_fetch_20260209` (no per-use charge, token cost only; can
  fetch only URLs already in the conversation; `max_content_tokens`). Both verified on platform.claude.com
  2026-12-04. Server tools run a server-side loop; `stop_reason: pause_turn` must be resumed by re-sending.
- Kalshi public API only, ≤ 2 req/s as now. Fee = `ceil(0.07 × n × p × (1-p))` cents (verified against run 1).
- Agent guardrails (claudmin `topics/agent-guardrails.md`) stay mandatory: caps, metering, global rate limits,
  kill switch, steady-state test.

## 4. Approaches considered

1. **Evolve the existing Rust service in place (chosen, owner handed the choice to the author).** Keep watcher,
   scorer, DB, governor, ledger, settlement, status feed; add a policy layer, the tool-using review, the labelling
   scheduler; new data directory. Most code and tests carry over; cost is a schema migration and new prompts.
2. Fresh repo copying the reusable parts. Cleaner break, but duplicated code, lost history, tile hook and deploy
   rebuilt for nothing.
3. Rust core + Python sidecar for the search/review part. Two languages and deploys for what is, on the wire, extra
   JSON in a request the Rust client already sends.

## 5. Architecture

```
 Kalshi public API ──► universe (daily) ──► watcher (60 s) ──► scorer (60 s, unchanged) ──► candidates (unchanged)
                                                                                               │
                        ┌──────────────────────────────────────────────────────────────────────┤
                        ▼                                                                      ▼
            features (order flow, hours to close, series tag)                        labeller (T+2h, T+12h, T+48h,
                        │                                                             Haiku + web search, every candidate)
                        ▼                                                                      │
            policy layer: P0 control · P1 rules · P2 rules+Sonnet(bars) · P3 rules+Sonnet(search)                 │
                        │                 ▲                          ▲                                             │
                        │        Sonnet bars-only review     Sonnet search review (web_search + web_fetch)         │
                        ▼                                                                                          ▼
            four paper ledgers (limit fills, fixed risk) ──► settlement (shared) ──► verdict per policy ──► tile 15
                        └──────────────────────── pit.db + logs + raw + nightly backup ◄──────────────────────────┘
```

## 6. Universe and candidates (unchanged, plus tags)

Universe rules, watcher, score formula, threshold 80, join/dedup/cooldown, 30 candidates/day: **as in run 1**, so P0
is a faithful control and all policies see the same candidates. Two additions:

- `config/universe.toml` gains a `[series_tags]` map (proposal): `data_feed` for series that resolve on a public
  tracker and moved against the bot in run 1: every Science and Technology AI-share / usage series (`KXANTHSHARE`,
  `KXOPENSOURCESHARE`, `KXDEEPSHARE`, `KXGOOGSHARE`, `KXOPENSHARE`, `KXTOKENUSE`, `KXTOPUSAGEAI`, `KXAIMILLENNIUM`,
  `KX*VSPEND`, `KX*VREQ`, `KXSPACEXCOUNT`), and the whole `Science and Technology` category by default; `tracker`
  for shipping transits (`KXHORMUZWEEKLY`, `KXSUEZWEEKLY`, `KXPANAMAWEEKLY`, `KXBABELMANDEBWEEKLY`) and fuel prices
  (`KXDIESEL*`, `KXAAAGAS*`), which were mixed in run 1 and stay tradeable but are tagged so the analysis can split
  them. Tags are logged on every candidate. Untagged = `news`.
- The scorer stores three more features with every score ≥ 40 (proposal): largest single print in the window
  (contracts), number of prints, and the largest print's share of window volume, from the `trades` table. They do
  not change the score; the policies and the analysis use them.

## 7. Policies (the heart of version 2)

A policy is a pure function `(candidate, features, market now, review?) -> Buy(ticker, side, limit, size) | NoBuy(reason)`
plus a fill rule. All four run on every candidate, in order P0..P3, each writing its decision (`policy_decisions`)
and, on a buy, a `paper_trades` row with `policy`. Policies never see each other's ledgers.

| | P0 control | P1 rules | P2 rules + Sonnet (bars) | P3 rules + Sonnet (search) |
|---|---|---|---|---|
| Pre-filter | none | R4 | R4 | R4 |
| LLM | Sonnet bars-only review, **run-1 prompt verbatim** (no articles, effort `medium`) | none | Sonnet bars-only review, **v2 prompt** (§8.1 without the tools) | Sonnet search review (§8.1) |
| Buy when | Sonnet says buy (run-1 rule) | pre-filter passes | Sonnet buy and p ≥ side price + 5 c | Sonnet buy, no public explanation, and p ≥ side price + 5 c |
| Fill | run-1 book walk to 92 c, 25 contracts | limit fill, fixed risk | limit fill, fixed risk | limit fill, fixed risk |
| Per event | one open trade | ≤ 2 open trades | ≤ 2 open trades | ≤ 2 open trades |

**R4 pre-filter (proposal, from run 1, held in both halves):** side price (YES mid for a YES move, 100 − YES mid for
a NO move) between 45 and 85 c, **read from the live market at the policy's decision time** (the price the policy
would pay; the candidate's stored end price is logged beside it, since run 1's evidence used that); market closes
≥ 12 h after the candidate; series tag is not `data_feed`; largest single print in the window < 1,000 contracts. The
filter result is stored for every candidate and policy, P0 included.

**Decision timing and staleness (author's call):** each policy decides at its own time on its own market snapshot:
P0 and P2 when their bars-only review returns, P1 as soon as the candidate is loaded, P3 when the search review
returns. Run 1's staleness rule (20 min from creation, or the mid back past the move's start price) is kept but
applied **per policy at its own buy time**: a policy whose decision outlives it records `no_buy / stale` for itself;
the candidate and the other policies are unaffected. The search review's 600 s timeout and resumes fit inside the
20 min in the normal case; a review that does not is a P3 `stale`, logged with its duration.

**Limit fill (proposal):** limit = side mid at decision time + 3 c; walk the book only through levels at or below
the limit; nothing offered → `no_liquidity`, no trade. **Fixed risk (proposal):** target loss $15: contracts =
floor(1500 / side price in cents), capped by what the book offers at or under the limit; fewer than 5 contracts →
no trade. Fee as now. **Exposure (proposal):** at most 2 open trades per Kalshi event per policy.

**Probability margin:** Sonnet's `probability` (that the move's side wins) must exceed the side's limit price in
cents / 100 by 0.05 (proposal). Stored either way.

P2 and P3 share the pre-filter, so their reviews run only for candidates that pass it; P0's bars-only review runs
for every candidate (≈ 1 c each). **P0 and P2 make separate Sonnet calls (author's call):** P0 sends run 1's prompt
unchanged so it is a faithful control; P2 sends the v2 prompt (base rates, order-flow features, series tag,
probability, effort `high`) with no tools, so the only difference between P2 and P3 is the search. About 1 c more
per filtered candidate.

## 8. The news leg: search review and labelling

### 8.1 Search review (P3), one call per filtered candidate

`claude-sonnet-5-5`, adaptive thinking, effort `high` (proposal; run 1 used 225 output tokens at `medium`), tools
`web_search_20260209` with `max_uses: 4` and `web_fetch_20260209` with `max_uses: 4`, `max_content_tokens: 20000`,
`fallbacks: "default"` as now, timeout 600 s, `pause_turn` resumed up to 3 times (proposal).

Input (JSON inside `<investigation>`, escaped as now): markets (title, subtitle, rules cut to 1,500 chars, from/to,
window, current mid), minute bars from 15 min before the move, the order-flow features, the series tag, the
UTC time now and the move start, and the **base-rate table from the run-1 analysis** (side-price bands, data-feed
markets, single-print sizes, direction), stated as what happened in run 1, not as rules.

Instructions, in substance: search for news about this market's subject published in the last 24 hours (write
queries in plain words, not the market title verbatim; try the entity, the event, and what would have to have
happened); open the promising hits; for each source record its URL, title, publish time as best determined, and
whether it was published before, during or after the move; decide whether public information published before
or during the move justifies its size and speed; estimate the probability that the move's side resolves in its
favour; say buy only if no public explanation was found **and** that probability clears the price. "Nothing found"
is also what noise looks like, so weight the order flow and the market type; a market that resolves on a public
tracker needs no insider.

Output JSON (schema via `output_config.format` if the API accepts it alongside server tools, else JSON-only final
text, parsed and validated; builder verifies which): `explained_by_public_info`, `explaining_sources[]` (url, title,
published_at, timing before/during/after, how_it_explains), `other_sources[]` (url, title, published_at), `decision`
buy/no_buy, `side`, `ticker`, `probability` 0..1, `reason`, `searches_used`. Stored in `sonnet_reviews` with a `kind`
column (`bars`, `search`) and the raw response as now. The same final-decision rule as run 1 applies (side must match
the move, ticker must be a member), plus the probability margin.

**Metering:** the response `usage.server_tool_use.web_search_requests` × $0.01 is added to the call's cost;
`llm_calls` gains `search_count`. The governor's reservation for a search call = token estimate + `max_uses` × $0.01.

### 8.2 Labelling passes (every candidate)

Three Haiku 5.5 calls per candidate at T+2 h, T+12 h and T+48 h after the move start (proposal; Haiku 5.5 is on
the web search tool's supported-model list on platform.claude.com, 2026-12-04; if the extended `llm-smoke` still
fails on it, the pre-decided fallback is Sonnet 5.5 at effort `low` with two passes, T+2 h and T+48 h, one search
each, which keeps labels near $0.06 per candidate), `web_search_20260209`
with `max_uses` 1, 1 and 2, `max_content_tokens` 8,000 on fetch (fetch allowed, `max_uses` 2), thinking disabled.
Input: market text, the move (from/to/window/start time), the series tag, the time now, and the previous pass's
answer. Output JSON: `explained` bool, `explanation` (one or two sentences), `source_url`, `source_title`,
`published_at`, `timing` before/during/after/unknown relative to the move, `confidence` 0..1. Stored in a new
`labels` table (candidate_id, pass, due_ts, done_ts, status ok/cap_deferred/error, fields above, llm_call_id). A
candidate's **label** is derived: `explained_at_review` (P3's review said explained), `explained_before_move` (no
P3 review, or it found nothing, but a pass found an explaining source published before the move start),
`explained_later` (a pass found an explaining source published after the move start), `never_explained` (all passes
done, none found), `incomplete`. A source with unknown publish time counts as `explained_later` with `timing`
`unknown` kept on the row, so the analysis can split it out. The tile and the analysis command report explained-later rates by policy outcome and by series tag.

Passes run from a scheduler task (every minute, oldest due first). A pass blocked by the cap is marked
`cap_deferred` and retried after the UTC day turns; after 7 days overdue it is marked `expired` (never silently
dropped). Labelling continues through `settlement_only` until every candidate's T+48 h pass is done.

### 8.3 What goes

Phrase generation, Bing query building, the page fetcher, metadata dating, Wayback, the per-article Haiku verdict,
the quote check and the EXPLAINED pre-branch are removed from the pipeline (code may stay behind a flag only if the
builder finds that cheaper than deleting; the tests for removed paths go). Bing News RSS stays as one request per
candidate on the market title (proposal), stored in `searches` for the record, not read by any model.

## 9. Spend (owner: $5/day, $100/run)

Expected at 20 candidates/day with ~8 passing R4: P0 bars-only reviews 20 × $0.01, P2/P3 bars-only (shared with
P0) $0, P3 search reviews 8 × ~$0.13, labels 20 × ~$0.05 (searches dominate), total ≈ $2.3/day ≈ $70/run, leaving
headroom for 30-candidate days. The governor applies the caps to the sum of token and search costs and refuses a
call that would pass either. **Priority under pressure (author's call):** spend is one pool, and the caps are hard.
P1 spends nothing and is never blocked: a candidate always flows through all four policies, and a policy whose LLM
call the governor refuses records `cap_skipped` **for itself**, not for the candidate (this replaces run 1's
candidate-level `cap_skipped`). When the day's spend reaches 80 % of the daily cap, or the run's spend 80 % of the
run cap, new P3 search reviews stop (P3 `cap_skipped`), while P0/P2 bars-only reviews (≈ 1 c) and labelling passes
(≈ 5 c) continue to 100 %. At 100 % every LLM call stops; label passes become `cap_deferred` and retry after the
UTC day turns (daily cap) or never (run cap: marked `expired` with reason `run_cap`). The 20 % held back from P3
(≈ $20 of the run) covers bars-only reviews and labels for the days after day 30 at the expected rate; at 30
candidates every day the run cap can bind before the last labels, which the `expired` rows make visible rather than
hide. Spend, search count and both caps are on the tile.

## 10. Paper trading, settlement, verdict

Fills and sizing per policy as in §7. Settlement is shared: one Kalshi read per open ticker settles every policy's
trade on it. Voids as now. Verdict per policy, same rule, provisional until that policy's last trade settles. Run
window: `start --confirm` sets a fresh 30-day window; new candidates stop at day 30; settlement-only until the last
trade settles (universe still closes within 14 days, so about day 44); labelling runs until its last pass.

## 11. Logging and storage

New data directory `~/informed-pit2-data` (proposal) with the same layout. Schema changes: `paper_trades.policy`,
`policy_decisions` (candidate_id, policy, decision, reason, limit_c, size, detail_json, ts), `labels`,
`sonnet_reviews.kind` + `probability` + `sources_json` + `searches_used`, `llm_calls.search_count`,
`candidates.series_tag`, features in `scores.parts_json`. Migration runs at start on an empty database only; the
binary refuses to start on a run-1 database (different schema version in `kv`).

**Backup (proposal):** nightly at 05:30 UTC the service writes a consistent copy of `pit.db` (SQLite online backup)
to `$PIT_DATA/backups/pit-YYYY-MM-DD.db`, keeping 7; `informed-pit backup` runs one by hand.

**Analysis (proposal):** `informed-pit analysis` prints the run-1 document's tables from the live database (funnel,
per-policy P&L and verdict, counterfactual at candidate mid using Kalshi results, cuts by price band / series tag /
direction / print size, label rates), replacing the ad hoc scripts in `scripts/analysis/`.

## 12. Wall tile 15

Claimed with the `/grafana-wall` skill (slot 15 is free; slot 17 is released when run 1 is retired). `status.json`
gains `policies[]` (per policy: settled, open, pnl_c, verdict, ci) and `labels` (explained_at_review,
explained_later, never_explained, incomplete). Charts (proposal): cumulative P&L after fees per policy (four lines);
daily funnel (candidates → passed R4 → P3 buys); explained-later rate by policy outcome; spend run/cap with searches.
Top bar: phase, day N of 30, lights (watcher, scorer, search, labeller, settlement), current task.

## 13. Retiring run 1 and starting run 2

1. `systemctl --user stop informed-pit`; record run 1's final state (`verdict`, `status`) into
   `docs/analysis/` as a closing note; move `~/informed-pit-data` to `~/archive/informed-pit-run1-RETIRED-<date>/`
   (keep everything; read-only). Release tile 17 with the skill. Run 1's 7 open trades are left unsettled in the
   archive; the analysis doc already scores them at mark.
2. Deploy version 2 (`deploy/install.sh`, new env: `PIT_DATA=~/informed-pit2-data`, `PIT_DAILY_USD_CAP=5`,
   `PIT_RUN_USD_CAP=100`), warm up 24 h so scores can fire, `llm-smoke` extended to one search call and one label
   call, then `start --confirm`.
3. Claim tile 15, verify the four ledgers on it, record the pre-registered keep rule in `kv` and in the run log.

## 14. Left to the builder

- Crates: none new expected (server tools are request JSON over the existing client); rusqlite online backup API.
- Whether `output_config.format` is accepted together with server tools on Sonnet 5.5; if not, JSON-only final
  text with the existing one-retry validation.
- Exact prompt wording for the search review and the label passes; the base-rate table's exact text.
- Migration code, the `kv` schema-version key, and the refusal message on a run-1 database.
- Steady-state test extended to four policies and the labeller (bounded calls and searches when the same move
  repeats for days).
- Tile chart layout within the skill's template.
