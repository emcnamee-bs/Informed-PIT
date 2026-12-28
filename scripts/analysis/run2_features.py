# Run-2 feature cross-tabs, rule sets and a CV logistic check. Run on mini-mac: python3 -I scripts/analysis/run2_features.py
# Reads the run-2 archive ~/archive/informed-pit-run2-RETIRED-2026-12-28/data/pit.db read-only; caches Kalshi results in /tmp/pit3_results.json. Written 2026-12-28 for the run-3 brainstorm.
import sqlite3, json, os, math, random, time, urllib.request, datetime
c = sqlite3.connect("file:/home/emac/archive/informed-pit-run2-RETIRED-2026-12-28/data/pit.db?mode=ro", uri=True)
CACHE = "/tmp/pit3_results.json"
cache = json.load(open(CACHE)) if os.path.exists(CACHE) else {}
kv = dict(c.execute("select substr(key,8), value from kv where key like 'result:%'"))
cache.update(kv)
# settlements give results for traded tickers
for tk, res in c.execute("select p.ticker, s.result from settlements s join paper_trades p on p.id=s.trade_id"):
    if res in ("yes", "no"): cache.setdefault(tk, res)

cands = {}
for cid, direction, tag, created, score in c.execute("select id, direction, coalesce(series_tag,''), created_ts, score from candidates"):
    cands[cid] = dict(id=cid, dir=direction, tag=tag, created=created, score=score)
best = {}
for cid, tk, sj in c.execute("select candidate_id, ticker, score_json from candidate_markets"):
    f = json.loads(sj)
    if cid not in best or f.get("total", 0) > best[cid][1].get("total", 0): best[cid] = (tk, f)
mk = {r[0]: r for r in c.execute("select ticker, series_ticker, close_ts, volume from markets")}
sercat = dict(c.execute("select substr(key,17), value from kv where key like 'series_category:%'"))
# side mid at decision from P1 row
sidemid = dict(c.execute("select candidate_id, side_mid_c from policy_decisions where policy='P1' and side_mid_c is not null"))

need = [best[cid][0] for cid in cands if cid in best and best[cid][0] not in cache]
fetched = 0; failed = 0
for tk in need:
    try:
        req = urllib.request.Request(f"https://api.elections.kalshi.com/trade-api/v2/markets/{tk}", headers={"User-Agent": "pit-analysis"})
        m = json.load(urllib.request.urlopen(req, timeout=15)).get("market", {})
        r = m.get("result") or ""
        if r in ("yes", "no") or m.get("status") in ("finalized", "settled"):
            if r in ("yes", "no"): cache[tk] = r; fetched += 1
        time.sleep(0.12)
    except Exception as e:
        failed += 1
json.dump(cache, open(CACHE, "w"))
print(f"results: kv {len(kv)}, fetched now {fetched}, failed {failed}, total cached {len(cache)}")

rows = []
for cid, cd in cands.items():
    if cid not in best: continue
    tk, f = best[cid]
    res = cache.get(tk)
    if res not in ("yes", "no"): continue
    d = cd["dir"]
    to_c = f.get("to_c"); from_c = f.get("from_c")
    side_px = sidemid.get(cid) or (to_c if d == "yes" else 100 - to_c)
    win = (res == d)
    fee = math.ceil(7*side_px*(100-side_px)/10000)
    pnl = ((100 - side_px) if win else -side_px) - fee
    m = mk.get(tk)
    h2c = (m[2] - f.get("move_start_ts", cd["created"])) / 3600 if m and m[2] else None
    cat = sercat.get(m[1], "?") if m else "?"
    hr = datetime.datetime.utcfromtimestamp(cd["created"]).hour
    rows.append(dict(cid=cid, dir=d, tag=cd["tag"], score=cd["score"], side_px=side_px, win=win, pnl=pnl, created=cd["created"],
                     max_print=f.get("max_print", 0), move_pts=abs(f.get("move_pts", 0)), move_z=f.get("move_z", 0), vol_ratio=f.get("vol_ratio", 0),
                     n_prints=f.get("n_prints", 0), top_share=f.get("top_share", 0), window_min=f.get("window_min", 0), quiet_ratio=f.get("quiet_ratio", 0),
                     h2c=h2c, cat=cat, hr=hr, move_abs=abs((to_c or 0) - (from_c or 0))))
print(f"resolved candidates with features: {len(rows)}")

