# Informed-PIT run 1: day-15 analysis and the case for run 2

**Date:** 2026-12-04 (day 15 of 30) · **Data:** `pit.db` on mini-mac, read-only, plus Kalshi's public market results ·
**Scripts:** `scripts/analysis/run1_*.py` · **Status:** analysis for the owner; nothing here changes the live run.

## 1. Where the run stands

| | |
|---|---|
| Candidates (Math PIT) | 296 in 15 days (~20/day; cap 30/day never hit) |
| Sent to Sonnet | 293 (every candidate that reached the decision step) |
| Sonnet said buy | 87 (30 %) |
| Paper trades opened | 45 (37 refused: one open trade per event; 5 no liquidity at ≤ 92 c; 1 hallucination flag) |
| Settled | 38 (37 yes/no + 1 void "scalar"), 7 open |
| Paper P&L after fees | **-$44.76** on 37 settled trades, 22 wins / 15 losses, -4.84 c per contract, 95 % range [-20.1, +10.8] |
| Average win / average loss | $7.92 / $14.60 (break-even needs 65 % wins; the run has 59 %) |
| LLM spend | **$2.78 total** (Sonnet $2.65 over 294 calls; Haiku phrases $0.13 over 414 calls; Haiku article verdicts $0.009 over 29 calls) |
| Provisional verdict | SHUT OFF |

Open trades mark to roughly -$6 to -$8, so the run is heading for about -$50 unless the last two weeks differ.

## 2. The pipeline as it actually ran

**The news leg produced almost nothing.** 5,996 articles were found; 29 (0.5 %) fell inside the time window
(15 min before the move to the investigation, which happens ~6 min after the move starts). 2,111 had no publish
time at all (605 from msn.com), 707 could not be fetched (Reuters, Seeking Alpha, NYT, WSJ, Bloomberg, Sky,
Forbes block the fetcher with 401/403), and the Bing "past 24 h" filter does not hold: of 3,889 dated articles, 1,200
were older than 24 h and 1,965 were 6 to 24 h old. Bing returned 2.4 items per query; the queries are ORs of five
quoted exact phrases ("Vance visits Iowa"), which headlines rarely contain verbatim.

**So Haiku judged 29 articles in 15 days** (27 quotes verified, 2 not found), and the EXPLAINED branch, which needs
a relevant in-window article with `explains_move` and strength ≥ 2, **fired zero times**. That is why 293 of 295
candidates went to Sonnet: not because the math produced false positives that a working filter would have caught,
but because the filter between math and Sonnet cannot operate on this evidence. The escalation balance question has
no answer in run 1; the stage is inert.

**Sonnet decided from the minute bars alone.** With no article text in 270 of 293 reviews, its reasons are about
microstructure: the words "thin" (198 reviews), "no article" (176), "illiquid" (117), "already" (116), "room" (82).
It refused single large prints in empty books and moves that had already reached 95-99 c. It never found a
hallucination worth blocking except once, never disagreed on side, and its median reply is 225 output tokens (effort
`medium`, adaptive thinking; it is barely thinking, and each review costs under a cent).

**The surprise score is "75 + move size".** In the 70-80 band (16,264 stored scores) 95.6 % have zero move points
while volume, one-sidedness and quiet are all saturated at 25; among the 296 candidates the medians are volume ratio
634, one-sidedness 1.00, quiet ratio 0.13. Thin markets saturate those three parts with a single trade. The threshold
of 80 therefore means "z ≥ 3.2 and the price moved ≥ 5 c in the best 5-60 min window", nothing more.

**Haiku phrases:** 10 % of phrases are rejected for word count (Haiku writes 5+ words despite the rule) and 119 of
295 candidates needed a second call. Minor; a prompt fix.

**Fees:** the stored fees match Kalshi's published taker formula `ceil(0.07 × n × p × (1-p))` exactly (the design
left this unverified). Fees are ~1.4 c per contract, not the problem.

## 3. What the outcomes say (counterfactual on all candidates)

