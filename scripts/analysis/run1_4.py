# Run-1 analysis (2026-12-04). On mini-mac: PIT_DATA=~/informed-pit-data python3 -I scripts/analysis/run1_4.py  (fetches Kalshi results, ~3 min)
import os
PIT_DB = os.path.join(os.environ.get("PIT_DATA", os.path.expanduser("~/informed-pit-data")), "pit.db")
import sqlite3, json, collections, statistics, time, urllib.request, math
c = sqlite3.connect(f"file:{PIT_DB}?mode=ro", uri=True); c.row_factory=sqlite3.Row
def q(s,*a): return c.execute(s,a).fetchall()
cands={}
for r in q("""select c.id,c.direction d,c.created_ts cts,c.move_start_ts ms,c.score,c.status,c.reason,cm.ticker,cm.score_json,m.category cat,m.close_ts close
 from candidates c join candidate_markets cm on cm.candidate_id=c.id left join markets m on m.ticker=cm.ticker"""):
    j=json.loads(r['score_json']); cur=cands.get(r['id'])
    if cur is None or j['total']>cur['total']:
        cands[r['id']]=dict(id=r['id'],d=r['d'],cts=r['cts'],ms=r['ms'],score=r['score'],status=r['status'],reason=r['reason'],ticker=r['ticker'],total=j['total'],to_c=j['to_c'],from_c=j['from_c'],wt=j['window_trades'],cat=r['cat'],close=r['close'])
son={r[0]:r[1] for r in q("select candidate_id, decision from sonnet_reviews")}
# cache results fetched earlier? refetch (fast enough)
res={}
for t in sorted({v['ticker'] for v in cands.values()}):
    try:
        with urllib.request.urlopen(urllib.request.Request(f"https://api.elections.kalshi.com/trade-api/v2/markets/{t}",headers={"User-Agent":"informed-pit-analysis/1.0"}),timeout=15) as f: res[t]=json.load(f)['market'].get('result') or ''
    except Exception as e: res[t]=''
    time.sleep(0.35)
def fee(n,px): pr=px/100; return math.ceil(0.07*n*pr*(1-pr)*100)
rows=[]
for v in cands.values():
    r=res.get(v['ticker'],'')
    if r not in ('yes','no'): continue
    px = v['to_c'] if v['d']=='yes' else 100-v['to_c']
    win = r==v['d']; v['px']=px; v['win']=win; v['pnl']=(2500 if win else 0)-25*px-fee(25,px)
    tr=q("select count from trades where ticker=? and ts>=? and ts<=?", v['ticker'], v['ms']-60, v['cts'])
    v['mx']=max((t[0] for t in tr),default=0); v['ntr']=len(tr)
    v['h']=(v['close']-v['cts'])/3600 if v['close'] else 999
    v['son']=son.get(v['id']); rows.append(v)
mid=sorted(x['id'] for x in rows)[len(rows)//2]
def S(label,f):
    out=[]
    for name,sub in (("all",rows),("1st",[x for x in rows if x['id']<mid]),("2nd",[x for x in rows if x['id']>=mid])):
        s=[x for x in sub if f(x)]
        if not s: out.append(f"{name}: n=0"); continue
        w=sum(x['win'] for x in s); pnl=sum(x['pnl'] for x in s)
        out.append(f"{name}: n={len(s):3d} win={100*w/len(s):3.0f}% pc={pnl/(25*len(s)):6.2f}c ${pnl/100:7.2f}")
    print(f"{label:58s} | "+" | ".join(out))
datafeed=lambda x: x['cat']=='Science and Technology'
print("per-contract cents (pc) at candidate mid, no slippage; split by candidate id (first/second half of run)")
S("baseline: all", lambda x: True)
S("sonnet buy", lambda x: x['son']=='buy')
S("R1 px 45-85", lambda x: 45<=x['px']<=85)
S("R2 R1 + not SciTech", lambda x: 45<=x['px']<=85 and not datafeed(x))
S("R3 R2 + >=12h to close", lambda x: 45<=x['px']<=85 and not datafeed(x) and x['h']>=12)
S("R4 R3 + max single print <1000", lambda x: 45<=x['px']<=85 and not datafeed(x) and x['h']>=12 and x['mx']<1000)
S("R4 + sonnet buy", lambda x: 45<=x['px']<=85 and not datafeed(x) and x['h']>=12 and x['mx']<1000 and x['son']=='buy')
S("R4 + sonnet no_buy", lambda x: 45<=x['px']<=85 and not datafeed(x) and x['h']>=12 and x['mx']<1000 and x['son']=='no_buy')
S("R3 + sonnet buy", lambda x: 45<=x['px']<=85 and not datafeed(x) and x['h']>=12 and x['son']=='buy')
S("dir NO only", lambda x: x['d']=='no')
S("dir NO + R3", lambda x: x['d']=='no' and 45<=x['px']<=85 and not datafeed(x) and x['h']>=12)
S("dir YES + R3", lambda x: x['d']=='yes' and 45<=x['px']<=85 and not datafeed(x) and x['h']>=12)
S("px 55-85 only", lambda x: 55<=x['px']<=85)
S("px 55-85 + not SciTech + >=12h", lambda x: 55<=x['px']<=85 and not datafeed(x) and x['h']>=12)
S("max print 200-1000 only", lambda x: 200<=x['mx']<1000)
S("score>=95", lambda x: x['score']>=95)
S("score 80-90", lambda x: 80<=x['score']<90)
print("\nSci&Tech series in candidates:", collections.Counter(x['ticker'].split('-')[0] for x in rows if datafeed(x)).most_common())
print("fee check: formula 0.07*n*p*(1-p) ceil vs stored:", [(r[0],r[1],fee(r[0],round(r[1]))) for r in q("select contracts, avg_price_c, fee_c from paper_trades limit 6")], [r[2] for r in q("select contracts, avg_price_c, fee_c from paper_trades limit 6")])