def table(name, keyf, rows=rows, minn=8):
    g = {}
    for r in rows: g.setdefault(keyf(r), []).append(r)
    print(f"\n== {name}")
    print(f"  {'bucket':<28}{'n':>5}{'win%':>6}{'c/ct':>8}{'avg_px':>8}")
    for k in sorted(g, key=lambda x: str(x)):
        rs = g[k]
        if len(rs) < minn: continue
        print(f"  {str(k):<28}{len(rs):>5}{100*sum(r['win'] for r in rs)/len(rs):>6.0f}{sum(r['pnl'] for r in rs)/len(rs):>8.2f}{sum(r['side_px'] for r in rs)/len(rs):>8.1f}")

def band(x, edges):
    for i, e in enumerate(edges):
        if x < e: return f"[{edges[i-1] if i else 0},{e})"
    return f"[{edges[-1]},inf)"

table("all", lambda r: "all")
table("series_tag", lambda r: r["tag"])
table("category", lambda r: r["cat"])
table("side price band", lambda r: band(r["side_px"], [40, 50, 60, 70, 80, 90]))
table("tag x price<60", lambda r: (r["tag"], "px<60" if r["side_px"] < 60 else "px>=60"))
table("direction x tag", lambda r: (r["dir"], r["tag"]))
table("hours to close", lambda r: band(r["h2c"] or 0, [6, 12, 24, 48, 96, 240]))
table("move_pts", lambda r: band(r["move_pts"], [3, 5, 8, 12, 20]))
table("move_abs (to-from)", lambda r: band(r["move_abs"], [3, 5, 8, 12, 20]))
table("move_z", lambda r: band(r["move_z"], [1, 2, 3, 5, 8]))
table("vol_ratio", lambda r: band(r["vol_ratio"], [5, 10, 20, 50, 200]))
table("max_print", lambda r: band(r["max_print"], [50, 100, 200, 500, 1000]))
table("n_prints", lambda r: band(r["n_prints"], [3, 5, 10, 20]))
table("top_share", lambda r: band(r["top_share"], [0.3, 0.5, 0.7, 0.9]))
table("window_min", lambda r: r["window_min"])
table("hour UTC", lambda r: band(r["hr"], [4, 8, 12, 16, 20]))
table("score", lambda r: band(r["score"], [80, 85, 90, 95]))
table("half of run (by time)", lambda r: "first" if r["created"] < 1797500000 else "second")

# candidate rule sets, with split-half check
def rule_eval(name, pred):
    rs = [r for r in rows if pred(r)]
    if not rs: print(f"  {name:<52} n=0"); return
    a = [r for r in rs if r["created"] < 1797500000]; b = [r for r in rs if r["created"] >= 1797500000]
    f = lambda xs: (f"{sum(r['pnl'] for r in xs)/len(xs):+.2f}" if xs else "  -  ")
    print(f"  {name:<52} n={len(rs):>4} win={100*sum(r['win'] for r in rs)/len(rs):>3.0f}% c/ct={f(rs)}  first={f(a)}(n{len(a)}) second={f(b)}(n{len(b)})")
print("\n== rule sets (c/contract at mid, FEES INCLUDED), split by run half")
rule_eval("R4 as run (45-85c, not data_feed, print<1000)", lambda r: 45 <= r["side_px"] <= 85 and r["tag"] != "data_feed" and r["max_print"] < 1000)
rule_eval("price<60", lambda r: r["side_px"] < 60)
rule_eval("price 30-60", lambda r: 30 <= r["side_px"] < 60)
rule_eval("price<60, not tracker", lambda r: r["side_px"] < 60 and r["tag"] != "tracker")
rule_eval("price<60, not tracker, print 50-1000", lambda r: r["side_px"] < 60 and r["tag"] != "tracker" and 50 <= r["max_print"] < 1000)
rule_eval("price 40-70, not tracker, print 50-1000", lambda r: 40 <= r["side_px"] < 70 and r["tag"] != "tracker" and 50 <= r["max_print"] < 1000)
rule_eval("not tracker, print 50-200", lambda r: r["tag"] != "tracker" and 50 <= r["max_print"] < 200)
rule_eval("yes direction, price<60", lambda r: r["dir"] == "yes" and r["side_px"] < 60)
rule_eval("yes direction, not tracker", lambda r: r["dir"] == "yes" and r["tag"] != "tracker")
rule_eval("h2c>=24h, price<60, not tracker", lambda r: (r["h2c"] or 0) >= 24 and r["side_px"] < 60 and r["tag"] != "tracker")
rule_eval("move_pts>=8, price<60", lambda r: r["move_pts"] >= 8 and r["side_px"] < 60)

