# Informed-PIT 3: brainstorm and proposal (2026-12-28)

Written after the run-2 day-23 handoff (`docs/analysis/2026-12-28-run2-day23-handoff.md`). Every number below
comes from run 2's database on 2026-12-28 (650 candidates, 514 with a yes/no result), reproduced by
`scripts/analysis/run2_features.py` and `scripts/analysis/run2_maker_fills.py` (run on mini-mac against
`~/informed-pit2-data/pit.db`; results fetched from Kalshi's public market endpoint are cached in
`/tmp/pit3_results.json`). Owner constraints for run 3: **30 days, $50 of Anthropic credits, Haiku does the
research, Sonnet only makes the high-level decision.**

## 1. What run 2 taught us (the parts that matter for run 3)

### 1.1 Where the $50 went

| Role | Model | Calls | Spend | Per call | Avg input tokens |
|---|---|---|---|---|---|
| P3 search review | Sonnet 5.5 + web search/fetch | 119 | **$24.86** | $0.21 | 78,600 |
| Label passes (3 per candidate) | Haiku 5.5 + web search | 1,067 | **$20.57** | $0.02 | 29,000 |
| P0 bars-only review (run-1 prompt) | Sonnet 5.5 | 380 | $3.27 | $0.009 | 3,200 |
| P2 bars-only review (v2 prompt) | Sonnet 5.5 | 120 | $1.61 | $0.013 | 5,000 |

Two lines are 90 % of the spend. The search review was expensive because Sonnet did the research itself
(80k input tokens per call at Sonnet prices) and the labels because every candidate got three passes. Prices today
(Anthropic first-party): Haiku 5.5 **$0.10 / $0.50** per M tokens, Sonnet 5.6 **$2 / $10**, web search $0.01 per
search. The same research on Haiku is about 20x cheaper per token; search fees then dominate.

### 1.2 Following the move has no edge on its own, but the loss sits in one place

Counterfactual at the candidate's mid price, Kalshi taker fee included, 514 resolved candidates: 65 % wins,
**-1.6 c/contract** (the CLI's -2.95 uses the stored candidate price; same picture). By side price band:

| Side price | n | win % | c/contract |
|---|---|---|---|
| under 40 c | 91 | 34 % | **+3.8** |
| 40-50 c | 53 | 45 % | -1.3 |
| 50-60 c | 69 | 61 % | **+3.8** |
| 60-70 c | 66 | 68 % | +0.8 |
| 70-80 c | 58 | 71 % | -6.0 |
| 80-90 c | 73 | 82 % | -3.5 |
| 90 c and up | 104 | 88 % | -7.8 |

Buying the expensive side after a move loses in every band above 70 c: the win rate never pays for the price.
Run 1 found the same (score >= 95 and side price >= 95 c lost in both halves). Run 2's R4 band of 45-85 c kept
most of the losing region. The other consistent loser is the `tracker` series tag (-6.1 c, n 135; markets that
resolve on a public tracker nobody has inside information on). Economics category -12.4 c (n 90) is the same
thing seen from another angle.

### 1.3 Simple rules survive a split-half test; a fitted model does not

Candidate rule sets, c/contract at mid after fees, first half of the run vs second half:

| Rule | n | win % | all | first half | second half |
|---|---|---|---|---|---|
| R4 as run (45-85 c, not data_feed, print < 1,000) | 165 | 65 % | -1.8 | -0.3 (116) | -5.3 (49) |
| side price < 60 c, not tracker | 155 | 48 % | **+5.1** | +5.6 (103) | +4.1 (52) |
| ... and >= 24 h to close | 130 | 52 % | **+7.2** | +7.3 (84) | +7.2 (46) |
| 40-70 c, not tracker, print 50-1,000 | 114 | 64 % | +5.6 | +4.6 (73) | +7.5 (41) |
| not tracker, print 50-200 | 111 | 69 % | +4.8 | +4.1 (54) | +5.4 (57) |
| YES direction, < 60 c | 115 | 46 % | +5.7 | -2.3 (75) | +20.6 (40) |

A 13-feature logistic model fit on the first half **loses 5 to 12 c/contract on the second half** at every
margin, so the microstructure features beyond price band, tag and time-to-close carry no stable signal and run 3
should not use a fitted scorer. The YES-direction result flips sign between halves: noise. Caveat on all of these:
they were chosen by looking at the same data (about a dozen rules tried), so expect the true edge to be smaller
than the table. The second-half columns are the honest estimate: **roughly +4 to +7 c/contract at mid, after fees,
for cheap non-tracker markets with at least a day to close.**

### 1.4 The fill problem is half of the story

Run 2 could not buy at mid: books were thin and wide, P0's book walk paid 6 c over mid on average ($95 of its
$109 loss) and P1's limit at mid+3 c was refused 59 times out of 84. Replaying run 2's trade tape with a
**resting order** (fills if a later print trades through our price; Kalshi charges no maker fee on most series,
so fees drop to about zero for these fills):

