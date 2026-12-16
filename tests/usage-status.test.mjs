// Deterministic U-07 checks: node tests/usage-status.test.mjs (no server, no model calls).
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {emptyUsage,applyUsageEvent,usageView,countdown,STALE_MS,sharedQuota,withSharedQuota,quotaFamily} from '../web/usage-status.js';
const events=JSON.parse(readFileSync(new URL('./fixtures/usage-events.json',import.meta.url)));
const replay=(list,at=null)=>list.reduce((s,e)=>applyUsageEvent(s,e,at),emptyUsage());
let s=emptyUsage();
assert.equal(usageView(s).label,'Context unknown');
assert.ok(usageView(s).details.includes('5h quota: not reported'));
// Replayed (timestamp-less) events: values shown, freshness explicitly unknown, never "now".
s=replay(events.slice(0,2));
let v=usageView(s);
assert.equal(v.label,'⚠ 53k/200k · 27%');
assert.ok(v.stale);
assert.ok(v.details[0].endsWith('update time unknown'));
assert.ok(v.details.some(d=>d==='Cost: 0.0421 USD'));
assert.ok(v.details.some(d=>d.startsWith('Model: claude-opus-5-5')));
assert.ok(!v.details.some(d=>/compact|API-equivalent/i.test(d)),'no inferred cause or billing claim');
s=replay(events.slice(0,3));
assert.equal(s.context.dropped,true);
assert.ok(usageView(s).details.includes('Context shrank since the last report'));
s=replay(events.slice(0,4));
assert.equal(s.context.sizeChanged,true);
assert.deepEqual(Object.keys(s.quota),['5h','7d']);
assert.equal(s.quota['5h'].resetsAt,1792366200000,'seconds converted to ms');
v=usageView(s,{now:1792360000000});
assert.match(v.label,/· 5h 77% left ⚠ \(resets in 1h 44m\) · 7d 90% left ⚠ \(resets in 5d 3h\)$/,'replayed quota marked stale, shown as remaining with countdown');
assert.ok(v.details.some(d=>d==='5h quota: 77% left · resets in 1h 44m · update time unknown'));
assert.ok(v.details.some(d=>d.startsWith('7d quota: 90% left · resets in 5d 3h · ')));
assert.equal(v.short,'⚠ ctx 1% · 5h 77% left');
assert.match(usageView(s,{now:1792366200000}).label,/5h 77% left ⚠ \(reset time passed\)/,'no countdown once the reported reset has passed');
assert.deepEqual([countdown(30e3),countdown(45*60e3),countdown(134*60e3),countdown(26*3600e3),countdown(0)],['1m','45m','2h 14m','1d 2h',null]);
// Live quota is fresh and independent of context freshness.
const live=applyUsageEvent(replay(events.slice(0,3)),events[3],1792360000000);
assert.match(usageView(live,{now:1792360000000}).label,/5h 77% left \(resets in 1h 44m\) · 7d 90% left \(resets in 5d 3h\)$/);
// Scalar utilization of unverified scale alone is not shown.
assert.deepEqual(applyUsageEvent(emptyUsage(),{kind:'acp',data:{sessionUpdate:'usage_update',used:1,size:2,_meta:{'_claude/rateLimit':{rateLimitType:'five_hour',utilization:0.4}}}}).quota,{});
// Parent/subagent-attributed usage is ignored.
s=replay(events.slice(0,5));
assert.equal(s.context.used,9000);assert.equal(s.ignored,1);
// Invalid negative/out-of-range values are rejected.
s=replay(events.slice(0,6));
assert.equal(s.context.used,9000);assert.equal(s.cost.amount,0.0421);
assert.equal(s.quota['5h'].usedPercent,23,'out-of-range fraction rejected');assert.equal(s.quota['7d'].usedPercent,10,'negative fraction rejected');
// Live partial cost-only update does not freshen old context.
const now=1760000000000;
s=applyUsageEvent(replay(events.slice(0,6)),events[6],now);
assert.equal(s.cost.at,now);assert.equal(s.cost.currency,null);
assert.equal(s.context.at,null,'context freshness unchanged by cost-only update');
v=usageView(s,{now});
assert.ok(v.stale);
assert.ok(v.details.some(d=>d.includes('0.5000 (currency unknown)')));
// Live context goes stale after STALE_MS.
s=applyUsageEvent(emptyUsage(),events[1],now);
assert.ok(!usageView(s,{now}).stale);
assert.ok(usageView(s,{now:now+STALE_MS+1}).stale);
// size 0 means unknown, never a percentage.
s=replay(events);
assert.equal(s.context.size,undefined);assert.equal(usageView(s).label.split(' · ')[0],'⚠ 100 ctx');
assert.equal(s.quota['5h'].usedPercent,30);
// Replay is deterministic; non-usage events never change state.
assert.deepEqual(replay(events),replay(events));
const base=emptyUsage();
assert.equal(applyUsageEvent(base,{kind:'user',data:{text:'x'}}),base);
// Goose reports Codex subscription windows through the shared metadata format.
const goose=applyUsageEvent(emptyUsage(),{kind:'acp',data:{sessionUpdate:'usage_update',used:7,size:200000,_meta:{'_codex/subscriptionLimits':{version:1,limits:[{limitId:'codex',primary:{usedPercent:{value:12.5,observedAtMs:now},windowDurationMins:{value:300,observedAtMs:now}}}]}}}},now);
const gooseView=usageView(goose,{now,provider:'goose'});
assert.match(gooseView.label,/(^| · )5h 88% left/);
assert.ok(gooseView.details.some(d=>d.includes('87.5% left')));
assert.ok(!gooseView.details.some(d=>d.includes('quota: not reported')));

