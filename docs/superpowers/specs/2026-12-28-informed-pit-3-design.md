# Informed-PIT 3: design (2026-12-28)

Version 3 of the paper bot. Owner decisions of 2026-12-28 (all four recommended options accepted; see
`2026-12-28-informed-pit-3-brainstorm.md` for the evidence): three decision policies Q0/Q1/Q2, caps $1.50/day and
$48/run on $50 of credits, run 2 retired now, one hindsight label pass at T+48 h on filtered candidates only.
The run-2 design (`2026-12-04-informed-pit-2-design.md`) governs everything this document does not change; the
run-1 design governs what neither changes.

## 1. Intent

Run 2 showed that following an unexplained Kalshi move has no edge at the prices we could get, that the whole
loss sits in expensive sides (70 c and up) and tracker markets, that cheap non-tracker moves with a day or more
to close were worth a few cents at mid in both halves of the run, that resting orders fill 60-75 % of the time
but with adverse selection that eats most of that, and that the only reliable "explained later" news is a
scheduled public catalyst. It also showed where the money went: Sonnet doing its own web research ($0.21 a
review) and three label passes per candidate.

Run 3 is a cheap, pre-registered, out-of-sample test with three questions:

1. Is the run-2 finding real? Rules-only buys under the R5 filter, filled as a resting order, after fees.
   **Caveat stated up front:** run 1's base-rate note found the reverse price-band pattern (under 40 c lost,
   60-85 c won); both runs are small, so the price-band edge may be noise. Run 3 is the test; the free
   counterfactual at mid on every candidate in every band answers the band question whichever way R5 goes.
2. Does an LLM add anything when a cheap Haiku dossier does the research and Sonnet only decides?
3. Does the 20x cheaper model make the same decisions as Sonnet from the same dossier?

Not goals: real orders, insider detection, a fitted scorer (a 13-feature logistic model failed the time-ordered
test on run 2), more than three policies, more than one label pass.

## 2. What changes from version 2 (summary)

| Area | Version 2 | Version 3 |
|---|---|---|
| Prefilter | R4: 45-85 c, >= 12 h, not data_feed, print < 1,000 | **R5: 25-60 c, >= 24 h, not tracker, print < 1,000** |
| Policies | P0 book walk + run-1 Sonnet, P1 rules, P2 bars Sonnet, P3 search Sonnet | **Q0 rules, Q1 dossier -> Sonnet, Q2 dossier -> Haiku** |
| Research | Sonnet searches itself (P3) | **One Haiku 5.5 dossier per R5 candidate, shared by Q1 and Q2** |
| Decision | Sonnet with tools | **Sonnet 5.6 (Q1) and Haiku 5.5 (Q2), no tools, same prompt** |
| Probability margin | 0.05 | **0.03** |
| Fills | one fill rule per policy | **two shadow fills per buy: maker (resting, from the tape) and taker (book walk to mid+3)** |
| Verdict | per policy on its fills | per policy on **maker** fills; taker beside it |
| Labels | 3 Haiku passes (2/12/48 h), every candidate | **1 pass at 48 h, R5 candidates only** |
| Caps | $6/day, $130/run | **$1.50/day, $48/run** |
| Models | Sonnet 5.5, Haiku 5.5 | **Sonnet 5.6**, Haiku 5.5 |
| Schema | generation 2, v16 | **generation 3, v17**; refuses a generation-2 database |
| Data dir | `~/informed-pit2-data` | **`~/informed-pit3-data`** |
| Tile | slot 15, four P&L charts | slot 15, **four charts: P&L by policy, fill funnel, spend, dossier outcomes** |

Unchanged: universe, watcher, scorer, candidate creation and dedup (threshold 80, 30 candidates/day), the Bing RSS
record request, settlement, the status feed shape (fields added, none renamed), backups, prune, the event log,
the CLI shape, the systemd unit, `scripts/remote-cargo.sh`.

## 3. Constraints

- Paper only. Kalshi public endpoints only, <= 2 req/s as now. No auth, no order endpoints.
- **Credits: $50.** `PIT_DAILY_USD_CAP` default **1.50**, `PIT_RUN_USD_CAP` default **48.0**. Search fees count.
  The governor reserves before every call and refuses a call that would pass either cap (as now).
