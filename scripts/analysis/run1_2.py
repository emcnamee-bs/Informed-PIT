# Run-1 analysis (2026-12-04). On mini-mac: PIT_DATA=~/informed-pit-data python3 -I scripts/analysis/run1_2.py  (fetches Kalshi results, ~3 min)
import os
PIT_DB = os.path.join(os.environ.get("PIT_DATA", os.path.expanduser("~/informed-pit-data")), "pit.db")
import sqlite3, json, collections, statistics, time, urllib.request, sys, re
c = sqlite3.connect(f"file:{PIT_DB}?mode=ro", uri=True)
c.row_factory = sqlite3.Row
def q(sql, *a): return c.execute(sql, a).fetchall()
def p(t): print("\n### " + t, flush=True)

# ---- candidate master list: best member ticker per candidate
cands = {}
for r in q("""select c.id, c.event_ticker, c.direction, c.move_start_ts, c.created_ts, c.score, c.from_c, c.best_to_c, c.status, c.reason,
                 cm.ticker, cm.score_json, m.category, m.close_ts, m.title
              from candidates c join candidate_markets cm on cm.candidate_id=c.id left join markets m on m.ticker=cm.ticker"""):
    j = json.loads(r['score_json'])
    cur = cands.get(r['id'])
    if cur is None or j['total'] > cur['total']:
        cands[r['id']] = dict(id=r['id'], event=r['event_ticker'], dir=r['direction'], ms=r['move_start_ts'], cts=r['created_ts'],
            score=r['score'], from_c=j['from_c'], to_c=j['to_c'], status=r['status'], reason=r['reason'], ticker=r['ticker'],
            total=j['total'], window=j['window_min'], z=j['move_z'], wt=j['window_trades'], cat=r['category'], close=r['close_ts'], title=r['title'])
sonnet = {r['candidate_id']: dict(r) for r in q("select candidate_id, decision, final_buy, final_reason, reasoning from sonnet_reviews")}
trades = {r['candidate_id']: dict(r) for r in q("select t.candidate_id, t.ticker, t.side, t.avg_price_c, t.contracts, t.cost_c, t.fee_c, s.result, s.pnl_c from paper_trades t left join settlements s on s.trade_id=t.id")}

# ---- Kalshi results for every candidate ticker
tickers = sorted({v['ticker'] for v in cands.values()})
res = {}
p(f"fetching kalshi results for {len(tickers)} tickers")
for i,t in enumerate(tickers):
    try:
        req = urllib.request.Request(f"https://api.elections.kalshi.com/trade-api/v2/markets/{t}", headers={"User-Agent":"informed-pit-analysis/1.0"})
        with urllib.request.urlopen(req, timeout=15) as f:
            m = json.load(f)['market']
        res[t] = (m.get('status'), m.get('result') or '', m.get('last_price'), m.get('close_time'))
    except Exception as e:
        res[t] = ('err', str(e)[:60], None, None)
    time.sleep(0.4)
print("statuses:", collections.Counter(v[0] for v in res.values()))
print("results:", collections.Counter(v[1] for v in res.values()))

# ---- counterfactual: direction at to_c, 25 contracts, no slippage, settled only
def side_px(d, to_c): return to_c if d=='yes' else 100-to_c
def fee(n, px):  # kalshi taker fee approx 0.07 * n * p*(1-p) rounded up to cent
    import math
    pr = px/100.0
    return math.ceil(0.07*n*pr*(1-pr)*100)
rows=[]
for v in cands.values():
    st, r, last, ct = res.get(v['ticker'], ('?','',None,None))
    v['kstatus']=st; v['result']=r
    sv = sonnet.get(v['id'], {})
    v['sonnet']=sv.get('decision'); v['final_reason']=sv.get('final_reason')
    if r in ('yes','no'):
        px = side_px(v['dir'], v['to_c'])
        win = (r == v['dir'])
        pnl = (25*100 if win else 0) - 25*px - fee(25, px)
        v['cf_win']=win; v['cf_pnl']=pnl; v['px']=px
        rows.append(v)