| Rule | limit | wait | n | fills | fill % | win % | c/contract (taker fee charged) |
|---|---|---|---|---|---|---|---|
| R4 as run | mid | 4 h | 154 | 97 | 63 % | 59 % | -6.6 |
| < 60 c, not tracker | mid | 4 h | 43 | 27 | 63 % | 52 % | -2.8 |
| < 60 c, not tracker, >= 24 h | mid | 4 h | 40 | 25 | 62 % | 56 % | +1.5 (about +3 with maker fee 0) |
| < 60 c, not tracker, >= 24 h | mid+3 | 4 h | 40 | 30 | 75 % | 60 % | +2.2 (about +4 with maker fee 0) |
| < 60 c, not tracker, >= 24 h | mid | 1 h | 40 | 16 | 40 % | 44 % | -11.3 |

The fills we get are the worse ones (the price came back to us: adverse selection), which takes most of the
"+7 at mid" away. What is left is a few cents per contract on 20-30 fills per 23 days. **Run 3 cannot be a
money-maker at this size; it can be a cheap, honest test of whether the few-cent edge is real, and of whether an
LLM adds to it.** Everything below is designed around that.

### 1.5 What the "explained later" news actually was

Labels said moves later explained by public news won (+6.5 c, 79 % wins, n 28) and moves explained by news
published before the move won 8 of 8 (+10 c). Reading the 40 explained rows: nearly every one is a **scheduled
public catalyst** that the move anticipated (House votes and rules, Fed/BoE/Chile rate decisions, CPI, SOFR and
mortgage-rate prints, a Starship launch date, OpenRouter rankings, a Reuters poll flipping consensus). Not
insiders, informed anticipation. This is the one thing an LLM can check cheaply *before* the decision:
is there a dated public catalyst before close, and does the latest public expectation point the move's way?
Run 2 only asked "is the move already explained" (7 such cases, -6.5 c: correctly a reason not to buy).

### 1.6 Did Sonnet's judgment add anything?

P0's Sonnet picks did about 2.6 c better than its rejections (not significant). P2 (Sonnet on bars only) never
cleared the +5-point probability margin in 120 reviews; P3 cleared it 6 times. Sonnet's probability tracked the
price. So the LLM's value in run 2 was small and unmeasurable; run 3 should make it measurable and cheap.

### 1.7 Outside context

- Saguillo, Giacomelli and Kiffer, "Actionable Signals in Prediction Markets" (arXiv 2612.13723, Dec 2026), the
  full Polymarket trade history 2024-2026: "risk arbitrage" (public information has settled it, price lags) was
  net **negative** after false positives; "information asymmetry" (large positions while the price is still
  uncertain) was net positive but tiny relative to gross and concentrated in one event; position size reflects
  capital, not skill. This matches run 2: big prints did not predict anything, and the only consistent gain is
  in the uncertain-price region.
- Kalshi fee schedule (Feb 2026 PDF; the live page is authoritative): taker 7 % x P x (1-P) per contract,
  maker 1.75 % only on a listed subset of series, otherwise zero; nothing for an unfilled resting order.
- Platform surveillance (Kalshi's ~200 internal insider investigations, Polymarket + Chainalysis, the House
  Oversight inquiry) means the "true insider" population is being actively deterred; another reason to aim at
  pre-catalyst anticipation rather than insiders.

## 2. Proposal for run 3

### 2.1 Shape of the run

- **30 days of new candidates, then settlement only** (about day 44). Watcher, scorer, dedup, universe,
  settlement, backups: unchanged from run 2.