Kalshi has finalised 230 of the 296 candidate markets. For each, the counterfactual buys 25 contracts of the move's
side **at the candidate's mid price** (no slippage) and settles it. This overstates real fills but lets every
candidate, bought or not, be scored on the same footing. Per-contract figures are cents after fees.

| Set | n | wins | per contract | total |
|---|---|---|---|---|
| Every candidate (the raw math signal) | 230 | 70 % | -0.10 c | -$6 |
| Sonnet said buy | 75 | 67 % | **+4.0 c** | +$76 |
| Sonnet said no_buy | 155 | 72 % | -2.1 c | -$82 |
| Actually bought (same trades, at mid) | 37 | 59 % | +1.3 c | **+$12** (real: -$45) |
| Sonnet buy, refused "event has open trade" | 34 | 71 % | **+5.9 c** | +$50 |
| Sonnet buy, refused "no liquidity ≤ 92 c" | 4 | 100 % | +13.6 c | +$14 |

Reading: the math signal alone has no edge. Sonnet's selection is worth about 6 c per contract over what it rejects,
even with no news to read. **Fills cost ~$57**: the same 37 trades are +$12 at the candidate mid and -$45 as filled
by walking the book up to 92 c (trade 3 paid 82 c for a side quoted at 38 c; trade 43 paid 71 c against 38 c; trade
34 paid 38 c against 20 c; those three alone lost $49). And the one-open-trade-per-event rule refused the best subset:
a second move in an event that already moved is confirmation, not duplication.

Cuts that hold in **both halves** of the run (first 115 vs last 115 settled candidates), which is the only
overfitting guard available at this size:

| Cut | n | wins | per contract | 1st half | 2nd half |
|---|---|---|---|---|---|
| Move is NO (price fell) | 106 | 75 % | +3.8 c | +0.9 c | +7.0 c |
| Move is YES (price rose) | 124 | 66 % | -3.4 c | | |
| Largest single print in the window 200-1,000 contracts | 94 | 78 % | **+9.3 c** | +10.5 c | +8.3 c |
| Largest single print ≥ 1,000 contracts | 52 | 62 % | -11.9 c | | |
| Score ≥ 95 (the "most surprising" moves) | 47 | 74 % | **-6.9 c** | -10.9 c | -3.6 c |
| Score 80-90 | 153 | 69 % | +2.0 c | +0.1 c | +4.2 c |
| Side price after the move 60-85 c | 67 | 81 % | +5.9 c | | |
| Side price ≥ 85 c | 83 | 93 % | -1.5 c | | |
| Side price < 40 c | 42 | 26 % | -6.4 c | | |
| Market closes within 12 h | 41 | 78 % | -9.6 c | | |
| Science and Technology category | 45 | 60 % | -9.0 c (Sonnet buys: -15.4 c) | | |
| Rule R4: side price 45-85, not Sci&Tech, ≥ 12 h to close, max print < 1,000 | 61 | 80 % | **+11.4 c** | +5.7 c | +19.6 c |
| R4 and Sonnet buy | 22 | 86 % | **+19.9 c** | +16.3 c | +26.0 c |
| R4 and Sonnet no_buy | 39 | 77 % | +6.7 c | -1.0 c | +16.6 c |

Other facts worth keeping:

- **No price drift after a candidate.** Mid change in the move's direction is +0.1 c at 1 h, +1.6 c at 6 h, -1.0 c at
  24 h (48-51 % continue, 41-48 % revert). Whatever edge exists is in resolution, not momentum, so holding to
  settlement is right and "the move continues" is the wrong mental model for the prompt.