# logistic regression, 5-fold CV, pure python
feats = ["side_px", "move_pts", "move_z", "vol_ratio", "max_print", "n_prints", "top_share", "h2c", "score", "quiet_ratio"]
def vec(r):
    v = [r["side_px"]/100, min(r["move_pts"], 30)/30, min(r["move_z"], 10)/10, math.log1p(r["vol_ratio"])/6, math.log1p(r["max_print"])/8, min(r["n_prints"], 30)/30, r["top_share"], math.log1p(r["h2c"] or 0)/6, r["score"]/100, r["quiet_ratio"],
         1.0 if r["dir"] == "yes" else 0.0, 1.0 if r["tag"] == "tracker" else 0.0, 1.0 if r["tag"] == "data_feed" else 0.0]
    return v
names = feats + ["dir_yes", "tracker", "data_feed"]
def train(rs, iters=600, lr=0.3, l2=0.02):
    w = [0.0]*(len(names)+1)
    for _ in range(iters):
        g = [0.0]*len(w)
        for r in rs:
            x = vec(r) + [1.0]
            z = sum(wi*xi for wi, xi in zip(w, x)); p = 1/(1+math.exp(-max(min(z, 30), -30)))
            e = p - (1.0 if r["win"] else 0.0)
            for i in range(len(w)): g[i] += e*x[i]
        for i in range(len(w)): w[i] -= lr*(g[i]/len(rs) + (l2*w[i] if i < len(names) else 0))
    return w
def prob(w, r):
    x = vec(r)+[1.0]; z = sum(wi*xi for wi, xi in zip(w, x)); return 1/(1+math.exp(-max(min(z, 30), -30)))
random.seed(7); idx = list(range(len(rows))); random.shuffle(idx)
folds = [idx[i::5] for i in range(5)]
oos = {}
for k in range(5):
    test = set(folds[k]); tr = [rows[i] for i in idx if i not in test]
    w = train(tr)
    for i in test: oos[i] = prob(w, rows[i])
tr=[r for r in rows if r["created"]<1797500000]; te=[r for r in rows if r["created"]>=1797500000]
wt=train(tr)
print("\n== logistic model TIME-ORDERED (fit first half n=%d, test second half n=%d), fees included"%(len(tr),len(te)))
for margin in (0.0,0.03,0.05,0.08):
    sel=[r for r in te if prob(wt,r)>=r["side_px"]/100+margin]
    print(f"  margin {margin:.2f}: n={len(sel):>4} win={100*sum(r['win'] for r in sel)/max(1,len(sel)):.0f}% c/ct={sum(r['pnl'] for r in sel)/max(1,len(sel)):+.2f}")
print("\n== logistic model (5-fold out-of-sample), fees included: buy when p_model >= price + margin")
for margin in (0.0, 0.03, 0.05, 0.08, 0.10):
    sel = [rows[i] for i in oos if oos[i] >= rows[i]["side_px"]/100 + margin]
    if sel: print(f"  margin {margin:.2f}: n={len(sel):>4} win={100*sum(r['win'] for r in sel)/len(sel):.0f}% c/ct={sum(r['pnl'] for r in sel)/len(sel):+.2f}")
    else: print(f"  margin {margin:.2f}: n=0")
wfull = train(rows)
print("  full-fit weights:", {n: round(x, 2) for n, x in zip(names+["bias"], wfull)})
# decile of model edge (p - price)
edges = sorted(((oos[i] - rows[i]["side_px"]/100), rows[i]) for i in oos)
print("  by out-of-sample model edge (p_model - price) quintile:")
q = len(edges)//5
for j in range(5):
    chunk = [r for _, r in edges[j*q:(j+1)*q]]
    print(f"    Q{j+1} edge {edges[j*q][0]:+.2f}..{edges[min((j+1)*q, len(edges))-1][0]:+.2f}: n={len(chunk)} win={100*sum(r['win'] for r in chunk)/len(chunk):.0f}% c/ct={sum(r['pnl'] for r in chunk)/len(chunk):+.2f}")
