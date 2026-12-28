# Informed-PIT

Paper-trading Kalshi bot (no orders, no Kalshi auth), version 3. It detects surprise one-sided price moves on
Kalshi markets and runs **three paper policies side by side** on the same stream of candidates under one
pre-filter (R5), each with its own ledger and verdict: Q0 the rules alone, Q1 a Haiku research dossier plus a
Sonnet decision, Q2 the same dossier plus a Haiku decision. Every buy is filled two ways in parallel, as a
resting (maker) order replayed from the trade tape and as a taker walk of the live book, and the verdict is on
the maker fills. Every candidate that passes R5 is re-checked once, 48 hours after the move, for a public
explanation ("unexplained at minute 6, explained later" is the insider signature). One tokio binary,
`informed-pit`.

Design: `docs/superpowers/specs/2026-12-28-informed-pit-3-design.md` (version 3; the run-2 design
`2026-12-04-informed-pit-2-design.md` governs what it does not change, the run-1 design what neither changes).
Build plan: `docs/superpowers/plans/`. Evidence behind v3: `docs/analysis/2026-12-28-run2-day23-handoff.md`
and the run-2 closing note (see Run history).

Build and test on mini-mac (no local Rust toolchain on ermac): `bash scripts/remote-cargo.sh test`
(also `clippy --all-targets -- -D warnings`); format with `bash scripts/remote-fmt.sh`. One ssh session at a time.

## Runbook (read this when the tile is red)

Quick finds: **stop it** = `informed-pit pause` or `touch ~/informed-pit3-data/PAUSE` (see Commands) · **spend and caps** =
Caps · **backups** = `$PIT_DATA/backups/`, Data layout · **a trade that will not settle** = Manual void.

### Commands

| Command | What it does |
|---|---|
| `informed-pit run` | The service (systemd runs it): universe refresh at start and daily at 06:00 UTC (database backup right before it), watcher + scorer every minute, the maker pass every minute (pending resting orders against the prints just stored), investigator (three policies), labeller, settlement every 10 min, `status.json` every minute. `--rules <file>` picks the universe rules (default `config/universe.toml`, also found next to the repo the binary was built in). |
| `informed-pit start --confirm` | Starts the 30-day run now (stores `run_start_ts` / `run_end_ts` in the database). Refuses if a run was already started. Before this the service only watches and scores (warm-up). |
| `informed-pit pause` / `resume` | **Kill switch**: no new investigations and no label passes (watching, scoring, the maker pass and settlement continue). Sets a flag in the database and creates/removes the file `~/informed-pit3-data/PAUSE`; either one pauses. `touch ~/informed-pit3-data/PAUSE` works without the binary (or run `informed-pit pause`). |
| `informed-pit status` | Prints the status JSON (same as `$PIT_DATA/status.json`, built fresh): phase, day, spend and caps, funnel, per-policy maker and taker ledgers and verdicts, dossier counts, label counts, lights. |
| `informed-pit report <candidate_id> [--json]` | The whole trail of one candidate: members, the three policies' decisions, the dossier (sources and catalyst parsed), both LLM decisions (`decisions_llm`), the maker orders, the labelling pass and the derived label, LLM calls (metering), paper trades, settlements, events, errors. |
| `informed-pit verdict` | Six verdicts as one JSON object, `{"Q0": {"maker": {...}, "taker": {...}}, "Q1": ..., "Q2": ...}`: KEEP / SHUT OFF / NOT ENOUGH TRADES on the settled paper trades of that policy and fill kind, with the 95 % event-clustered range; provisional until the run is `finished`. The run's verdict is the maker one; the taker one is shown beside it. |
| `informed-pit analysis [--json] [--no-fetch]` | Run-level tables from `pit.db`: funnel (R5, dossiers, buys per policy, maker fills and unfilled, taker refusals), per-policy P&L and verdict by fill kind, what buying every candidate would have made, cuts by price band / series tag / direction / print size, dossier cross-tabs (catalyst, public expectation, already explained), Q1-Q2 agreement, the paired selection value of each LLM policy against Q0 on the same candidates, maker fill rate by price band and time to fill, label rates. Asks Kalshi for missing market results (cached once final); `--no-fetch` reads the cache only. |
| `informed-pit backup` | Copies the database to `$PIT_DATA/backups/pit-YYYY-MM-DD.db` and prints the path (the service does this daily at 06:00 UTC; the 7 newest copies are kept). |
| `informed-pit universe [--dry-run]` | Builds the market universe once (dry run: prints what would be kept, touches no data). |
| `informed-pit llm-smoke` | Three live calls, about 1 cent, counted against the caps: a tiny Haiku JSON call, a tiny Sonnet 5.6 JSON call, then one Haiku call with one web search. Prints model served, tokens, searches billed, cost and latency per call, and the total searches billed (expected 1). Needs `ANTHROPIC_API_KEY`; run it before `start --confirm`. |
| `informed-pit dossier-smoke <ticker> [--rules <file>]` | One live Haiku dossier (real prompt, tools and limits) of a live market with a synthetic 10 c / 5 min move, series tag from the rules; no `dossiers` row. Prints the dossier JSON, searches billed, tokens, cost and request count. About 5 cents, counted against the caps. |
| `informed-pit decide-smoke <ticker>` | The dossier as above, then the decision call on Sonnet 5.6 and on Haiku 5.5 (roles `smoke`); prints both replies and the total cost. About 7 cents, counted against the caps. Run it before `start --confirm`. |
| `informed-pit news-smoke <query>` | One live Bing News RSS search (no key): hit count and the newest and oldest hit age. |

