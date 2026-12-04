# Run-1 analysis (2026-12-04). On mini-mac: PIT_DATA=~/informed-pit-data python3 -I scripts/analysis/run1_3.py
import os
PIT_DB = os.path.join(os.environ.get("PIT_DATA", os.path.expanduser("~/informed-pit-data")), "pit.db")
import sqlite3, json, collections, statistics
c = sqlite3.connect(f"file:{PIT_DB}?mode=ro", uri=True)
c.row_factory = sqlite3.Row
def q(sql, *a): return c.execute(sql, a).fetchall()
def p(t): print("\n### " + t, flush=True)
p("phrases: calls per candidate, accepted/rejected")
for r in q("select attempt, accepted, reject_reason, count(*) n from phrases group by 1,2,3 order by n desc limit 12"): print(dict(r))
for r in q("select n_calls, count(*) cands from (select candidate_id, count(*) n_calls from llm_calls where role='phrases' group by candidate_id) group by n_calls"): print(dict(r))
p("sample phrases for 3 candidates")
for cid in (39, 176, 217):
    ph=[r[0] for r in q("select phrase from phrases where candidate_id=? and accepted=1 order by id limit 50", cid)]
    t=q("select title from markets m join candidate_markets cm on cm.ticker=m.ticker where cm.candidate_id=? limit 1", cid)
    print(f"#{cid} {t[0][0] if t else '?'}: {ph[:25]}")
p("searches: per candidate, results")
for r in q("select source, ok, count(*) n, avg(n_results) avg_res, sum(n_results) tot from searches group by 1,2"): print(dict(r))
for r in q("select avg(n) from (select candidate_id, count(*) n from searches group by candidate_id)"): print("avg searches/cand", r[0])
p("sample search queries for cand 217")
for r in q("select query, n_results from searches where candidate_id=217 limit 12"): print(dict(r))
p("article timing: publish_ts relative to move_start for articles with a time (minutes), histogram")
h=collections.Counter()
for r in q("select a.publish_ts - c.move_start_ts d from articles a join candidates c on c.id=a.candidate_id where a.publish_ts is not null"):
    m=r[0]/60
    b = '<-24h' if m<-1440 else '-24h..-6h' if m<-360 else '-6h..-1h' if m<-60 else '-1h..-15m' if m<-15 else 'WINDOW' if m<=25 else '+25m..+6h' if m<360 else '>+6h'
    h[b]+=1
print(dict(h))
p("articles: domains of fetch_failed 403/401 (top 12)")
import urllib.parse
d=collections.Counter()
for r in q("select coalesce(resolved_url,url) u from articles where decision='fetch_failed'"):
    try: d[urllib.parse.urlparse(r[0]).netloc]+=1
    except: pass
print(d.most_common(12))
p("articles no_time: domains (top 12)")
d=collections.Counter()
for r in q("select coalesce(resolved_url,url) u from articles where decision='no_time'"):
    try: d[urllib.parse.urlparse(r[0]).netloc]+=1
    except: pass
print(d.most_common(12))
p("candidates per UTC hour of creation")
h=collections.Counter()
for r in q("select created_ts from candidates"): h[(r[0]%86400)//3600]+=1
print(sorted(h.items()))
p("candidates per day + bought per day")
for r in q("select date(created_ts,'unixepoch') d, count(*) n, sum(status='bought') b, sum(reason='paper_event_has_open_trade') blocked from candidates group by d"): print(dict(r))
p("dedup_suppressed / joined counts (events)")
for r in q("select kind, count(*) n from events where kind in ('dedup_suppressed','candidate_joined','candidate_new','daily_cap_skipped','paper_refused','sonnet_disagrees') group by kind"): print(dict(r))
p("void trade 12 settlement row")
for r in q("select * from settlements where trade_id=12"): print(dict(r))
p("timing: candidate created -> decision (seconds) distribution")
v=sorted([r[0] for r in q("select s.ts - c.created_ts from sonnet_reviews s join candidates c on c.id=s.candidate_id")])
print("n",len(v),"p10",v[len(v)//10],"p50",v[len(v)//2],"p90",v[int(len(v)*.9)],"max",v[-1])
p("sonnet: full request sample size for one review (chars) and one full prompt excerpt")
r=q("select length(request_json) l, request_json from llm_calls where role='sonnet_review' order by id desc limit 1")[0]
print("chars", r[0]); j=json.loads(r[1]); print(j['messages'][0]['content'][:2500])
p("markets in universe by category now")
for r in q("select category, count(*) n from markets where active=1 group by category order by n desc"): print(dict(r))
p("universe: series prefixes active (top 25)")
cnt=collections.Counter(r[0].split('-')[0] for r in q("select ticker from markets where active=1"))
print(cnt.most_common(25))
p("open trades mark to market")
for r in q("select t.id, t.ticker, t.side, t.avg_price_c, t.contracts, (select mid_c from snapshots s where s.ticker=t.ticker order by ts desc limit 1) mid from paper_trades t where status='open'"): print(dict(r))