- Models: dossier and labels `claude-haiku-5-5`; Q1 decision `claude-sonnet-5-6` (`Model::Sonnet.id()` changes;
  prices unchanged at $2/$10, cache read $0.10); Q2 decision `claude-haiku-5-5`. Sonnet 5.6: adaptive thinking
  (never `disabled`, never `budget_tokens`), effort set explicitly, never forced `tool_choice`,
  `fallbacks: "default"` with beta `server-side-fallback-2026-07-01` as now. Haiku 5.5: **thinking disabled and no effort key, as in v2** (proved in 1,067 run-2 label calls; allowed on
  Haiku 5.5; cheapest); it has no server-side fallback. Web tools stay `web_search_20260209` / `web_fetch_20260209` (proved
  on Haiku 5.5 in run 2: 1,067 label calls); the builder may try `_20260318` in the smoke and keep it only if it
  works. Haiku's occasional malformed first `web_search` input still counts against `max_uses`, so allowances
  stay one above what a call needs.
- Prompt caching: the dossier and decision system prompts are fixed strings (no timestamps) with one
  `cache_control` breakpoint; volatile content goes in the user message.
- Every decision, fill, refusal, maker order state change, label pass and refused call is a row plus a JSONL
  line. Nothing is silently dropped.
- Secrets never in logs; request bodies stored without headers; no article text in the public repo.
- Prices in integer cents. Taker fee `kalshi::taker_fee_cents` unchanged; **maker fee** is 0 unless the
  series is listed in `PIT_MAKER_FEE_SERIES` (comma-separated series tickers, default empty; Kalshi's maker
  fee is round-up(0.0175 x C x P x (1-P)) on listed series only, free elsewhere, and nothing for an unfilled
  resting order).
- ermac has no Rust: build and test with `bash scripts/remote-cargo.sh ...` on mini-mac. One ssh session at a
  time (parallel sessions dropped the link on 2026-12-28).

## 4. Architecture

Same four cooperative tasks in one `LocalSet` (minute, investigator, labeller, daily), each with its own SQLite
connection. Changes:

- **Investigator** (`investigate::run_one`): per queued candidate: load, live markets, RSS record, R5 on the
  live side mid, then **Q0 decides at once**; if R5 passed and the governor allows, **one Haiku dossier call**
  (`dossier::build`); then **Q1 (Sonnet) and Q2 (Haiku) decision calls** on the dossier, in that order, each on
  a fresh market snapshot; each buy opens the two shadow fills (§7). Staleness per policy as in v2
  (`MAX_ELAPSED_S` 20 min, mid back past the start). When R5 fails, Q1 and Q2 record `no_buy` /
  `prefilter:<why>` with no model call. When the dossier is refused by the governor, Q1/Q2 record
  `cap_skipped:<scope>`; when it fails, `dossier_error`; a decision call that fails, `review_error` for that
  policy only.
- **Minute task**: after the watcher tick (new trades are in the `trades` table) and before settlement,
  `maker::resolve_due` (§7.1) checks every pending maker order against the tape.
- **Labeller**: unchanged loop; `labels::schedule` is now called from the investigator for candidates that
  passed R5 (one pass), not from candidate insert.
- **Daily**: unchanged.

New modules: `src/dossier.rs` (Haiku research call, prompt, schema, storage), `src/decide.rs` (the shared
decision prompt and the Sonnet/Haiku calls), `src/maker.rs` (resting-order simulation). `src/review.rs` loses
`review_v1`, `user_prompt_v1`, `outcome_v1`, `review_v2*`, `BarsV1/BarsV2/Search` and `search_call_opts`
(keep `buy_threshold`, `utc`, `cut_rules`, `investigation_with_note`, `BASE_RATES` renamed `RUN1_BASE_RATES`
and joined by `RUN2_BASE_RATES`, §6.2). `src/policy.rs` is rewritten for three policies.

## 5. Universe, candidates, R5

Universe, scoring, candidates, dedup, series tags (`news`, `tracker`, `data_feed`) unchanged.