// Shared account quota: harnesses on one account share a family, Goose keys by profile.
assert.equal(quotaFamily('claude-rust'),quotaFamily('claude'));
assert.equal(quotaFamily('codex-rust','p'),'codex');
assert.equal(quotaFamily('goose','work'),'goose/work');
assert.equal(quotaFamily('harness','work'),'harness/work');
assert.equal(quotaFamily('harness'),'harness/default');
{
  const t=Date.UTC(2026,0,1);
  const rl=(u,status)=>({kind:'acp',data:{sessionUpdate:'usage_update',_meta:{'_claude/rateLimit':{status,rateLimitType:'five_hour',unifiedWindows:{five_hour:{utilization:u,resetsAt:t/1000+3600}}}}}});
  const shared=sharedQuota({hostId:'local',family:'claude',claude:{windows:{five_hour:{utilization:0.6,resetsAt:t/1000+3600,status:'allowed_warning',at:t}}}});
  assert.equal(shared.quota['5h'].usedPercent,60);assert.equal(shared.quota['5h'].status,'allowed_warning');
  // Another session's newer report replaces this session's replayed one…
  const replayed=applyUsageEvent(emptyUsage(),rl(0.2,'allowed'),null);
  let merged=withSharedQuota(replayed,shared);
  assert.equal(merged.quota['5h'].usedPercent,60);
  assert.match(usageView(merged,{now:t}).details.join('\n'),/5h quota: 40% left · allowed warning · resets in 1h 0m · updated /);
  // …but not a newer live report of its own; context stays this session's.
  const live=applyUsageEvent(emptyUsage(),{kind:'acp',data:{...rl(0.7,'allowed').data,used:5,size:10}},t+1000);
  merged=withSharedQuota(live,shared);
  assert.equal(merged.quota['5h'].usedPercent,70);assert.equal(merged.context.used,5);
  // Codex cells merge field by field on adapter observation time.
  const cell=(value,at)=>({value,observedAtMs:at});
  const mine=applyUsageEvent(emptyUsage(),{kind:'acp',data:{sessionUpdate:'usage_update',_meta:{'_codex/subscriptionLimits':{version:1,limits:[{limitId:'codex',primary:{usedPercent:cell(10,t),resetsAt:cell(t/1000+9000,t+5000)}}]}}}},t);
  const theirs=sharedQuota({hostId:'local',family:'codex',codex:{at:t+2000,limits:{codex:{limitId:'codex',primary:{usedPercent:cell(30,t+2000),resetsAt:cell(t/1000+60,t)}}}}});
  const w=withSharedQuota(mine,theirs).codexQuota[JSON.stringify(['codex','primary'])];
  assert.equal(w.usedPercent.value,30);assert.equal(w.resetsAt.value,(t/1000+9000)*1000);
  assert.equal(withSharedQuota(mine,null),mine);
}
// Weighted generation averages survive replay, repeated reports and corrections.
{
  const event=(sampleId,outputTokens,elapsedMs,timing='api',extra={})=>({kind:'acp',data:{
    sessionUpdate:'usage_update',_meta:{'_agentworks/throughput':{
      version:1,sampleId,outputTokens,elapsedMs,timing}},...extra}});
  const a=event('a',100,1000),b=event('b',100,9000);
  let state=replay([a,b,a]);
  assert.equal(state.throughput.outputTokens,200);
  assert.equal(state.throughput.elapsedMs,10000);
  assert.match(usageView(state).details.join(' '),/20.0 tok\/s avg/,'ratio of sums, not average of rates');
  assert.doesNotMatch(usageView(state).label,/tok\/s/,'speed is shown only in usage details');
  assert.doesNotMatch(usageView(state).short||'',/tok\/s/,'speed stays out of the composer pill');
  assert.deepEqual(replay([a,b]).throughput,state.throughput,'replayed reports do not duplicate samples');
  state=applyUsageEvent(state,event('a',200,1000));
  assert.equal(state.throughput.outputTokens,300,'correction replaces the prior sample');
  assert.match(usageView(state).details.join(' '),/2 measured samples/);
  const base=state;
  for(const invalid of [event('bad',1,0),event('bad',-1,1),event('bad',1,NaN),
    event('',1,1),event('bad',1,1,'unknown'),event('bad',Infinity,1),
    event('child',1000,1,'api',{parentSessionId:'parent'})])
    assert.equal(applyUsageEvent(base,invalid).throughput,base.throughput);
  state=applyUsageEvent(state,event('c',100,1000,'observed'));
  assert.match(usageView(state).details.join(' '),/~36.4 tok\/s avg/);
  assert.equal(withSharedQuota(emptyUsage(),state).throughput,null,'speed belongs to the session, not the account');
}
console.log('usage-status: all checks passed');

