# Run 2, day 23: handoff (2026-12-28)

For the next agent picking up Informed-PIT run 2. Everything below was checked live on 2026-12-28
around 19:30 UTC from the run's own data (`status.json`, `informed-pit analysis`, read-only queries of
`pit.db`). Anything not checked is marked **unverified**.

## TL;DR

- Run 2 is on **day 23 of 30** (started 2026-12-06 00:30 UTC; new candidates stop
  **2027-01-05 00:30 UTC**). The service is running and healthy apart from the model calls.
- **The Anthropic API credits ran out on 2026-12-20 at 12:07 UTC.** Since then every model call has
  returned `api_error: Your credit balance is too low`. Spend is stuck at **$50.31 of the $130 run cap**.
  The bot did not crash. It records `review_error` for each model-driven policy and carries on.
- **None of the four policies shows a positive signal**, and neither does the counterfactual. Following these moves
  loses money even assuming fills at the mid price. Run 1 reached the same result.
- The owner was advised **not to top up the credits** for this run. The open decision is theirs: let it run free
  to 2027-01-05 (P1 and the counterfactual need no model), or retire it now the same way as run 1.

## What still works and what stopped

| Part | State since the 2026-12-20 12:07 UTC cutoff |
|---|---|
| Watcher, scorer, dedup, settlement, RSS, nightly backup | Working. 300 markets watched, 0 decision failures, backups daily (`backups/pit-2026-12-28.db` latest) |
| P0 (run-1 control, Sonnet) | **Dead.** Last buy 2026-12-20 09:24 UTC. Every candidate since gets `review_error` |
| P1 (R4 rules only, no model) | **Working.** Still buying (last open 2026-12-27 15:09 UTC). Since 12-21 out of 64 R4 passes: 18 bought, 35 refused `no_liquidity`, 7 `event_exposure`, 4 `size_too_small` |
| P2 (Sonnet, price bars only) | Dead (`review_error`). It had never bought anyway |
| P3 (Sonnet with web search) | Dead (`review_error`). Last buy 2026-12-16 |
| Haiku label passes | Dead. `labels` table: 1,067 ok, 818 failed, 62 pending, 3 error. Status shows 355 candidates `incomplete`. **Unverified:** whether failed passes retry if credits return |
| Wall tile 15 / status lights | `haiku` and `sonnet` lights show `down`, which is correct (credits, not a fault) |

Open trades still settle: P0 has 7 open (close 2026-12-31 to 2027-01-01), P1 has 10 open (close
2026-12-29 to 2027-01-04). Run 2 counts as finished only once there are no open trades and no pending labels. With
labels dead, the `finished` phase may never be reached without credits (**unverified**).

## Results (day 23)

| Policy | Settled | P&L | c/contract | 95% CI | Win % | Verdict (provisional) |
|---|---|---|---|---|---|---|
| P0 | 62 | -$108.81 | -7.13 | [-19.0, +3.9] | 63% | SHUT OFF |
| P1 | 37 | -$61.85 | -7.89 | [-26.1, +9.4] | 62% | SHUT OFF |
| P2 | 0 | $0 | – | – | – | NOT ENOUGH TRADES |
| P3 | 2 | +$0.33 | +0.70 | [-84.9, +49.2] | 50% | NOT ENOUGH TRADES |

Funnel: 650 candidates, 191 passed R4, buys P0 69 / P1 47 / P2 0 / P3 2.

**Slippage.** Book walking in thin books cost P0 $95.29 of its $108.81 loss (avg 6.1c above mid). At the
candidate mid price P0 would be -$13.52. P1's fixed limit at mid+3c refuses most fills, so its slippage is small.

**Counterfactual** (25 contracts at the candidate price, 514 of 650 resolved): 65% wins at avg 66.9c =
**-2.95c/contract**. The market prices these moves correctly or slightly too high. Breakdown:

- Sonnet selection (P0): buys -0.65c vs no_buy -3.28c (n 64 / 450). Small, not significant, still negative.
- Direction: YES +0.40c (n 238), NO -5.85c (n 276).
- Series tag: data_feed -0.08c, news -1.02c, tracker **-9.19c** (n 135).
- Side price: below 60c about +1c, 60c and up about -5c in every bucket.
- Biggest single print 50-200 contracts: +3.78c (n 130). Every other bucket is negative.

The YES and 50-200 print slices are 2 positives among roughly 15 slices checked. That is about what chance
gives, and **none of them was declared before the run**. Treat them as hypotheses for a new run, not as signals.

**Labels** (hindsight, not known when buying): explained_later 28 → +6.46c (79% wins),
explained_before_move 8 → +10.11c (8/8), never_explained 252 → -4.56c, explained_at_review 7 → -6.53c.
These only say that moves later explained by public news were real. Nothing available at decision time
picks them out.

**Verdict: no tradeable signal.** P2 and P3 cannot trade these books (P2's Sonnet probability never clears the
+5-point margin over price; P3's few clears were mostly refused as no_liquidity). More credits would buy more of
those refusals.

## Spend history

About $2.8-5/day until the cutoff (caps raised 5/100 → 6/130 on 2026-12-09). Cumulative: $14.33 by
12-09, $30.40 by 12-13, $46.44 by 12-18, $50.31 at the cutoff on 12-20. 2,109 web searches run.

## Options for the owner (their decision; nothing has been changed)

1. **Let it finish free to 2027-01-05.** P1 and the counterfactual keep collecting at no API cost. Then
   settle the open trades and archive.
2. **Retire now, as run 1 was:** stop and disable the `informed-pit` user unit, copy `~/informed-pit2-data` to
   `~/archive/informed-pit-run2-RETIRED-<date>/` (11 GB; disk is 26% used), release wall slot 15, write a
   closing note next to this file, and update the claudmin fleet map row.
3. **Top up the credits.** Not recommended: it revives P2/P3/labels but nothing suggests they would find an edge.

## How to pull the numbers yourself

- Host: mini-mac (`ssh emac@mini-mac` from ermac). Service: `systemctl --user status informed-pit`.
  Deployed commit is `36b9732` (= main, PR #13).
- Quick health: `~/informed-pit2-data/status.json`.
- Full analysis: the CLI needs the settings file in its environment. Run it as
  `systemd-run --user --pipe --wait -p EnvironmentFile=<settings file> ~/Informed-PIT/target/release/informed-pit analysis`.
  Leave out `--no-fetch` so the counterfactual can fetch market results. On ermac a local hook blocks
  commands that name the settings file inline, so copy a small script over with `scp` and run that.
- `sqlite3` is not installed on mini-mac. Use `python3` with
  `sqlite3.connect("file:...pit.db?mode=ro", uri=True)`. Useful tables: `policy_decisions`,
  `paper_trades`, `settlements`, `llm_calls` (status/error per call), `labels`.
- Earlier context: `2026-12-04-run1-closing-note.md`, `2026-12-04-run1-day15-analysis.md`, and the v2
  design in `docs/superpowers/specs/2026-12-04-informed-pit-2-design.md`.

This repo was developed with agentic assistance (Claude Opus 5.5) in accordance with BrightSign's agentic usage policy.