**R5 prefilter** (`policy::prefilter`, applied by every policy to the live best market at its decision time;
the first failing check in this order is the reason): side price in **[25, 60]** c inclusive (`side_price`);
market closes **>= 24 h** after now (`closes_too_soon`); series tag **!= `tracker`** (`tracker`); largest single
print **< 1,000** (`big_print`). Constants `R5_MIN_SIDE_C 25.0`, `R5_MAX_SIDE_C 60.0`, `R5_MIN_HOURS_TO_CLOSE 24`,
`R5_MAX_PRINT 1_000`. Expected pass rate about 30 % (run 2: 155 of 514 resolved), about 8 a day.

## 6. Research and decision

### 6.1 The Haiku dossier (`dossier::build`), one per R5 candidate

`claude-haiku-5-5`, tools `web_search` (`max_uses` **5**: 4 wanted plus one for a malformed first call) and
`web_fetch` (`max_uses` **3**, `max_content_tokens` **8,000**), thinking disabled (no effort), `max_tokens` 1,500, timeout
300 s, `pause_turn` resumed up to 3 times, deadline = the candidate's `created_ts + MAX_ELAPSED_S`. Tools rule
out `output_config.format`, so the prompt asks for one JSON object as the last text block and the client parses
the last text block (one retry on bad JSON, as now).

Input (JSON inside `<investigation>` as v2): the markets (title, subtitle, rules cut to 1,500 chars, from/to,
window, current mid), the move (start, end, now, direction, side price), the order-flow features, the series
tag, minute bars from 15 min before the move, and the base-rate cards (§6.2). The system prompt (fixed, cached)
says, in substance: you are a research assistant for a paper-trading experiment; your job is to find public
information, not to decide; write searches in plain words about the subject (the entity, the event, what would
have to happen), not the market title verbatim; open the promising hits; record every source with URL, title and
publish time as best determined; answer four questions; when you find nothing, say so (nothing found is also
what noise looks like); never invent a source.

Output JSON (`dossiers` row; schema validated client-side):

```
{
  "already_explained": bool,            // public info published before or during the move justifies it
  "explaining_sources": [Source],
  "catalyst_before_close": bool,        // a dated public event will settle or move the market before close
  "catalyst": {"what": str, "when_utc": str|null, "source": Source|null} | null,
  "public_expectation": "favours_move" | "against_move" | "silent",
  "expectation_basis": str,             // the poll, consensus, tracker reading or schedule, one or two sentences
  "expectation_sources": [Source],
  "market_type": "data_feed" | "scheduled_decision" | "discretionary_event" | "other",
  "summary": str,                       // <= 120 words, for the decision prompt
  "searches_used": int
}
Source = {"url", "title", "published_at": str|null, "timing": "before"|"during"|"after"|"unknown"}
```

`timing` is recomputed by code from the parsed publish time as in the labels (`computed_timing`), and the
model's value is kept beside it. Cost: ~60k input tokens at $0.10/M + searches at $0.01 + fetch tokens
= about **$0.05**. The governor treats it as a search call (reservation = token estimate + `max_uses` x $0.01)
and the 80 % brake applies to it (§8).

### 6.2 Base-rate cards

Two fixed strings in the prompt, stated as what happened, not as rules: `RUN1_BASE_RATES` (the existing text)
and `RUN2_BASE_RATES` (new, from the brainstorm §1.2-1.5: the price-band table, tracker -6.1 c, Economics
-12.4 c, explained-later moves were pre-catalyst anticipation, the run-1/run-2 disagreement on price bands).
The user message also carries the **card for this candidate**: run 2's win rate and c/contract for its price
band, series tag and time-to-close bucket, looked up from a small const table (`dossier::RUN2_CARD`).

### 6.3 The decision (`decide::call`), Q1 on Sonnet 5.6, Q2 on Haiku 5.5

