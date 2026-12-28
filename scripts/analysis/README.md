# Analysis scripts

Ad hoc, read-only Python over a run's `pit.db`; each prints to stdout. Run them on mini-mac with `python3 -I`.
The in-binary `informed-pit analysis` covers the live run; these scripts answer the one-off questions that
shaped the next run.

## Run 2 (retired 2026-12-28, day 23)

Findings: `docs/analysis/2026-12-28-run2-day23-handoff.md`, the closing note
`docs/analysis/2026-12-28-run2-closing-note.md` and the run-3 brainstorm
`docs/superpowers/specs/2026-12-28-informed-pit-3-brainstorm.md`.

Both scripts open the run-2 database by an absolute path under the mini-mac home directory,
`.../informed-pit2-data/pit.db` (the live data dir at the time they were written). That directory is gone: the run-2 data lives read-only in
`~/archive/informed-pit-run2-RETIRED-2026-12-28/data/pit.db` on mini-mac (next to `final-analysis-2026-12-28.txt`,
`final-status.json` and `market-results-cache.json`), so edit the `sqlite3.connect(...)` line to that path
before running them. `run2_features.py` fetches the results of unsettled candidate markets from Kalshi's public API
(no key) and caches them in `/tmp/pit3_results.json`; `run2_maker_fills.py` reads that cache, so run it second.

| Script | What it prints |
|---|---|
| `run2_features.py` | counterfactual P&L at the live side mid for every resolved candidate (fees included) by side-price band, series tag, time to close, direction, print size and score; rule sets with a first-half / second-half split; a time-ordered and a 5-fold logistic check (no edge) |
| `run2_maker_fills.py` | replay of a resting order against the trade tape for the R4-pass decisions: fill rate and P&L by limit offset and wait time |

**The card table.** `dossier::RUN2_CARD` in `src/dossier.rs` (53 rows: side-price band x series tag x
time-to-close bucket, n, win %, c/contract at mid after taker fees; cells with n under 8 left out) is the same
run-2 counterfactual cut three ways. `run2_features.py` prints only the one-way cuts (`side price band`,
`series_tag`, `hours to close`) and `tag x price<60`; the three-way cells were computed the same way from the
archive for the run-3 plan and inlined as a constant (the script was not extended). The dossier and decision
prompts quote the candidate's cell from it (`dossier::card_for`, falling back from the cell to the band). If the
table is ever rebuilt, recompute from the archive and transcribe; a unit test in `src/dossier.rs` pins the row
count.

## Run 1 (retired 2026-12-04, day 16)

Findings and the run-2 plan: `docs/analysis/2026-12-04-run1-day15-analysis.md`; data read-only in
`~/archive/informed-pit-run1-RETIRED-2026-12-04/` on mini-mac. All four read `pit.db` through `PIT_DATA`
(default `~/informed-pit-data`, the run-1 path: point it at the archive). Scripts 2 and 4 also fetch every
candidate market's result from Kalshi's public API (about 3 minutes at 0.4 s per request, no key).

| Script | What it prints |
|---|---|
| `run1_1.py` | funnel counts, score-part saturation, article / Haiku / Sonnet / LLM-call aggregates, every paper trade, slippage, fees |
| `run1_2.py` | counterfactual P&L at the candidate mid for all settled candidates (by Sonnet decision, direction, category, price, score, move, order flow, time to close), continuation at +1/6/24/72 h, Sonnet reason samples, per-candidate table |
| `run1_3.py` | phrase and search diagnostics, article timing histogram, blocked domains, candidates per hour and day, universe makeup, open-trade marks |
| `run1_4.py` | simple rule filters with a first-half / second-half split, fee formula check |