p(f"candidates with yes/no result: {len(rows)} of {len(cands)}")
def summarize(label, sub):
    if not sub: print(label, "n=0"); return
    w=sum(1 for v in sub if v['cf_win']); pnl=sum(v['cf_pnl'] for v in sub)
    print(f"{label:48s} n={len(sub):3d} wins={w:3d} ({100*w/len(sub):4.0f}%) cf_pnl=${pnl/100:8.2f} per_contract={pnl/(25*len(sub)):6.2f}c avg_px={statistics.mean(v['px'] for v in sub):5.1f}")
summarize("ALL candidates (buy every one at to_c)", rows)
summarize("  sonnet=buy", [v for v in rows if v['sonnet']=='buy'])
summarize("  sonnet=no_buy", [v for v in rows if v['sonnet']=='no_buy'])
summarize("  actually bought", [v for v in rows if v['status']=='bought'])
summarize("  blocked by one-open-per-event", [v for v in rows if v['reason']=='paper_event_has_open_trade'])
summarize("  no_liquidity", [v for v in rows if v['reason']=='paper_no_liquidity'])
p("by direction")
for d in ('yes','no'):
    summarize(f"  dir={d}", [v for v in rows if v['dir']==d])
    summarize(f"    dir={d} sonnet=buy", [v for v in rows if v['dir']==d and v['sonnet']=='buy'])
p("by category")
for cat in sorted({v['cat'] for v in rows}, key=str):
    summarize(f"  {cat}", [v for v in rows if v['cat']==cat])
    summarize(f"    sonnet=buy", [v for v in rows if v['cat']==cat and v['sonnet']=='buy'])
p("by side price at candidate (px bucket)")
for lo,hi in ((0,40),(40,60),(60,75),(75,85),(85,101)):
    summarize(f"  px {lo}-{hi}", [v for v in rows if lo<=v['px']<hi])
    summarize(f"    sonnet=buy", [v for v in rows if lo<=v['px']<hi and v['sonnet']=='buy'])
p("by score bucket")
for lo,hi in ((80,85),(85,90),(90,95),(95,101)):
    summarize(f"  score {lo}-{hi}", [v for v in rows if lo<=v['score']<hi])
p("by move size (abs cents)")
for lo,hi in ((0,10),(10,15),(15,25),(25,101)):
    summarize(f"  move {lo}-{hi}c", [v for v in rows if lo<=abs(v['to_c']-v['from_c'])<hi])
p("by window_trades (taker contracts in window)")
for lo,hi in ((0,50),(50,200),(200,1000),(1000,10**9)):
    summarize(f"  trades {lo}-{hi}", [v for v in rows if lo<=v['wt']<hi])
p("by hours from candidate to close")
for lo,hi in ((0,12),(12,48),(48,120),(120,10**6)):
    summarize(f"  {lo}-{hi}h", [v for v in rows if v['close'] and lo<=(v['close']-v['cts'])/3600<hi])
p("by series prefix (top 15 by n)")
def series(t): return t.split('-')[0]
cnt = collections.Counter(series(v['ticker']) for v in rows)
for s,n in cnt.most_common(18):
    summarize(f"  {s}", [v for v in rows if series(v['ticker'])==s])

# ---- order-flow concentration in the move window, from trades table
p("order-flow concentration (trades in [move_start, created]) vs outcome")
for v in rows:
    tr = q("select count, taker_side, yes_price_c from trades where ticker=? and ts>=? and ts<=? order by ts", v['ticker'], v['ms']-60, v['cts'])
    n=len(tr); tot=sum(t['count'] for t in tr); mx=max((t['count'] for t in tr), default=0)
    v['n_tr']=n; v['tot']=tot; v['top_share']= (mx/tot if tot else 0); v['max_tr']=mx
for lo,hi in ((0,5),(5,15),(15,50),(50,10**9)):
    summarize(f"  n_trades {lo}-{hi}", [v for v in rows if lo<=v['n_tr']<hi])
for lo,hi in ((0,0.3),(0.3,0.6),(0.6,0.9),(0.9,1.01)):
    summarize(f"  top_trade_share {lo}-{hi}", [v for v in rows if lo<=v['top_share']<hi])