No tools, `output_config.format` with the schema below; Sonnet at effort **`medium`** (explicit) with adaptive
thinking, Haiku with thinking disabled and no effort key; `max_tokens` 600, timeout 120 s, Sonnet with `fallbacks: "default"`. Input: the same `<investigation>`
document as the dossier minus the bars (markets, move, order flow, tag, the candidate's card) plus the dossier
JSON, plus the buy threshold line (limit price and the probability that clears it, margin 0.03). The system
prompt (fixed, cached) says: you decide whether to paper-buy the move's side at the limit price; estimate the
probability that the move's side resolves in its favour; an already-explained move is not a buy; a scheduled
catalyst the public expectation already points toward is weak evidence, one it does not is stronger; nothing
found is what noise looks like, so weight the order flow, the market type and the base rates; say buy only when
your probability clears the threshold.

Output JSON: `{"decision": "buy"|"no_buy", "probability": 0..1, "catalyst_used": bool, "reason": str}`.
Stored in `decisions_llm` (candidate_id, policy, llm_call_id, decision, probability, catalyst_used, reason,
raw). The policy buys when `decision == "buy"` **and** `probability >= limit/100 + 0.03` (`PROB_MARGIN 0.03`,
same `EPS`); otherwise `no_buy` / `llm_no_buy` or `probability`. A reply with probability outside 0..1 is
`bad_output` with the raw reply kept. Q1 and Q2 never see each other's answers.

## 7. Paper trading: two shadow fills per buy

A buy decision records the live book, then:

**Taker fill** (as v2's limit fill): walk the book through levels at or under `limit_taker = ceil(side mid) + 3`
for `fixed_risk_contracts` (floor(1,500 / side mid), min 5), fee `taker_fee_cents`. Refusals
(`no_liquidity`, `size_too_small`) keep the book detail as in v2 and are recorded on the policy row as
`taker_refused:<why>`; the maker order is still placed.

**Maker fill** (`maker.rs`, new): a `maker_orders` row (candidate_id, policy, ticker, side, limit_c
= `ceil(side mid) + 2`, size = `fixed_risk_contracts`, placed_ts, expires_ts = placed + **4 h**, filled = 0,
status `pending`). Every minute `maker::resolve_due` reads the trades on that ticker since the last check
(`trades.ts > last_checked_ts`, ordered by ts): a print whose side price (`yes_price_c` for a YES order,
`100 - yes_price_c` for NO) is **<= limit_c** fills up to its `count` contracts at **our limit price**
(conservative on price, size capped by the print). When `filled >= size` the order is `filled` and a
`paper_trades` row opens with `fill_kind = 'maker'`, `avg_price_c = limit_c`, fee = maker fee (§3), `opened_ts`
= the filling print's ts. At `expires_ts` with `0 < filled < size`: if `filled >= MIN_CONTRACTS` the order is
`partial` and the trade opens for `filled`; else `unfilled`. With `filled == 0`: `unfilled`. A market that
closes before the order fills: `unfilled` (reason `closed`). Every transition is an `events` row
(`maker_order`) and a JSONL line.

Exposure: at most 2 **maker** positions (open trades plus pending orders) per event per policy; the taker shadow
follows the same count on its own trades. Settlement (`paper::settle_due`) settles both kinds; `verdict` per
policy uses **`fill_kind = 'maker'`** trades; the taker verdict is computed beside it and shown as secondary.

## 8. Spend

Expected per day at 8 R5 candidates: dossiers $0.40, Sonnet decisions $0.08, Haiku decisions $0.01, labels
$0.16, total about **$0.65** ($20 per run). Caps **$1.50/day, $48/run**, one pool, hard. Priority under
pressure: at 80 % of either cap, new dossiers stop (Q1/Q2 record `cap_skipped:search_pressure`); decision
calls for a dossier already built, and label passes, run to 100 %; at 100 % every call stops (labels
`cap_deferred`, retried after the UTC day turns; `expired` under the run cap). Q0 spends nothing and never
blocks. The status feed and tile carry spend, searches and both caps.

Optional, **default off**: `PIT_SAMPLE_NON_R5=0.25` runs the dossier, both decisions and the label on a random
25 % of candidates that fail R5 (seeded by candidate id), recorded with `sampled = 1` so the analysis can measure
the LLM outside the filter. Those policies still do not buy on a failed R5 (the decision is stored as
`shadow_buy` / `shadow_no_buy`). The owner may switch it on from day 7 if spend tracks the estimate.

## 9. Labels

One Haiku pass per R5 candidate (and per sampled candidate) at **move start + 48 h** (`PASS_OFFSETS_S = [48 h]`,
`PASS_SEARCHES = [3]`), scheduled by the investigator when R5 passes. Prompt, parsing, timing computation, retry,
expiry and `cap_deferred` rules unchanged. Derived label per candidate: `explained_at_review` (the dossier's
`already_explained`), `explained_before_move`, `explained_later`, `never_explained`, `incomplete`, as v2.

## 10. Status, analysis, verdict

`status.json` keeps every v2 field (the wall hook reads them) and changes/adds:

- `policies[]`: `Q0`, `Q1`, `Q2`, each with `maker` and `taker` blocks (settled, open, pnl_c, verdict) and
  `pending_orders`; top-level `verdict` = Q0 maker.
- `funnel`: `math_pit`, `r5_passed`, `dossiers`, `buys: {Q0, Q1, Q2}`, `maker_fills`, `maker_unfilled`,
  `taker_refused`.
- `dossier`: counts of `already_explained`, `catalyst_before_close`, `clean`, and `q1_q2_agreement` (share of
  R5 candidates where Q1 and Q2 made the same buy/no_buy call).
- `series.days[]`: adds `r5_passed`, `maker_fills`, `maker_unfilled`, `taker_refused`, `dossiers`,
  `pnl_cum_c_by_policy` (maker), `agreement_cum`.
- `lights`: `watcher, scorer, rss, haiku, sonnet, search, labeller, settlement` (same names as v2 so the tile
  hook keeps working; `haiku` now means dossier + Q2 + labels).
- `spend`: as v2 with the new caps.

`analysis`: three policies x two fill kinds; the counterfactual at mid on every resolved candidate by price
band, tag, time-to-close, direction, print size (as v2); **new cross-tabs**: dossier `catalyst_before_close` x
outcome, `public_expectation` x outcome, `already_explained` x outcome, Q1 vs Q2 agreement and the paired
selection value (c/contract of a policy's buys minus Q0's on the same candidates), maker fill rate by price band
and by time-to-fill, label x outcome. `report <id>` prints the dossier and both decisions. `verdict` prints
Q0/Q1/Q2 maker (primary) and taker (secondary); gate `MIN_SETTLED 30` unchanged.

CLI additions: `dossier-smoke <ticker>` (one real dossier, ~5 c, prints the JSON and cost), `decide-smoke
<ticker>` (dossier + both decisions, ~7 c). `llm-smoke` checks Haiku and Sonnet 5.6 reachability (~1 c).

## 11. Schema v17, generation 3

`SCHEMA_V17` on top of v16: `dossiers` (id, candidate_id UNIQUE, llm_call_id, ts, already_explained,
catalyst_before_close, catalyst_json, public_expectation, expectation_basis, market_type, summary,
sources_json, searches_used, raw_path, sampled INTEGER DEFAULT 0); `decisions_llm` (id, candidate_id, policy,
llm_call_id, ts, decision, probability, catalyst_used, reason, raw_path, UNIQUE(candidate_id, policy));
`maker_orders` (id, candidate_id, policy, ticker, side, limit_c, size, filled INTEGER DEFAULT 0, placed_ts,
expires_ts, last_checked_ts, status CHECK IN ('pending','filled','partial','unfilled'), reason, trade_id,
resolved_ts); `paper_trades` + `fill_kind TEXT NOT NULL DEFAULT 'taker' CHECK IN ('maker','taker')`,
`maker_order_id INTEGER`; `policy_decisions.policy` CHECK becomes `('Q0','Q1','Q2')` (table recreated, as
v14 did), + `probability REAL`, `sampled INTEGER DEFAULT 0`; `labels` unchanged; `kv('schema_generation') =
'3'`. `db::open` refuses a database whose `schema_generation` is `2` and holds candidates (message contains
`run-2 database`), as it refuses run 1. `GENERATION_2_FIRST_VERSION` stays; add `GENERATION_3_FIRST_VERSION =
17`.

## 12. Wall tile 15 (replaces the run-2 tile)

New hook folder `C:\Users\there\informed-pit3-wall\.grafana-wall\` (non-git, registered via `/grafana-wall`),
slug `informed-pit`, name `Informed-PIT 3`, branch chip `deploy`. Top bar chips: **Funnel** `math > R5`,
**Buys** `Q0/Q1/Q2`, **Fill %** (maker fills / maker orders resolved), **Spend/$48**. Lights: Watcher, Scorer,
Haiku, Sonnet, Search, Labeller, Settlement. Charts (4, from `series.days`): cumulative maker P&L per policy
(KPIs `C/CT` and `N`, verdict once gated, `y_max` snapped as v2); daily R5 passes vs maker fills vs unfilled
(KPI fill %); spend per day vs the $1.50 cap (KPI run total); dossier outcomes per day stacked explained /
catalyst / clean (KPI Q1-Q2 agreement). The hook reads `~/informed-pit3-data/status.json` over ssh inside the
refresher's 60 s budget (one ssh call).

## 13. Deploy, retire, start

Run 2 is already retired (2026-12-28: unit stopped and disabled, data at
`~/archive/informed-pit-run2-RETIRED-2026-12-28/`, 17 open trades left unsettled, closing note in
`docs/analysis/`). Deploy as v2: push `main` to the bare `~/Informed-PIT.git` branch `deploy`, `bash
deploy/install.sh` (it warns on an existing settings file and refuses a generation-2 `PIT_DATA`); settings file
`~/.config/informed-pit/env` gains `PIT_DATA=$HOME/informed-pit3-data`, `PIT_DAILY_USD_CAP=1.50`,
`PIT_RUN_USD_CAP=48` (edit via a copied script; the local hook blocks inline references to the file). Owner
tops up $50 of credits; `llm-smoke` then `dossier-smoke` on a live ticker must pass before `start --confirm`.
Start by hand or by a transient user timer at the next 00:30 UTC, as run 2. Update `FLEET.md` and the memory
note on the day it starts.

## 14. Left to the builder

- Exact prompt wording (substance above; keep both system prompts under 1,200 tokens so the cache breakpoint
  is cheap and the dossier's 60k budget goes to sources).
- Whether `web_search_20260318` works on Haiku 5.5 (keep `_20260209` unless the smoke proves it).
- The `RUN2_CARD` const table (from `scripts/analysis/run2_features.py` output: price band x tag x
  time-to-close, n, win %, c/contract).
- Tests: see the review focus below; keep the wiremock pattern.

## 15. Review focus

1. **Maker fill correctness:** a NO order at limit 42 c fills on a print with `yes_price_c = 58` (side 42) and
   not on 57 (side 43); fills accumulate across prints; a print larger than the remaining size fills exactly
   the remainder; at expiry 4 contracts filled -> `unfilled`, 5 -> `partial` with a 5-contract trade; a market
   closing before expiry -> `unfilled`/`closed`. Trades on another ticker or before `placed_ts` never count.
2. **Governor ordering:** with $1.20 spent today, a new dossier is `cap_skipped:search_pressure` but a decision
   call for a dossier built earlier runs; at $1.50 every call is refused and a label pass becomes `cap_deferred`.
3. **Decision validation:** probability 1.2 or -0.1, decision outside buy/no_buy, or unparsable JSON -> `bad_output`
   with the raw reply kept; exactly `limit/100 + 0.03` clears; one cent under does not.
4. **R5 boundaries:** 25 c and 60 c pass; 24 h exactly passes; `tracker` fails with reason `tracker`; `data_feed`
   passes; print 1,000 fails.
5. **Generation guard:** a v16 database with candidates is refused with `run-2 database`; an empty v16
   database migrates to v17 with `schema_generation = 3`.
6. **Exposure:** two pending maker orders in one event block the third maker order for that policy; a filled
   order plus a pending one also block; the taker shadow counts its own trades only.
7. **Label scheduling:** a candidate that fails R5 gets no label row unless sampled; one that passes gets exactly
   one pass at move start + 48 h.

This repo was developed with agentic assistance (Claude Fable 5.1) in accordance with BrightSign's agentic usage policy.
