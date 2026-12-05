# Informed-PIT

Paper-trading Kalshi bot (no orders, no Kalshi auth), version 2. It detects surprise one-sided price moves on
Kalshi markets and runs **four paper policies side by side** on the same stream of candidates, each with its own
ledger and verdict, to find out whether the rules, Sonnet, and Sonnet's web search each earn their keep. Every
candidate is also re-checked at 2, 12 and 48 hours for a public explanation ("unexplained at minute 6, explained
later" is the insider signature). One tokio binary, `informed-pit`.

Design: `docs/superpowers/specs/2026-12-04-informed-pit-2-design.md` (version 2; it supersedes
`2026-11-18-informed-pit-design.md` where they differ). Build plan: `docs/superpowers/plans/`. Run 1's evidence:
`docs/analysis/2026-12-04-run1-day15-analysis.md`.

Build and test on mini-mac (no local Rust toolchain on ermac): `bash scripts/remote-cargo.sh test`
(also `clippy --all-targets -- -D warnings`); format with `bash scripts/remote-fmt.sh`.

## Runbook (read this when the tile is red)

Quick finds: **stop it** = `informed-pit pause` or `touch ~/informed-pit2-data/PAUSE` (see Commands) · **spend and caps** =
Caps · **backups** = `$PIT_DATA/backups/`, Data layout · **a trade that will not settle** = Manual void.

### Commands

| Command | What it does |
|---|---|
| `informed-pit run` | The service (systemd runs it): universe refresh at start and daily at 06:00 UTC (database backup right before it), watcher + scorer every minute, investigator (four policies), labeller, settlement every 10 min, `status.json` every minute. `--rules <file>` picks the universe rules (default `config/universe.toml`, also found next to the repo the binary was built in). |
| `informed-pit start --confirm` | Starts the 30-day run now (stores `run_start_ts` / `run_end_ts` in the database). Refuses if a run was already started. Before this the service only watches and scores (warm-up). |
| `informed-pit pause` / `resume` | **Kill switch**: no new investigations and no label passes (watching, scoring and settlement continue). Sets a flag in the database and creates/removes the file `~/informed-pit2-data/PAUSE`; either one pauses. `touch ~/informed-pit2-data/PAUSE` works without the binary (or run `informed-pit pause`). |
| `informed-pit status` | Prints the status JSON (same as `$PIT_DATA/status.json`, built fresh): phase, day, spend and caps, per-policy ledgers and verdicts, label counts, lights. |
| `informed-pit report <candidate_id> [--json]` | The whole trail of one candidate: members, the four policies' decisions, reviews and their sources, labelling passes and the derived label, LLM calls (metering), paper trades, settlements, events, errors. |
| `informed-pit verdict` | One verdict per policy (`P0`..`P3`): KEEP / SHUT OFF / NOT ENOUGH TRADES on the settled paper trades, with the 95 % event-clustered range; provisional until that policy's last trade settles. |
| `informed-pit analysis [--json] [--no-fetch]` | Run-level tables from `pit.db`: funnel, per-policy P&L and verdict, what buying every candidate would have made, cuts by price band / series tag / direction / print size, label rates. Asks Kalshi for missing market results (cached once final); `--no-fetch` reads the cache only. |
| `informed-pit backup` | Copies the database to `$PIT_DATA/backups/pit-YYYY-MM-DD.db` and prints the path (the service does this daily at 06:00 UTC; the 7 newest copies are kept). |
| `informed-pit universe [--dry-run]` | Builds the market universe once (dry run: prints what would be kept, touches no data). |
| `informed-pit llm-smoke` | Four live calls, about 3 cents, counted against the caps: tiny Haiku and Sonnet JSON calls, then one Sonnet call with web search + fetch and one Haiku call with web search. Prints model served, tokens, searches billed, cost and latency per call, and the total searches billed (expected 2). Needs `ANTHROPIC_API_KEY`; run it before `start --confirm`. |
| `informed-pit review-smoke <ticker>` | One live P3 search review (real prompt, tools and limits) of a live market with a synthetic 10 c / 5 min move; no review row. Prints model, tokens, searches billed, cost, latency, text blocks in the final reply, whether the JSON parsed, and decision / probability / explaining sources. Roughly 10-50 cents, counted against the caps; run it before `start --confirm` to size the search limits. |
| `informed-pit news-smoke <query>` | One live Bing News RSS search (no key): hit count and the newest and oldest hit age. |

### Lifecycle

`not_started` (watch and score only; scores need 24 h of minute history) → `start --confirm` → `active` for 30 days
(candidates, reviews, paper buys, label passes) → `settlement_only` (watcher, scorer and investigator off) until the
last paper trade has settled **and** the last label pass has run → `finished`. Voided settlements (market resolved
neither yes nor no) are counted separately and left out of every verdict. The universe only holds markets closing
within 14 days, so settlement-only lasts to about day 44.

### Policies

All four run on every candidate, in order P0..P3, each writing its decision (`policy_decisions`) and, on a buy, a
`paper_trades` row with its `policy`. They never see each other's ledgers. The rules are fixed before the run starts
and are not changed during it.

| | P0 control | P1 rules | P2 rules + Sonnet (bars) | P3 rules + Sonnet (search) |
|---|---|---|---|---|
| Pre-filter | none | R4 | R4 | R4 |
| LLM | Sonnet bars-only review, run-1 prompt verbatim (no articles, effort `medium`) | none | Sonnet bars-only review, v2 prompt (no tools) | Sonnet search review (web search + web fetch) |
| Buy when | Sonnet says buy (run-1 rule) | pre-filter passes | Sonnet buy and p ≥ side price + 5 c | Sonnet buy, no public explanation, and p ≥ side price + 5 c |
| Fill | run-1 book walk to 92 c, 25 contracts | limit fill, fixed risk | limit fill, fixed risk | limit fill, fixed risk |
| Per event | one open trade | ≤ 2 open trades | ≤ 2 open trades | ≤ 2 open trades |

- **R4 pre-filter**: side price (YES mid for a YES move, 100 − YES mid for a NO move, read from the live market at
  the policy's decision time) between 45 and 85 c; market closes at least 12 h after the candidate; series tag is not
  `data_feed`; largest single print in the window under 1,000 contracts.
- **Limit fill**: limit = side mid at decision time + 3 c; the book is walked only through levels at or below the
  limit; nothing offered is `no_liquidity` (no trade).
- **Fixed risk**: $15 target loss, contracts = floor(1500 / side price in cents), capped by what the book offers at or
  under the limit; fewer than 5 contracts is no trade. Fee = `ceil(0.07 × n × p × (1-p))` cents.
- **Probability margin**: Sonnet's `probability` (that the move's side wins) must exceed the limit price in cents / 100
  by 0.05.
- **Staleness**: a policy whose decision comes more than 20 min after the candidate was created (or after the mid is
  back past the move's start price) records `no_buy / stale` for itself only.
- **Success rule (unchanged)**: a policy is kept if its settled paper P&L after fees is positive with at least 30
  settled trades; voids excluded.

### Caps

Hard caps on the sum of token and search costs (each search is billed $0.01): **$5 per UTC day and $100 per run**
(`PIT_DAILY_USD_CAP`, `PIT_RUN_USD_CAP`), plus 30 candidates per day. The governor refuses any call that would pass
either cap, and the refusal is recorded **for the policy**, not the candidate: `cap_skipped:<scope>`. P1 spends
nothing and is never blocked.

**80 % search-pressure rule**: when today's spend reaches 80 % of the daily cap, or the run's spend 80 % of the run
cap, new P3 search reviews stop (`cap_skipped:search_pressure`). P0/P2 bars-only reviews (about 1 c) and label passes
(about 5 c) continue to 100 %. At 100 % every LLM call stops.

`status.json` and `informed-pit status` show spend, searches and both caps (`spend.*`, `cap_hit`, `search_allowed`).

### Labelling passes

Every candidate gets three Haiku passes with web search at 2 h, 12 h and 48 h after the move started (search allowance 2, 2 and 3;
only searches that succeed are billed). Each pass records whether a public explanation exists by then (source URL, title, publish time, timing
before / during / after / unknown, confidence). Labelling continues through `settlement_only`. A pass blocked by the
daily cap is `cap_deferred` and retried after the UTC day turns; a pass more than 7 days overdue, or any pass once
the run cap is hit, is `expired` (with a reason). Nothing is dropped silently: every status change is a `label_pass`
event.

A candidate's **label** is derived from the P3 review and the passes:

| Label | Meaning |
|---|---|
| `explained_at_review` | P3's search review found a public explanation |
| `explained_before_move` | a pass found an explaining source published before the move started |
| `explained_later` | a pass found an explaining source published after the move started (or with unknown time, kept as `timing = unknown`) |
| `never_explained` | all three passes answered and found nothing |
| `incomplete` | passes are missing (pending, deferred, failed, expired) and none explains the move |

### Manual void (a trade whose market never returns a result)

**A trade whose market never returns a result keeps the service in `settlement_only`.** Settlement retries every
10 minutes, forever, and the phase cannot reach `finished` (nor a verdict stop being provisional) while any paper
trade is open. To find such trades: `informed-pit status` (`trades.open`) and

```sh
sqlite3 "$PIT_DATA/pit.db" "SELECT id, policy, candidate_id, ticker, side, close_ts, datetime(close_ts,'unixepoch')
  FROM paper_trades WHERE status = 'open' ORDER BY close_ts"
```

then look at the market (`curl -s https://api.elections.kalshi.com/trade-api/v2/markets/<ticker>`: `status`,
`result`) and at the settlement errors (`SELECT * FROM errors WHERE source = 'settlement' ORDER BY ts DESC`).
One market can hold open trades for several policies; each trade (`id`) is voided on its own. If Kalshi has
finalised the market but `result` stays empty, or the market is gone, settle the trade by hand as a void (cost
refunded, left out of the verdicts, same as the code does), with the service stopped:

```sh
systemctl --user stop informed-pit
sqlite3 "$PIT_DATA/pit.db" "BEGIN;
  INSERT INTO settlements (trade_id, result, payout_c, pnl_c, settled_ts)
    SELECT id, 'manual_void', cost_c, 0, strftime('%s','now') FROM paper_trades WHERE id = <trade_id> AND status = 'open';
  UPDATE paper_trades SET status = 'settled' WHERE id = <trade_id>;
  INSERT INTO events (ts, kind, candidate_id, payload)
    SELECT strftime('%s','now'), 'manual_settlement', candidate_id,
      json_object('trade_id', <trade_id>, 'policy', policy, 'why', '<reason>')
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
| `ANTHROPIC_API_KEY` | none | required for reviews and labels |
| `PIT_DATA` | `~/informed-pit2-data` | data directory (the run-1 archive is a different directory and is never opened by default) |
| `PIT_SCORE_THRESHOLD` | 80 | candidate score threshold |
| `PIT_DAILY_USD_CAP` | 5 | USD per UTC day, searches included |
| `PIT_RUN_USD_CAP` | 100 | USD per run, searches included |
| `PIT_MAX_CANDIDATES_PER_DAY` | 30 | |

Universe rules: `config/universe.toml` (categories, deny prefixes, `max_markets`, close window, and `[series_tags]`:
`data_feed` series are skipped by P1 to P3, `tracker` series stay tradeable but are tagged for the analysis,
everything else is `news`). Edit and restart (or wait for the 06:00 UTC refresh); no rebuild needed.

### Data layout (`$PIT_DATA`)

| Path | What |
|---|---|
| `pit.db` | SQLite (WAL): markets, minute snapshots and trades (60-day retention), scores, candidates and their trail, `policy_decisions`, `sonnet_reviews`, `labels`, LLM calls (metering), paper trades (per policy), settlements, errors, events, `kv` (run window, pause flag, heartbeats). |
| `logs/YYYY-MM-DD.jsonl` | One JSON line per event or error (UTC dates). Deleted after 45 days by the daily prune. |
| `raw/YYYY-MM-DD/` | Gzipped raw HTTP bodies. The watcher's every-minute Kalshi reads are not stored. The daily prune deletes files older than 7 days unless a row in `searches` or `paper_trades` points at them. |
| `backups/pit-YYYY-MM-DD.db` | Daily consistent copy of `pit.db` (SQLite online backup), the 7 newest kept. Restore: stop the service, copy one over `pit.db`, start it. |
| `status.json` | Wall tile 15 feed, rewritten atomically every minute. |
| `PAUSE` | Present = paused. |

### Wall tile 15

Slot 15 on the Grafana wall (claimed with the `/grafana-wall` skill) reads `$PIT_DATA/status.json`: phase and day of
30, lights (watcher, scorer, rss, haiku, sonnet, search, labeller, settlement), the four policies' ledgers and verdicts, label counts,
spend against both caps with searches, and the current task. Red lights: look at `informed-pit status` first, then
`journalctl --user -u informed-pit` and the newest `logs/*.jsonl`.

### Deploy

mini-mac: bare repo `~/Informed-PIT.git`, checkout `~/Informed-PIT` on branch `deploy`. From the checkout run
`bash deploy/install.sh`: it builds the release binary, installs the systemd user unit `informed-pit.service`, creates
`~/.config/informed-pit/env` (mode 600) with `PIT_DATA`, `PIT_DAILY_USD_CAP=5`, `PIT_RUN_USD_CAP=100` and an empty
`ANTHROPIC_API_KEY=` if it does not exist yet (fill the key in separately; never commit that file), and
enables and restarts the service.

**If `~/.config/informed-pit/env` already exists (it does on mini-mac from run 1), the script leaves it alone, and
systemd's `EnvironmentFile=` overrides the unit, so a stale value there beats the new defaults.** Edit it by hand
before the first start so it contains exactly `ANTHROPIC_API_KEY=...`, `PIT_DATA=/home/<user>/informed-pit2-data`
(absolute path; systemd does not expand `$HOME`), `PIT_DAILY_USD_CAP=5` and `PIT_RUN_USD_CAP=100`, with no NewsAPI
line and mode 600. Then `systemctl --user daemon-reload` and `systemctl --user restart informed-pit`. The script
prints the current `PIT_DATA` and caps from an existing file (never the key) and exits non-zero, without restarting
the service, if `PIT_DATA` still ends with `informed-pit-data` (the run-1 directory).

The service warms up for 24 h, then `informed-pit llm-smoke`, then
`informed-pit start --confirm`. Logs: `journalctl --user -u informed-pit` and `$PIT_DATA/logs/`.