for lo,hi in ((0,50),(50,200),(200,1000),(1000,10**9)):
    summarize(f"  max_single_trade {lo}-{hi}", [v for v in rows if lo<=v['max_tr']<hi])

# ---- continuation from snapshots: mid at +1h, +6h, +24h after creation (direction-adjusted change)
p("continuation after candidate (mid change in move direction, cents), settled+open")
def mid_at(t, ts):
    r = q("select mid_c from snapshots where ticker=? and ts<=? and ts>?  order by ts desc limit 1", t, ts, ts-900)
    return r[0][0] if r and r[0][0] is not None else None
cont = collections.defaultdict(list)
for v in cands.values():
    m0 = mid_at(v['ticker'], v['cts'])
    if m0 is None: continue
    for h in (1,6,24,72):
        m = mid_at(v['ticker'], v['cts']+h*3600)
        if m is None: continue
        d = (m-m0) if v['dir']=='yes' else (m0-m)
        cont[h].append(d)
for h,vals in sorted(cont.items()):
    vals=sorted(vals); n=len(vals)
    print(f"  +{h:2d}h n={n} mean={statistics.mean(vals):6.2f} median={vals[n//2]:6.1f} p25={vals[n//4]:6.1f} p75={vals[3*n//4]:6.1f} share_continued={100*sum(1 for x in vals if x>0)/n:4.0f}% share_reverted={100*sum(1 for x in vals if x<0)/n:4.0f}%")

# ---- actual trades: actual pnl vs no-slippage pnl
p("actual trades: actual pnl vs pnl at candidate price (no slippage)")
act=0; cf=0
for v in rows:
    if v['status']=='bought' and v['id'] in trades and trades[v['id']]['pnl_c'] is not None:
        act+=trades[v['id']]['pnl_c']; cf+=v['cf_pnl']
print(f"  actual=${act/100:.2f}  no_slippage=${cf/100:.2f}")

# ---- Sonnet reasoning samples
p("Sonnet NO_BUY reasons (sample 14, with kalshi result vs direction)")
nb=[v for v in rows if v['sonnet']=='no_buy']
for v in nb[::max(1,len(nb)//14)][:14]:
    print(f"- #{v['id']} {v['ticker']} {v['dir']} {v['from_c']}->{v['to_c']} res={v['result']} win={v['cf_win']}: {sonnet[v['id']]['reasoning'][:330]}")
p("Sonnet BUY reasons (sample 10)")
bb=[v for v in rows if v['sonnet']=='buy']
for v in bb[::max(1,len(bb)//10)][:10]:
    print(f"- #{v['id']} {v['ticker']} {v['dir']} {v['from_c']}->{v['to_c']} res={v['result']} win={v['cf_win']}: {sonnet[v['id']]['reasoning'][:330]}")
p("no_buy reason keyword counts")
kw = collections.Counter()
for v in cands.values():
    s=sonnet.get(v['id']); 
    if not s or s['decision']!='no_buy': continue
    t=s['reasoning'].lower()
    for k in ('no news','no article','no public','thin','illiquid','liquidity','few contracts','small','single trade','one trade','room','already','priced','retrace','revers','scheduled','data release','announce','deadline','noise','market maker','spread','wide','coverage','search fail','cannot verify','unverif','explain'):
        if k in t: kw[k]+=1
print(dict(kw.most_common()))

# ---- all candidates listing compact for later reference
p("per-candidate compact table (id,ticker,dir,from,to,score,sonnet,status,result,cf_pnl,n_tr,top_share)")
for v in sorted(rows, key=lambda v: v['id']):
    print(f"{v['id']:4d} {v['ticker']:34s} {v['dir']:3s} {v['from_c']:3.0f}->{v['to_c']:3.0f} s={v['score']:5.1f} son={str(v['sonnet']):6s} st={v['status']:7s} res={v['result']:3s} cf={v['cf_pnl']:6d} ntr={v['n_tr']:3d} top={v['top_share']:.2f} wt={v['wt']}")