// Harness totals are reported snapshots, not increments: replay must not double count.
const contextToolEvent=counts=>({kind:'acp',data:{sessionUpdate:'usage_update',_meta:{'_agentworks/contextTools':counts}}});
const counts={version:1,calls:6,list:3,trim:1,summarize:2};
const counted=applyUsageEvent(emptyUsage(),contextToolEvent(counts));
assert.deepEqual(applyUsageEvent(counted,contextToolEvent(counts)).contextTools,counts);
assert.ok(usageView(counted).details.includes('Context tool calls: 6 · list 3 · trim 1 · summarize 2 (attempts; excludes automatic compaction)'));
assert.equal(usageView(counted).label,usageView(emptyUsage()).label,'counts only appear in expanded details');
assert.ok(!usageView(emptyUsage()).details.some(d=>d.startsWith('Context tool calls:')),'other providers do not show fabricated zero counts');
assert.ok(usageView(applyUsageEvent(emptyUsage(),contextToolEvent({version:1,calls:0,list:0,trim:0,summarize:0}))).details.some(d=>d.startsWith('Context tool calls: 0')));
for(const invalid of [{...counts,version:2},{...counts,calls:-1},{...counts,trim:0.5},{...counts,list:9},{...counts,summarize:undefined}]){
  assert.deepEqual(applyUsageEvent(counted,contextToolEvent(invalid)).contextTools,counts,'invalid metadata does not replace the last valid count');
}
assert.deepEqual(applyUsageEvent(counted,{kind:'acp',data:{sessionUpdate:'usage_update',used:40,size:100}}).contextTools,counts);
