# Run-1 analysis (2026-12-04). On mini-mac: PIT_DATA=~/informed-pit-data python3 -I scripts/analysis/run1_1.py
import os
PIT_DB = os.path.join(os.environ.get("PIT_DATA", os.path.expanduser("~/informed-pit-data")), "pit.db")
import sqlite3, json, collections, statistics, sys
c = sqlite3.connect(f"file:{PIT_DB}?mode=ro", uri=True)
c.row_factory = sqlite3.Row
def q(sql, *a): return c.execute(sql, a).fetchall()
def p(title): print("\n### " + title)

p("run window")
for r in q("select key, value from kv where key like 'run_%' or key like '%pause%'"): print(dict(r))

p("candidates by status")
for r in q("select status, count(*) n from candidates group by status order by n desc"): print(dict(r))
p("candidates by reason (no_buy/stale/failed)")
for r in q("select status, reason, count(*) n from candidates where status in ('no_buy','stale','failed','cap_skipped') group by status, reason order by n desc"): print(dict(r))

p("candidate score parts (from candidate_markets score_json, first member)")
parts = collections.defaultdict(list)
rows = q("select c.id, c.status, c.score, c.direction, c.from_c, c.best_to_c, cm.score_json from candidates c join candidate_markets cm on cm.candidate_id=c.id")
seen=set()
for r in rows:
    if r['id'] in seen: continue
    seen.add(r['id'])
    j = json.loads(r['score_json'])
    for k in ('move_pts','volume_pts','onesided_pts','quiet_pts','window_min','move_z','vol_ratio','onesided','quiet_ratio','window_trades'):
        parts[k].append(j.get(k) or 0)
    parts['abs_move_c'].append(abs((j.get('to_c') or 0)-(j.get('from_c') or 0)))
for k,v in parts.items():
    v2=sorted(v); n=len(v2)
    print(f"{k:14s} n={n} mean={statistics.mean(v2):.2f} p10={v2[int(n*.1)]:.2f} p50={v2[n//2]:.2f} p90={v2[int(n*.9)]:.2f} zeros={sum(1 for x in v2 if x==0)}")

p("candidates: move_pts==0 count vs >0")
print(q("select sum(case when json_extract(cm.score_json,'$.move_pts')=0 then 1 else 0 end) zero_move, count(*) n from candidates c join candidate_markets cm on cm.candidate_id=c.id group by c.id having 1 limit 0"))
z=0;nz=0
for r in rows:
    pass
mv=[json.loads(r['score_json']).get('move_pts',0) for r in rows]
print("members total", len(mv), "move_pts==0:", sum(1 for x in mv if x==0), "move_pts>=10:", sum(1 for x in mv if x>=10))

p("all stored scores >=40: part saturation in 70-80 band (sample 20000)")
sat = collections.Counter()
n=0
for r in q("select parts_json from scores where score>=70 and score<80 limit 20000"):
    j=json.loads(r['parts_json']); n+=1
    sat['move0'] += j['move_pts']==0
    sat['vol25'] += j['volume_pts']>=24.99
    sat['one25'] += j['onesided_pts']>=24.99
    sat['quiet25'] += j['quiet_pts']>=24.99
print(n, dict(sat))

p("scores >=80 by n_trades bucket + abs move")
for r in q("select case when n_trades<10 then '<10' when n_trades<50 then '10-49' when n_trades<200 then '50-199' else '200+' end b, count(*) n, avg(abs(to_c-from_c)) mv from scores where score>=80 group by b"): print(dict(r))

p("articles overall")
for r in q("select count(*) n, sum(in_window) in_win, sum(text_unavailable) no_text, sum(publish_ts is null) no_time from articles"): print(dict(r))
for r in q("select time_source, count(*) n from articles group by time_source order by n desc"): print(dict(r))
for r in q("select decision, reason, count(*) n from articles group by decision, reason order by n desc limit 15"): print(dict(r))
p("articles per candidate (kept/in_window)")
for r in q("select avg(n) avg_total, avg(w) avg_in_win, sum(w=0) cands_zero_in_win, count(*) cands from (select candidate_id, count(*) n, sum(coalesce(in_window,0)) w from articles group by candidate_id)"): print(dict(r))
p("candidates with zero articles at all")
print(q("select count(*) from candidates c where status in ('bought','no_buy','unexplained','explained') and not exists (select 1 from articles a where a.candidate_id=c.id)")[0][0])

p("haiku verdicts")
for r in q("select status, count(*) n from haiku_verdicts group by status"): print(dict(r))
for r in q("select relevant, points_to, strength, explains_move, count(*) n from haiku_verdicts where status='ok' group by relevant, points_to, strength, explains_move order by n desc"): print(dict(r))
p("haiku verdicts on in-window articles only")
for r in q("select h.relevant, h.explains_move, count(*) n from haiku_verdicts h join articles a on a.id=h.article_id where a.in_window=1 group by 1,2"): print(dict(r))
p("quote checks")
for r in q("select found, count(*) n from quote_checks group by found"): print(dict(r))