- **Science and Technology is a different animal.** Its candidates are KXANTHSHARE, KXOPENSOURCESHARE, KXDEEPSHARE,
  KXAIMILLENNIUM, KXTOKENUSE, KXGOOGSHARE (OpenRouter and LMArena share markets), KXOPENVSPEND, KXSPACEXCOUNT: markets
  that resolve on public dashboards. Their moves are people reading a tracker, not insiders, and they settled against
  the move 40 % of the time (Sonnet's 18 buys there: 9 wins, -$69).
- **Shipping-count and fuel-price series are also public data** (KXHORMUZWEEKLY +12 c, but KXBABELMANDEBWEEKLY -14 c,
  KXSUEZWEEKLY -8 c, KXDIESELW -6.7 c, KXAIMILLENNIUM -25 c, KXDEEPSHARE -19 c). The winners in Politics were
  people-and-announcement markets: KXTRUTHSOCIAL +17.6 c, KXAPRPOTUS +22.9 c, KXTRUMPACT +11.3 c, KXPANAMAWEEKLY +12.7 c.
- **Sizing is upside down.** 25 contracts at 89 c risks $22 to win $2.75; at 30 c it risks $7.50 to win $17. Nine
  trades entered at ≥ 80 c lost $46 between them. The loss size, not the win rate, is what sinks the run.
- **Sonnet's YES buys lose, its NO buys win** (NO: 33 buys, 82 %, +17 c; YES: 42 buys, 55 %, -6 c). The YES losers
  are mostly longshot pumps (4→20, 5→38, 7→31) that resolved NO.

## 4. Token use and model work, assessed

The run spent $0.19 a day against a $3 cap; the budget is not the constraint and never was. Per candidate: one or
two Haiku phrase calls (~$0.0005), 0.1 Haiku article verdicts on average, one Sonnet review (~$0.009; 3.4 K tokens in,
225 out). Nothing is wasteful; the problem is that the expensive, decisive call sees no evidence.

- **Haiku (phrases):** doing its job; phrases are sensible but over-specific for exact-phrase search, and it ignores the
  2-4 word rule 10 % of the time.
- **Haiku (article verdicts):** 29 calls; the sample (e.g. a Walmart stock piece correctly marked not relevant to a
  foot-traffic market, quote verified) looks right, but 29 calls cannot grade it.
- **Sonnet:** coherent, consistent, honest about missing evidence, and its selection beat the rejects by 6 c per
  contract using bars alone. It is not told the base rates (price band, category, series type), is not asked for a
  probability, and is never shown that "no news before the move" is equally true of noise. Its one blind spot that
  cost money is data-feed markets and longshot YES pumps. At effort `medium` it uses ~225 output tokens; `high` would
  cost cents.

## 5. Why "no news before the move" is the wrong test

The design labels a move "insider" when nothing public explains it at T+6 min. That is also true of every fat finger,
thin-book sweep, market-maker repricing and bored whale. Insider trading has a signature the current run never
checks: **the explanation arrives later**. A move that is unexplained at T+6 min and explained by T+24 h (a report,
an announcement, a data release that matches) is the class the thesis is about; a move that is never explained is
noise. Run 1 cannot separate them because it only looks once, with a broken search.

## 6. The X idea, costed

Verified on docs.x.com (2026-12-04): the X API is **pay-per-use**: $0.005 per post read, $0.010 per user lookup,
$0.015 per post written; new accounts get $20 in credit after the first purchase and the first auto-recharge is
matched up to $50; the cap is 3 M post reads a month before Enterprise. Third-party guides (not X's page) say the
7-day recent-search endpoint is open to all developers and bills per post returned; Basic/Pro subscriptions are no
longer sold. Verify the search endpoint's availability and rate limit on signup before building on it.

- The literal idea (5 profiles × 5 posts): 5 user lookups + 25 reads ≈ **$0.18 per candidate**, ≈ $3.50/day at 20
  candidates, ≈ $105/month. The hard part is picking the five profiles per market; a recent-search query on the
  candidate's entities, sorted by relevancy, 20 results, surfaces the loud accounts anyway at **$0.10 per candidate**
  (≈ $60/month), and catches Kalshi-trader posts ("why is X pumping?") that appear within minutes of a move.
- Where it helps: people-and-announcement markets (Trump, Truth Social, meetings, Congress, appointments), which are
  also where Sonnet already made money. It cannot help data-feed markets (shipping counts, diesel, AI share), which
  move on dashboards, not posts. Run it only for those series and measure the explained-rate uplift before widening.
- Cheaper first step with no new key: Anthropic's server-side web search tool (`web_search_20260209`, ~$0.01 per
  search plus tokens) inside the Sonnet review, which also replaces the Bing + scrape + Wayback chain that currently
  yields 0.5 % usable articles. Expected ~$0.05-0.15 per candidate, inside today's unused cap.

## 7. Recommendations for Informed-PIT 2 (tile 15)

Ordered by expected value per unit of work. Items 1-4 are rule changes that need no new data source and are each
supported by both halves of run 1; 5-8 fix the evidence problem; 9-10 make run 2 answer more than one question.

1. **Limit-price fill model.** Fill only what the book offers at ≤ candidate mid + 3 c (or the best level only);
   smaller size when thin, no trade when empty. Removes the 44 c, 33 c and 18 c slippage disasters that turned +$12
   into -$45.
2. **Fixed-risk sizing.** Size each trade to a fixed maximum loss (e.g. $15: contracts = 1500 / side price), so an
   89 c entry no longer risks eight times what it can win.
3. **Pre-filter before Sonnet (free, from data the bot already has):** side price 45-85 c after the move; market closes
   in ≥ 12 h; largest single print in the window < 1,000 contracts; skip the Science and Technology category and any
   series that resolves on a public tracker (shipping transits, AAA/EIA fuel prices, OpenRouter/LMArena share, launch
   counts). Keep these as a configurable series deny-list in `config/universe.toml`.
4. **Replace the one-open-trade-per-event block** with an exposure cap (e.g. two trades or $40 at risk per event). The
   blocked set was the best-performing one.
5. **Rebuild the surprise score** around what discriminated: move z (keep), largest single print (200-1,000 is the sweet
   spot), number of trades in the window (15-50 good, 1-5 bad), hours to close, direction. Drop the three saturated
   parts or make them informative (volume ratio against a floor of real contracts, not 1). Log the parts as now so
   run 2 can re-fit. Do **not** raise the threshold: score ≥ 95 is the worst band.
6. **Replace the news leg** with Anthropic web search inside the review (Sonnet searches, reads, and dates the top hits
   itself) and keep Bing RSS as a secondary source; 12 K-char article caps as now. Add a blocked-domain list for the
   paywalls instead of paying for 707 fetch failures.
7. **Post-hoc labelling (the real insider test).** At T+2 h, T+12 h and T+48 h run a cheap Haiku + web search pass on
   every candidate (bought or not) and store `explained_later` with the article and its time. This is ~$0.02 per pass
   and builds the dataset run 3 needs: which pre-move features predict "explained later".
8. **X recent search as a gated add-on** for Politics series only, $3/day cap, measured on explained-rate uplift.
9. **Run several paper policies on one candidate stream** (the biggest change, and cheap: one watcher, one set of
   candidates, N ledgers): P0 = run-1 policy as control; P1 = rules only (3 + 1 + 2, no Sonnet); P2 = rules + Sonnet;
   P3 = rules + Sonnet with web evidence. Tile 15 shows cumulative P&L per policy. One 30-day run then answers four
   questions instead of one, and the keep rule can be per policy.
10. **Sonnet prompt:** give it the base-rate table from this document, ask for a probability for the side and buy only
    when it exceeds the price plus a margin, tell it which market types are data feeds, and raise effort to `high`.
11. **Hygiene:** nightly `pit.db` backup (there is none; 811 MB), an `analysis` CLI that prints this document's tables
    from the live database, fix the phrase word-count prompt, keep `report <id>` as is.

Pre-register the keep rule and the counterfactual logs before run 2 starts, so the policies are judged on what was
declared, not on what looks good on day 15.

## 8. Caveats

- 230 settled candidates and 37 settled trades is small; the cuts above are hypotheses with in-sample support, not
  proof. The half-split is the only robustness check, and the second half was kinder to everything.
- Counterfactuals use the candidate mid; real fills in thin books will be worse than that but far better than the
  book walk used in run 1.
- Results were fetched from Kalshi on 2026-12-04; 40 candidate markets were still open and are excluded.
- The X pricing comes from docs.x.com; endpoint availability for recent search on pay-per-use comes from third-party
  guides and needs confirming on signup.