- **One pre-registered filter R5**, applied to the live market at decision time: side price **25-60 c**; series
  tag **not `tracker`** (data_feed allowed back in: it was flat at mid and +2 c under 60 c); market closes
  **>= 24 h** after the candidate; largest single print < 1,000 (kept from R4, cheap insurance). Expect about
  30 % of candidates to pass, roughly 8 per day.
- **Fills are a per-decision simulation, not a policy.** Every buy decision records the book and then two shadow
  fills from the live tape: **maker** (resting bid at mid+2 c for up to 4 h, filled when a print trades through
  it, maker fee 0 unless the series is on Kalshi's maker list) and **taker** (walk the book to mid+3 c as run
  2's P1). The verdict is on maker fills; taker is reported beside it. This replaces run 2's four fill rules.
- **Three decision policies on the same candidates:**

| | Q0 rules | Q1 Haiku research + Sonnet decision | Q2 Haiku research + Haiku decision |
|---|---|---|---|
| Pre-filter | R5 | R5 | R5 |
| Research | none | Haiku 5.5 dossier (§2.2) | same dossier (one call, shared) |
| Decision | buy every R5 pass | Sonnet 5.6 reads the dossier, no tools | Haiku 5.5 reads the same dossier |
| Buy when | always | decision buy and p >= limit + 0.03 | same rule |
| Size | $15 fixed risk, min 5 contracts, 2 open per event | same | same |

Q0 is the free control and the primary test of the few-cent edge. Q1 tests whether an LLM reading a cheap dossier
adds to it. Q2 tests whether the 20x cheaper model makes the same calls (if Q2 ~ Q1, run 4 needs no Sonnet at
all). The margin drops from 0.05 to 0.03 because 0.05 produced no trades in run 2; the probability is stored
either way, so the analysis can re-cut at any margin.

### 2.2 The Haiku dossier (the research step)

One call per R5 candidate, `claude-haiku-5-5`, `web_search` (max 4) + `web_fetch` (max 2, 8k tokens each),
effort `low`, structured JSON output. Questions it answers, each with URLs and publish times:

1. **Already explained?** Public information published before or during the move that justifies it (run 2's
   question). If yes, Q1/Q2 do not buy.
2. **Catalyst before close?** A dated public event that will settle or move this market before it closes
   (vote, decision, data release, launch, hearing), with the date.
3. **Which way does public expectation lean?** The latest poll, consensus, tracker reading or official
   schedule, and whether it favours the move's side, the other side, or is silent.
4. **Market type:** resolves on a public data feed / tracker, a scheduled decision, or a discretionary event.

The code adds a **base-rate card** (run-2 numbers for this price band, tag and time-to-close, stated as what
happened, not as rules) and the order-flow features. Estimated cost: ~60k input tokens x $0.10/M + 4 searches
x $0.01 + fetch tokens = **about $0.05 per candidate**, versus $0.21 for run 2's Sonnet review.

### 2.3 The decision step

Sonnet 5.6 (Q1) and Haiku 5.5 (Q2) get the same ~3-4k-token prompt: market text, the move, the base-rate card and
the dossier. No tools. Output JSON: `decision`, `probability` (that the move's side resolves in its favour),
`catalyst_used` bool, `reason`. Effort `medium` set explicitly (the default on both), adaptive thinking,
`fallbacks: "default"` on Sonnet. About **$0.01 per Sonnet decision and $0.001 per Haiku decision**.

### 2.4 Labels (the hindsight check), cut to one pass

Run 2's three passes found 11 / 15 / 29 explanations at 2 h / 12 h / 48 h, so the value is in the last pass.
Proposal: **one Haiku pass at T+48 h, R5 candidates only** (the dossier already covers "explained at review").
Non-R5 candidates keep their free counterfactual at mid. About $0.02 x 8 per day. Optional toggle, default off:
dossier + label on a 25 % random sample of non-R5 candidates (~$0.35/day) to measure the LLM outside the filter.

### 2.5 Spend plan ($50 of credits)

| Item | Per day | Per run |
|---|---|---|
| Haiku dossiers, ~8/day at $0.05 | $0.40 | $12 |
| Sonnet decisions, ~8/day at $0.01 | $0.08 | $2.4 |
| Haiku decisions | $0.01 | $0.3 |
| Labels, 1 pass, R5 only | $0.16 | $4.8 |
| Expected | **~$0.65** | **~$20** |

Caps: **$1.50 per day, $48 per run** (2 dollars kept for smokes and a restart). The day cap absorbs a 30-candidate
day (about $1.40) without blocking the decision path; the 80 % brake stops new dossiers at $1.20/day, labels run
to 100 %. If spend tracks the estimate, the sample toggle in §2.4 can be switched on from day 7 without
threatening the cap.

### 2.6 What counts as a result (pre-registered)

- **Primary:** Q0 maker-fill c/contract after fees with its 95 % CI, verdict gate 30 fills as before. Expect
  ~5 fills/day, ~150 per run, enough to see a 5 c edge.
- **Secondary:** paired selection value of Q1 and Q2 (their buys' c/contract minus Q0's on the same candidates),
  Q1/Q2 agreement rate, the catalyst feature's hit rate (did `catalyst_before_close` candidates win more), and
  taker-vs-maker fill difference. The counterfactual at mid on all candidates checks R5 held out of sample.
- Nothing else is a result. Slices invented after the run are hypotheses for run 4.

### 2.7 Wall tile (slot 15, replaces the run-2 tile)

Top bar: name `Informed-PIT 3`, status from the lights, chips **Funnel** `math > R5`, **Buys** `Q0/Q1/Q2`,
**Fill %** (maker), **Spend/$48**; lights Watcher, Scorer, Haiku, Sonnet, Search, Labeller, Settlement. Charts
(4): cumulative P&L per policy on maker fills (KPIs c/ct and n, verdict once gated); daily funnel R5 passes vs
maker fills vs refusals; spend per day against the cap (KPI run total); dossier outcomes per day (explained /
catalyst found / clean) with KPI Q1-Q2 agreement. Built with the `/grafana-wall` skill from a new
`informed-pit3-wall` hook folder reading run 3's `status.json`.

### 2.8 Code changes (so the build can be scoped)

Mostly configuration and deletion, not new architecture:

- Policies: delete P0 (book walk), P2 (bars-only); P1 becomes Q0 with R5; P3 splits into the dossier call
  (Haiku) and two decision calls (Sonnet, Haiku). New `dossiers` table (candidate_id, llm_call_id, JSON fields,
  sources), `policy_decisions` gains `probability` for Q1/Q2.
- Fills: `paper_trades` gains `fill_kind` (maker/taker); the maker fill is resolved from the tape by a scheduler
  task (pending up to 4 h, then `unfilled`), the taker fill at decision time as now.
- Labels: one pass, R5-only, schedule unchanged otherwise.
- Config: `PIT_DAILY_USD_CAP=1.50`, `PIT_RUN_USD_CAP=48`, model IDs `claude-haiku-5-5` and `claude-sonnet-5-6`,
  R5 constants, maker wait, margin 0.03.
- Analysis/status/verdict: three policies, fill kinds, dossier cross-tabs, catalyst hit rate.
- Data dir `~/informed-pit3-data`, generation 3 in the schema guard, unit `informed-pit` reused once run 2 is
  retired (or `informed-pit3` beside it if run 2 is left to finish).

## 3. Decisions for the owner

1. **Policy set:** Q0 + Q1 + Q2 as above (recommended), or add a taker-fill control, or only Q0 + Q1.
2. **Caps:** $1.50/day and $48/run (recommended), or spend to the full $50 with a $1.67 day cap.
3. **Run 2:** retire now (archive, stop the unit, free the slot) and start run 3 as soon as it is built
   (recommended; P0/P2/P3 are dead without credits and P1's result will not change the verdict), or let run 2
   finish to 2027-01-05 and run 3 beside it.
4. **Labels:** one T+48 h pass on R5 candidates only (recommended), on all candidates (~$0.56/day, cuts into
   the dossier budget), or none.

Sources: Kalshi fee schedule <https://kalshi.com/docs/kalshi-fee-schedule.pdf>, Kalshi fee rounding
<https://docs.kalshi.com/getting_started/fee_rounding.md>, arXiv 2612.13723 <https://arxiv.org/abs/2612.13723>,
Bloomberg on prediction-market insider trading
<https://www.bloomberg.com/graphics/2026-polymarket-traders-who-knew-the-future/>, House Oversight inquiry
<https://oversight.house.gov/release/comer-launches-investigation-into-insider-trading-on-prediction-market-platforms/>.

This repo was developed with agentic assistance (Claude Fable 5.1) in accordance with BrightSign's agentic usage policy.
