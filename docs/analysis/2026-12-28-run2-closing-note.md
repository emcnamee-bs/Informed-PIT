# Run 2: closing note (retired 2026-12-28, day 23 of 30)

Run 2 (started 2026-12-06 00:30 UTC) was retired eight days early on 2026-12-28 after the owner reviewed the
day-23 handoff (`2026-12-28-run2-day23-handoff.md`) and the run-3 brainstorm
(`../superpowers/specs/2026-12-28-informed-pit-3-brainstorm.md`). The Anthropic credits had run out on
2026-12-20 12:07 UTC; from then on the three model-driven policies and the label passes recorded only errors,
and only P1 (rules only) still traded.

## Final numbers (maker-free era: every fill was a taker fill)

| Policy | Settled | P&L | c/contract | 95 % CI | Verdict |
|---|---|---|---|---|---|
| P0 run-1 control (Sonnet bars, book walk) | 62 | -$108.81 | -7.1 | [-19.0, +3.9] | SHUT OFF |
| P1 R4 rules, limit mid+3 | 37 | -$61.85 | -7.9 | [-26.1, +9.4] | SHUT OFF |
| P2 R4 + Sonnet bars | 0 | $0 | – | – | NOT ENOUGH TRADES (never cleared the +5-point margin) |
| P3 R4 + Sonnet search | 2 | +$0.33 | +0.7 | – | NOT ENOUGH TRADES |

650 candidates, 191 passed R4, 101 settled trades, 17 left open (P0 7, P1 10; closes 2026-12-29 to
2027-01-04) and unsettled by the retirement. Spend $50.31 of the $130 cap: $24.86 P3 search reviews, $20.57
label passes, $4.88 bars reviews. Counterfactual at mid on 514 resolved candidates: 65 % wins, -2.95 c/contract
with the stored candidate price and fees (-1.6 c with the live mid at decision time).

## What it established

- Following the move has no edge at the prices run 2 could get. The loss sits in sides priced 70 c and up and
  in `tracker` markets; cheap non-tracker moves with a day or more to close were worth +4 to +7 c at mid in both
  halves of the run (run 1 had found the reverse price pattern, so this is unproven until run 3 tests it).
- Thin books are half the problem: P0's book walk paid 6 c over mid ($95 of its $109 loss); P1's limit at mid+3
  was refused 59 times in 84. Replaying the tape, a resting order fills 60-75 % of the time within 4 h, but the
  fills are the worse ones, leaving a few cents at best.
- Sonnet's judgment added about 2.6 c (not significant) and its probabilities tracked the price, so the
  +5-point margin produced almost no trades.
- Moves "explained later" by public news (+6.5 c, n 28) were almost all scheduled public catalysts the move
  anticipated, not insiders.
- Cost: Sonnet doing its own web research ($0.21 a review) and three label passes per candidate were 90 % of
  the spend. Haiku 5.5 does the same research at a twentieth of the token price.

## Where the data is

mini-mac `~/archive/informed-pit-run2-RETIRED-2026-12-28/`: `data/` (the full data dir, 11 GB: `pit.db`,
`raw/`, `logs/`, `backups/`), `final-analysis-2026-12-28.txt` (the `analysis` CLI output at retirement),
`final-status.json`, `market-results-cache.json` (Kalshi results fetched for the brainstorm). The reproducible
analysis scripts are `scripts/analysis/run2_features.py` and `run2_maker_fills.py`. The user unit `informed-pit`
is stopped and disabled; run 3 reuses it.

This repo was developed with agentic assistance (Claude Fable 5.1) in accordance with BrightSign's agentic usage policy.