p("sonnet reviews")
for r in q("select branch, decision, hallucination_found, explained_by_public_info, final_buy, count(*) n from sonnet_reviews group by 1,2,3,4,5 order by n desc"): print(dict(r))
for r in q("select final_reason, count(*) n from sonnet_reviews group by final_reason order by n desc"): print(dict(r))
p("sonnet side vs candidate direction")
for r in q("select s.decision, (s.side=c.direction) agree, count(*) n from sonnet_reviews s join candidates c on c.id=s.candidate_id group by 1,2"): print(dict(r))

p("llm calls by role/model")
for r in q("select role, model_requested, model_used, status, count(*) n, sum(input_tokens) tin, sum(output_tokens) tout, round(sum(cost_usd),4) usd, round(avg(latency_ms)) ms, round(avg(input_tokens)) avg_in, round(avg(output_tokens)) avg_out, max(input_tokens) max_in, max(output_tokens) max_out from llm_calls group by 1,2,3,4 order by usd desc"): print(dict(r))
p("llm cost per candidate (investigated)")
for r in q("select round(avg(u),4) avg_usd, max(u) max_usd, min(u) min_usd from (select candidate_id, sum(cost_usd) u from llm_calls where candidate_id is not null group by candidate_id)"): print(dict(r))
p("sonnet output tokens distribution")
v=sorted([r[0] for r in q("select output_tokens from llm_calls where role='sonnet_review' and output_tokens is not null")])
if v: print("n",len(v),"p10",v[len(v)//10],"p50",v[len(v)//2],"p90",v[int(len(v)*.9)],"max",v[-1])
v=sorted([r[0] for r in q("select input_tokens from llm_calls where role='sonnet_review' and input_tokens is not null")])
if v: print("input n",len(v),"p10",v[len(v)//10],"p50",v[len(v)//2],"p90",v[int(len(v)*.9)],"max",v[-1])

p("errors by source")
for r in q("select source, count(*) n from errors group by source order by n desc limit 15"): print(dict(r))

p("paper trades, all")
for r in q("""select t.id, t.candidate_id cid, t.ticker, t.side, t.contracts n, t.avg_price_c px, t.cost_c, t.fee_c, t.status,
  s.result, s.pnl_c, c.score, c.from_c, c.best_to_c, c.direction, c.move_start_ts, t.opened_ts, t.close_ts, m.category,
  (t.opened_ts - c.move_start_ts)/60 min_after_move, (t.close_ts - t.opened_ts)/3600 hrs_to_close
  from paper_trades t join candidates c on c.id=t.candidate_id left join settlements s on s.trade_id=t.id left join markets m on m.ticker=t.ticker order by t.id"""):
    print(dict(r))

p("trade aggregates")
for r in q("""select t.side, count(*) n, sum(s.pnl_c) pnl, sum(t.contracts) ctr, round(avg(t.avg_price_c),1) avgpx, sum(s.result=t.side) wins, sum(s.result in ('yes','no')) settled from paper_trades t join settlements s on s.trade_id=t.id group by t.side"""): print(dict(r))
for r in q("""select case when t.avg_price_c<60 then '<60' when t.avg_price_c<70 then '60-69' when t.avg_price_c<80 then '70-79' when t.avg_price_c<90 then '80-89' else '90+' end b, count(*) n, sum(s.pnl_c) pnl, sum(s.result=t.side) wins, sum(s.result in ('yes','no')) settled from paper_trades t join settlements s on s.trade_id=t.id group by b order by b"""): print(dict(r))
for r in q("""select m.category, count(*) n, sum(s.pnl_c) pnl, sum(s.result=t.side) wins from paper_trades t join settlements s on s.trade_id=t.id left join markets m on m.ticker=t.ticker group by m.category order by n desc"""): print(dict(r))
p("slippage: entry px vs candidate best_to_c (direction-adjusted price of the side)")
for r in q("""select t.id, t.side, t.avg_price_c px, c.best_to_c, c.from_c, case when t.side='yes' then c.best_to_c else 100-c.best_to_c end side_px_at_cand, t.avg_price_c - (case when t.side='yes' then c.best_to_c else 100-c.best_to_c end) slip from paper_trades t join candidates c on c.id=t.candidate_id"""): print(dict(r))
p("fees: fee per contract")
for r in q("select round(avg(1.0*fee_c/contracts),2) fee_per_ctr, round(avg(fee_c),1) avg_fee, round(avg(cost_c),1) avg_cost from paper_trades"): print(dict(r))