The smokes write only `llm_calls` rows.

### Lifecycle

`not_started` (watch and score only; scores need 24 h of minute history) → `start --confirm` → `active` for 30 days
(candidates, dossiers, decisions, paper buys, label passes) → `settlement_only` (watcher, scorer and investigator
off) until the last paper trade has settled, the last pending maker order has resolved **and** the last label pass
has run → `finished`. A maker order placed in the last hours of the run sees no new prints once the watcher stops
and expires unfilled 4 h later. Voided settlements (market resolved neither yes nor no) are counted separately and
left out of every verdict. The universe only holds markets closing within 14 days, so settlement-only lasts to
about day 44.

### Policies

All three run on every candidate, in order Q0, Q1, Q2, each writing its decision (`policy_decisions`) and, on a
buy, a maker order plus a taker `paper_trades` row with its `policy`. They never see each other's ledgers, and Q1
and Q2 never see each other's answers. The rules are fixed before the run starts and are not changed during it.

| | Q0 rules | Q1 dossier + Sonnet | Q2 dossier + Haiku |
|---|---|---|---|
| Pre-filter | R5 | R5 | R5 |
| Research | none | one Haiku 5.5 dossier (web search + fetch), shared with Q2 | the same dossier |
| Decision | buy when R5 passes | Sonnet 5.6 (effort `medium`, no tools, schema output) | Haiku 5.5, same prompt, no tools |
| Buy when | R5 passes | Sonnet says buy and p ≥ maker limit + 0.03 | Haiku says buy and p ≥ maker limit + 0.03 |
| Fills | maker order + taker book walk | same | same |
| Per event | ≤ 2 maker positions, ≤ 2 taker trades | same | same |

- **R5 pre-filter** (`policy::prefilter`, checked by every policy on the live best market at its decision time;
  the first failing check is the reason): side price (YES mid for a YES move, 100 − YES mid for a NO move) between
  25 and 60 c inclusive (`side_price`); market closes at least 24 h after now (`closes_too_soon`); series tag is
  not `tracker` (`tracker`; `data_feed` is allowed); largest single print under 1,000 contracts (`big_print`).
  When R5 fails, Q1 and Q2 record `no_buy / prefilter:<why>` with no model call (unless the candidate is in the
  shadow sample, see Configuration). About 30 % of candidates pass (run 2: 155 of 514), about 8 a day.
