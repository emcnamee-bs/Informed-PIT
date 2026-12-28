# Run-2 resting-order (maker) fill replay from the trade tape. Run on mini-mac after run2_features.py: python3 -I scripts/analysis/run2_maker_fills.py
# Reads the run-2 archive ~/archive/informed-pit-run2-RETIRED-2026-12-28/data/pit.db read-only. Written 2026-12-28 for the run-3 brainstorm.
import sqlite3, json, math, os
c = sqlite3.connect("file:/home/emac/archive/informed-pit-run2-RETIRED-2026-12-28/data/pit.db?mode=ro", uri=True)
res = json.load(open("/tmp/pit3_results.json"))
for tk, r in c.execute("select p.ticker, s.result from settlements s join paper_trades p on p.id=s.trade_id"):
    if r in ("yes","no"): res.setdefault(tk, r)
tags = dict(c.execute("select id, coalesce(series_tag,'') from candidates"))
closets = dict(c.execute("select ticker, close_ts from markets"))
decs = list(c.execute("select candidate_id, ts, side, ticker, side_mid_c, decision, reason from policy_decisions where policy='P1' and prefilter_ok=1 and side_mid_c is not null and ticker is not null"))
print("P1 R4-pass decisions with a side mid:", len(decs))
def sim(limit_off, wait_min, pred=lambda d: True, taker_only=False):
    n=fills=0; pnl=0; wins=0
    for cid, ts, side, tk, mid, dec, reason in decs:
        if tk not in res or not pred((cid,ts,side,tk,mid)): continue
        n += 1
        limit = mid + limit_off
        # a resting bid at `limit` on our side fills if a trade prints at or below it on our side (conservative: strictly through)
        q = "select yes_price_c, count, taker_side from trades where ticker=? and ts>? and ts<=? order by ts"
        filled = False
        for yp, cnt, taker in c.execute(q, (tk, ts, ts + wait_min*60)):
            sp = yp if side == "yes" else 100 - yp
            if sp <= limit:  # someone sold at/below our bid on our side
                filled = True; break
        if not filled: continue
        fills += 1
        win = res[tk] == side
        fee = math.ceil(7*limit*(100-limit)/10000)
        pnl += ((100-limit) if win else -limit) - fee; wins += win
    return n, fills, (pnl/fills if fills else 0), (100*wins/fills if fills else 0)
print(f"{'rule':<40}{'limit':>7}{'wait':>6}{'n':>5}{'fills':>6}{'fill%':>6}{'win%':>6}{'c/ct':>7}")
rules = {"R4 (as run)": lambda d: True,
         "price<60, not tracker": lambda d: d[4] < 60 and tags[d[0]] != "tracker",
         "h2c>=24h, price<60, not tracker": lambda d: d[4] < 60 and tags[d[0]] != "tracker" and (closets.get(d[3],0)-d[1]) >= 86400}
for name, pred in rules.items():
    for off in (-2, 0, 3):
        for wait in (15, 60, 240):
            n, f, p, w = sim(off, wait, pred)
            print(f"{name:<40}{off:>+7}{wait:>6}{n:>5}{f:>6}{100*f/max(1,n):>6.0f}{w:>6.0f}{p:>+7.2f}")
# how many R4 passes had any trade at all in the next hour, and median prints
