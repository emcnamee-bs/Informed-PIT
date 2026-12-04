# Run-1 analysis scripts

Ad hoc analysis of the first 30-day run, written on day 15 (2026-12-04). Findings and the run-2 plan:
`docs/analysis/2026-12-04-run1-day15-analysis.md`.

All four read `pit.db` read-only (`PIT_DATA`, default `~/informed-pit-data`) and print to stdout. Run them on
mini-mac with `python3 -I`; scripts 2 and 4 also fetch every candidate market's result from Kalshi's public API
(about 3 minutes at 0.4 s per request, no key).

| Script | What it prints |
|---|---|
| `run1_1.py` | funnel counts, score-part saturation, article / Haiku / Sonnet / LLM-call aggregates, every paper trade, slippage, fees |
| `run1_2.py` | counterfactual P&L at the candidate mid for all settled candidates (by Sonnet decision, direction, category, price, score, move, order flow, time to close), continuation at +1/6/24/72 h, Sonnet reason samples, per-candidate table |
| `run1_3.py` | phrase and search diagnostics, article timing histogram, blocked domains, candidates per hour and day, universe makeup, open-trade marks |
| `run1_4.py` | simple rule filters with a first-half / second-half split, fee formula check |