- **Dossier** (`dossier::build`, one per R5 candidate): Haiku 5.5 with `web_search` (5 uses) and `web_fetch`
  (3 uses, 8,000 content tokens), 300 s per request, deadline 20 min after the candidate was created. It gets the
  markets, the move, the order flow, the series tag, the minute bars and the base-rate cards (run 1's note,
  run 2's note and the candidate's own cell of run 2's price band x tag x time-to-close table, `RUN2_CARD`), and
  answers four questions as JSON: `already_explained`, `catalyst_before_close` (with `catalyst`),
  `public_expectation` (`favours_move` / `against_move` / `silent`), `market_type`, plus `summary` and sources
  with publish time and timing (recomputed by code, the model's word kept beside it). Stored in `dossiers`.
  About 5 c. Under search pressure (Caps) no dossier is built and Q1/Q2 record `cap_skipped:search_pressure`; a
  governor refusal is `cap_skipped:<scope>`, a dossier past the deadline `stale`, any other failure
  `dossier_error`.
- **Decision** (`decide::run`): the same investigation document minus the bars, plus the dossier JSON and the buy
  threshold line; `output_config.format` with a JSON schema, no tools, 120 s. Reply
  `{decision, probability, catalyst_used, reason}` into `decisions_llm`. The policy buys when `decision = buy`
  and `probability ≥ maker limit / 100 + 0.03` (`PROB_MARGIN`); else `no_buy / llm_no_buy` or `probability`. A
  reply whose probability is outside 0..1 or whose decision is not `buy` / `no_buy` is `bad_output` with the raw
  reply kept. A failed call is `review_error` for that policy only (a reply that is still not JSON after the
  client's one retry counts as failed: no `decisions_llm` row, the reply in `llm_calls.response_json` with
  status `bad_json`); a call past the candidate's deadline is `stale`.
- **Two shadow fills per buy** (`investigate::open_fills`), on the live side mid at decision time, size =
  fixed risk ($15: contracts = floor(1500 / side mid in cents), fewer than 5 is `size_too_small`, no trade):
  - **Maker** (`maker.rs`): a `maker_orders` row at `limit_c = ceil(side mid) + 2`, status `pending`, expiring
    4 h after placement. Every minute the maker pass reads the new prints on that ticker (tape cursor
    `trades.id`, so a print stored late still counts; prints before placement never do): a print whose side
    price (`yes_price_c` for a YES order, `100 − yes_price_c` for NO) is at or under the limit fills up to its
    `count` contracts at **our limit price**. `filled ≥ size` → `filled` and a `paper_trades` row with
    `fill_kind = 'maker'`, `avg_price_c = limit_c`, `opened_ts` = the filling print's time. At expiry with
    5 ≤ filled < size → `partial` and a trade for `filled`; fewer → `unfilled` (reason `expired`); a market that
    closes first → `unfilled` (reason `closed`). Fee = `maker_fee_cents`: 0 unless the series is in
    `PIT_MAKER_FEE_SERIES`, then `ceil(0.0175 × n × p × (1 − p))`; nothing for an unfilled order. Every
    transition is a `maker_order` event and a JSONL line; `UNIQUE(candidate_id, policy)` so a retry never places
    a second order.
  - **Taker** (`paper.rs`, v2's limit fill): walk the live book through levels at or under
    `ceil(side mid) + 3`, fee `ceil(0.07 × n × p × (1 − p))` cents. A refusal (`no_liquidity`,
    `size_too_small`, `book_unavailable`, `closes_too_soon` under 10 min, `event_exposure`) keeps the book detail;
    the policy row stays a `buy` with `reason = taker_refused:<why>` and no `trade_id`, and the maker order
    still rests.
  - **Exposure**: at most 2 maker positions (open maker trades plus pending orders) per event per policy; a
    maker refusal is `no_buy / paper_event_exposure` and the taker is not attempted. The taker shadow counts its
    own open trades the same way. The row's `limit_c` is the maker limit; `detail_json` carries `limit_taker_c`,
    `maker_order_id` and `size`.
- **Staleness**: a policy whose decision comes more than 20 min after the candidate was created (or after the mid
  is back past the move's start price) records `no_buy / stale` for itself only; Q1 and Q2 take a fresh market
  snapshot after the dossier.
- **Success rule**: a policy is kept if its settled **maker** paper P&L after fees is positive with at least 30
  settled maker trades; voids excluded. The taker verdict is computed the same way and reported beside it.

### Caps

Hard caps on the sum of token and search costs (each search is billed $0.01): **$1.50 per UTC day and $48 per
run** (`PIT_DAILY_USD_CAP`, `PIT_RUN_USD_CAP`; $50 of credits), plus 30 candidates per day. The governor reserves
before every call and refuses one that would pass either cap; the refusal is recorded **for the policy**, not the
candidate: `cap_skipped:<scope>` (`day` or `run`). Q0 spends nothing and is never blocked. In-flight reservations
are tracked per task (the investigator and the labeller each hold their own), so two calls starting in the same
second can together pass a cap by at most one call's estimate (about 6 cents).

**80 % search-pressure rule**: when today's spend reaches 80 % of the daily cap, or the run's spend 80 % of the run
cap, no new dossier starts (Q1 and Q2 record `cap_skipped:search_pressure`). Decision calls on a dossier already
built (about 1 c Sonnet, well under 1 c Haiku) and label passes (about 2 c) continue to 100 %. At 100 % every LLM
call stops. Expected spend at 8 R5 candidates a day: about $0.65 (dossiers $0.40, decisions $0.09, labels $0.16).

`status.json` and `informed-pit status` show spend, searches and both caps (`spend.*`, `cap_hit`, `search_allowed`).

### Labelling

One Haiku pass with web search (allowance 3; only searches that succeed are billed) at **48 h after the move
started**, for every candidate that passed R5 on Q0's view (and every sampled one); a candidate that failed R5
gets no pass. The pass records whether a public explanation exists by then (source URL, title, publish time,
timing before / during / after / unknown, confidence). Labelling continues through `settlement_only`. A pass
blocked by the daily cap is `cap_deferred` and retried after the UTC day turns; a pass more than 7 days overdue,
or any pass once the run cap is hit, is `expired` (with a reason). Nothing is dropped silently: every status
change is a `label_pass` event.

A candidate's **label** is derived from the dossier and the pass:

| Label | Meaning |
|---|---|
| `explained_at_review` | the dossier said `already_explained` and named an explaining source with a URL |
| `explained_before_move` | the pass found an explaining source published before the move started |
| `explained_later` | the pass found an explaining source published after the move started (or with unknown time, kept as `timing = unknown`) |
| `never_explained` | the pass answered and found nothing |
| `incomplete` | the pass is missing (not scheduled, pending, deferred, failed, expired) and nothing explains the move |

### Manual void (a trade whose market never returns a result)

**A trade whose market never returns a result keeps the service in `settlement_only`.** Settlement retries every
10 minutes, forever, and the phase cannot reach `finished` (nor a verdict stop being provisional) while any paper
trade is open. (A pending maker order cannot hold it: it expires by itself 4 h after placement.) To find such
trades: `informed-pit status` (`trades.open`) and

```sh
sqlite3 "$PIT_DATA/pit.db" "SELECT id, policy, fill_kind, candidate_id, ticker, side, close_ts, datetime(close_ts,'unixepoch')
  FROM paper_trades WHERE status = 'open' ORDER BY close_ts"
```

then look at the market (`curl -s https://api.elections.kalshi.com/trade-api/v2/markets/<ticker>`: `status`,
`result`) and at the settlement errors (`SELECT * FROM errors WHERE source = 'settlement' ORDER BY ts DESC`).
One market can hold open trades for several policies and both fill kinds; each trade (`id`) is voided on its
own. If Kalshi has finalised the market but `result` stays empty, or the market is gone, settle the trade by hand
as a void (cost refunded, left out of the verdicts, same as the code does), with the service stopped:

```sh
systemctl --user stop informed-pit
sqlite3 "$PIT_DATA/pit.db" "BEGIN;
  INSERT INTO settlements (trade_id, result, payout_c, pnl_c, settled_ts)
    SELECT id, 'manual_void', cost_c, 0, strftime('%s','now') FROM paper_trades WHERE id = <trade_id> AND status = 'open';
  UPDATE paper_trades SET status = 'settled' WHERE id = <trade_id>;
  INSERT INTO events (ts, kind, candidate_id, payload)
    SELECT strftime('%s','now'), 'manual_settlement', candidate_id,
      json_object('trade_id', <trade_id>, 'policy', policy, 'fill_kind', fill_kind, 'why', '<reason>')
    FROM paper_trades WHERE id = <trade_id>;
COMMIT;"
systemctl --user start informed-pit
```

If the market did resolve yes or no, use that `result` with `payout_c = contracts * 100` when it equals the trade's
`side` (else 0) and `pnl_c = payout_c - cost_c - fee_c`.

### Configuration

Environment (the systemd unit loads `~/.config/informed-pit/env`, mode 600, never in git; `deploy/install.sh`
writes the template):

| Variable | Default | |
|---|---|---|
| `ANTHROPIC_API_KEY` | none | required for dossiers, decisions and labels |
| `PIT_DATA` | `~/informed-pit3-data` | data directory (the run-1 and run-2 archives are different directories and are never opened by default; the binary refuses them, see Deploy) |
| `PIT_SCORE_THRESHOLD` | 80 | candidate score threshold |
| `PIT_DAILY_USD_CAP` | 1.50 | USD per UTC day, searches included |
| `PIT_RUN_USD_CAP` | 48 | USD per run, searches included |
| `PIT_MAX_CANDIDATES_PER_DAY` | 30 | |
| `PIT_MAKER_FEE_SERIES` | empty | comma-separated series tickers (case-insensitive) on which Kalshi charges a maker fee; resting orders on every other series are free |
| `PIT_SAMPLE_NON_R5` | 0 (off) | share (0..1) of candidates that **fail** R5 on which the dossier, both decisions and the label pass still run as shadows, chosen by a fixed hash of the candidate id. Those policies never buy on a failed R5: the row stays `no_buy / prefilter:<why>` with `sampled = 1`, the probability and `detail_json.shadow_decision` (`shadow_buy` / `shadow_no_buy`); the model's answer is in `decisions_llm` as usual. The owner may switch it on (0.25) from day 7 if spend tracks the estimate |

Universe rules: `config/universe.toml` (categories, deny prefixes, `max_markets`, close window, and `[series_tags]`:
`tracker` series are rejected by the R5 pre-filter, so every policy skips them; `data_feed` series are allowed and
tagged for the analysis and the dossier's base-rate card; everything else is `news`). Edit and restart (or wait
for the 06:00 UTC refresh); no rebuild needed.

### Data layout (`$PIT_DATA`)

| Path | What |
|---|---|
| `pit.db` | SQLite (WAL), schema v17, `kv('schema_generation') = 3`: markets, minute snapshots and trades (60-day retention), scores, candidates and their trail, `policy_decisions` (one row per policy and candidate; `limit_c` is the maker limit, `probability`, `sampled`, `llm_decision_id`), `dossiers` (one per candidate: the four answers, `catalyst_json`, `sources_json`, `summary`, `searches_used`, `raw_path`, `sampled`), `decisions_llm` (one per candidate and LLM policy: `decision` incl. `bad_output`, `probability`, `catalyst_used`, `reason`, `raw_path`), `maker_orders` (status `pending` / `filled` / `partial` / `unfilled`, `reason`, `filled`, `last_trade_id`, `trade_id`), `labels`, LLM calls (metering), paper trades (per policy, `fill_kind` maker or taker, `maker_order_id`), settlements, errors, events, `kv` (run window, pause flag, heartbeats). `sonnet_reviews` remains from v2 but is never written. |
| `logs/YYYY-MM-DD.jsonl` | One JSON line per event or error (UTC dates). Deleted after 45 days by the daily prune. |
| `raw/YYYY-MM-DD/` | Gzipped raw HTTP bodies: `<uuid>-dossier-<candidate_id>.gz` (the dossier reply), `<uuid>-decision-<candidate_id>-Q1.gz` / `-Q2.gz` (the decision replies), order books, RSS. The watcher's every-minute Kalshi reads are not stored. The daily prune deletes files older than 7 days unless a row in `searches`, `articles`, `wayback_checks`, `paper_trades` (`book_raw_path`) or a `policy_decisions` book detail points at them; the dossier and decision files are **not** on that list, so after 7 days only the parsed rows in `dossiers` and `decisions_llm` (and `llm_calls.response_json`) remain. |
| `backups/pit-YYYY-MM-DD.db` | Daily consistent copy of `pit.db` (SQLite online backup), the 7 newest kept. Restore: stop the service, copy one over `pit.db`, start it. |
| `status.json` | Wall tile 15 feed, rewritten atomically every minute. |
| `PAUSE` | Present = paused. |

`status.json` keeps every v2 key except `p3_buys` and adds: `verdict` (Q0 maker) and `verdicts` (`Q0..Q2` maker);
`policies[]` = `{policy, pending_orders, maker: {settled, open, voids, pnl_c, verdict}, taker: {same}}`;
`funnel` = `{math_pit, prefilter_passed (= r5_passed), r5_passed, dossiers, buys: {Q0, Q1, Q2}, maker_fills,
maker_unfilled, taker_refused}`; `dossier` = `{already_explained, catalyst_before_close, clean, q1_q2_agreement}`;
`series.days[]` adds `r5_passed, dossiers, maker_fills, maker_unfilled, taker_refused, buys_by_policy,
agreement_cum`, with `pnl_cum_c_by_policy` maker-only and `pnl_cum_c` / `win_rate_cum` / `ci_*` Q0 maker; `lights`
(`watcher, scorer, rss, haiku, sonnet, search, labeller, settlement`; `haiku` now covers the dossier, Q2 and the
labels), `spend` and `labels` (`passes_pending`, `passes_deferred`) as in v2. `q1_q2_agreement` (and the
agreement table of `informed-pit analysis`) compares the two policies' **final** `buy` / `no_buy` calls, after
the probability margin, staleness and exposure checks, on candidates where both reached a model decision; the
models' raw answers are in `decisions_llm` for a raw comparison.

### Wall tile 15

Slot 15 on the Grafana wall (claimed with the `/grafana-wall` skill from the hook folder
`C:\Users\there\informed-pit3-wall\.grafana-wall\` on ermac, slug `informed-pit`, name `Informed-PIT 3`, branch
chip `deploy`) reads `~/informed-pit3-data/status.json` over one ssh call: chips Funnel `math > R5`, Buys
`Q0/Q1/Q2`, Fill % (maker fills over resolved orders), Spend/$48; the lights above; four charts from
`series.days`: cumulative maker P&L per policy, daily R5 passes vs maker fills vs unfilled, spend per day against
the $1.50 cap, dossier outcomes per day (explained / catalyst / clean) with the Q1-Q2 agreement. Red lights: look
at `informed-pit status` first, then `journalctl --user -u informed-pit` and the newest `logs/*.jsonl`.

### Deploy

mini-mac: bare repo `~/Informed-PIT.git`, checkout `~/Informed-PIT` on branch `deploy`. From the checkout run
`bash deploy/install.sh`: it builds the release binary, installs the systemd user unit `informed-pit.service`
(`PIT_DATA=%h/informed-pit3-data`), creates `~/informed-pit3-data` and `~/.config/informed-pit/env` (mode 600)
with `PIT_DATA`, `PIT_DAILY_USD_CAP=1.50`, `PIT_RUN_USD_CAP=48` and an empty `ANTHROPIC_API_KEY=` if it does
not exist yet (fill the key in separately; never commit that file), and enables and restarts the service.

**If `~/.config/informed-pit/env` already exists (it does on mini-mac from run 2), the script leaves it alone, and
systemd's `EnvironmentFile=` overrides the unit, so a stale value there beats the new defaults.** Edit it by a
copied script before the first start (the local hook blocks inline references to the file) so it contains
exactly `ANTHROPIC_API_KEY=...`, `PIT_DATA=/home/<user>/informed-pit3-data` (absolute path; systemd does not
expand `$HOME`), `PIT_DAILY_USD_CAP=1.50` and `PIT_RUN_USD_CAP=48` (optionally `PIT_MAKER_FEE_SERIES` and
`PIT_SAMPLE_NON_R5`), with no NewsAPI line and mode 600. Then `systemctl --user daemon-reload` and
`systemctl --user restart informed-pit`. The script prints the current `PIT_DATA` and caps from an existing file
(never the key) and exits non-zero, without restarting the service, if `PIT_DATA` still ends with
`informed-pit-data` (run 1) or `informed-pit2-data` (run 2).

**Generation guard.** The binary refuses to open a run-1 (schema under v14) or run-2 (v14 to v16) database that
holds candidates: `db::open` fails with `refusing to migrate a run-2 database (schema v16) to schema generation
3: it holds candidates; archive it and start a fresh data dir`. An empty older database migrates to v17 and gets
`schema_generation = 3`. Check after the first start:
`sqlite3 ~/informed-pit3-data/pit.db "select value from kv where key='schema_generation'"` → `3`.

The service warms up for 24 h, then `informed-pit llm-smoke`, `informed-pit dossier-smoke <live ticker>` and
`informed-pit decide-smoke <live ticker>` must pass (credits topped up to $50 first), then
`informed-pit start --confirm` by hand or by a transient user timer at the next 00:30 UTC. Logs:
`journalctl --user -u informed-pit` and `$PIT_DATA/logs/`.

## Run history

| Run | Window | What it was | Outcome |
|---|---|---|---|
| 1 | 2026-11-19 → retired 2026-12-04 (day 16) | one policy: news search + Sonnet review, book walk fill | SHUT OFF (37 settled, -4.8 c/contract); the news leg never worked. Data read-only in `~/archive/informed-pit-run1-RETIRED-2026-12-04/` on mini-mac; `docs/analysis/2026-12-04-run1-closing-note.md` and `2026-12-04-run1-day15-analysis.md`. |
| 2 | 2026-12-06 → retired 2026-12-28 (day 23) | four policies P0..P3 (run-1 control, R4 rules, Sonnet bars, Sonnet search), taker fills, three label passes | P0 and P1 SHUT OFF (-7 to -8 c/contract), P2/P3 too few trades; credits ran out 2026-12-20. Established that the loss sits in sides at 70 c and up and in `tracker` markets, that cheap non-tracker moves with a day or more to close were worth a few cents at mid, that resting orders fill 60-75 % of the time, and that Sonnet's own web research was the cost. Data read-only in `~/archive/informed-pit-run2-RETIRED-2026-12-28/` on mini-mac (`data/`, `final-analysis-2026-12-28.txt`, `final-status.json`); `docs/analysis/2026-12-28-run2-closing-note.md` and `2026-12-28-run2-day23-handoff.md`. |
| 3 | live design (this README) | three policies Q0/Q1/Q2 under R5, Haiku dossier shared by Sonnet 5.6 and Haiku 5.5 decisions, maker and taker shadow fills, one label pass at 48 h, caps $1.50/$48 | the pre-registered test of run 2's finding: rules-only buys under R5 filled as a resting order, after fees; whether an LLM adds anything when a cheap dossier does the research; whether Haiku decides like Sonnet from the same dossier. |
