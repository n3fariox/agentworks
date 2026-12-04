import {test,expect} from '@playwright/test';
import {spawn,execFileSync} from 'node:child_process';
import {mkdtemp,mkdir,writeFile,readFile,rm} from 'node:fs/promises';
import {resolve,join} from 'node:path';
import {gunzipSync} from 'node:zlib';

// Disposable server, repositories and a fake gh. No real account or GitHub API
// is contacted, and no credentials are read from this machine.
const base='http://127.0.0.1:4541';
// Large session events arrive as gzip binary frames (the agentworks.gzip subprotocol).
const decode=message=>JSON.parse(typeof message==='string'?message:gunzipSync(message).toString('utf8'));
let fixture,repo,linked,server,log='',exited=false;
const git=(cwd,...args)=>execFileSync('git',['-c','user.name=Fixture','-c','user.email=fixture@localhost',...args],{cwd,encoding:'utf8'}).trim();
async function api(path,body,method){
  const response=await fetch(base+path,{method:method||(body?'POST':'GET'),headers:{Origin:base,'Content-Type':'application/json'},body:body?JSON.stringify(body):undefined});
  expect(response.ok,await response.clone().text()).toBe(true);return response.json();
}
async function start(){
  exited=false;server=spawn(resolve('target/debug/agentworks'),[],{env:{...process.env,PATH:join(fixture,'bin')+':'+process.env.PATH,
    GH_TOKEN:'ENV_TOKEN_MUST_NOT_BE_USED',GH_ENTERPRISE_TOKEN:'ENV_TOKEN_MUST_NOT_BE_USED',GH_DEBUG:'api',
    AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4541',AGENTWORKS_ROOTS:fixture,
    AGENTWORKS_CATALOG_PATH:join(fixture,'catalog.json'),AGENTWORKS_DB_PATH:join(fixture,'sessions.sqlite3'),AGENTWORKS_DEMO_STATE_DIR:join(fixture,'demo')},stdio:['ignore','pipe','pipe']});
  server.on('error',e=>{log+=e.message;exited=true;});server.on('exit',()=>exited=true);
  for(const stream of [server.stdout,server.stderr])stream.on('data',s=>log+=s.toString());
  for(let i=0;i<150;i++){if(exited)throw new Error(log);try{if((await fetch(base+'/api/status')).ok)return;}catch{}await new Promise(r=>setTimeout(r,100));}
  throw new Error('Server did not start: '+log);
}
async function stop(){if(server&&!exited){const done=new Promise(r=>server.once('exit',r));server.kill('SIGTERM');await done;}}
// Presentation fixtures control GitHub data; forward the live session stream
// while keeping real background refreshes from overwriting those fixtures.
async function trackingSocket(page){
  let socket;
  await page.routeWebSocket('**/api/sessions/*/events',ws=>{
    socket=ws;const server=ws.connectToServer();
    server.onMessage(message=>{const event=decode(message);if(!['github_context','github_event'].includes(event.kind))ws.send(message);});
  });
  return ()=>socket;
}
const create=cwd=>api('/api/sessions',{provider:'demo',cwd,title:'GitHub context test'});
const connection=(host,login,enabled=true)=>api('/api/github/connections',{host,login,enabled});
const context=s=>api(`/api/sessions/${s.id}/github`);

test.beforeAll(async()=>{
  await mkdir('.cache',{recursive:true});fixture=await mkdtemp(resolve('.cache/github-'));repo=join(fixture,'main');linked=join(fixture,'linked');
  await mkdir(repo);await mkdir(join(fixture,'bin'));
  git(repo,'init','-b','main');await writeFile(join(repo,'file'),'fixture');git(repo,'add','.');git(repo,'commit','-m','fixture');git(repo,'remote','add','origin','git@ghe-a.example.com:team/repo.git');git(repo,'worktree','add','-b','feature/topic',linked);
  const hosts={hosts:{'github.com':[{login:'personal',state:'success',token:'PRIVATE_TOKEN',error:'PRIVATE_ERROR'}],
    'ghe-a.example.com':[{login:'work-a',state:'success',active:true},{login:'alternate',state:'success'}],
    'ghe-b.example.com':[{login:'work-b',state:'error'}]}};
  await writeFile(join(fixture,'accounts.json'),JSON.stringify(hosts));
  await writeFile(join(fixture,'bin/gh'),`#!${process.execPath}\nconst fs=require('node:fs');const root=${JSON.stringify(fixture)};const args=process.argv.slice(2);fs.appendFileSync(root+'/gh-calls',JSON.stringify({args,override:!!(process.env.GH_TOKEN||process.env.GH_ENTERPRISE_TOKEN||process.env.GH_DEBUG)})+'\\n');if(args[0]==='auth'&&args[1]==='status'){process.stdout.write(fs.readFileSync(root+'/accounts.json'));}else{process.stderr.write('PRIVATE_TOKEN');process.exitCode=1;}\n`,{mode:0o755});
  await start();
});
test.afterAll(async()=>{await stop();if(fixture)await rm(fixture,{recursive:true,force:true});});

test('discover three hosts safely, pin accounts, share worktree binding and retain it on restart',async()=>{
  const discovery=await api('/api/github/connections');
  expect(discovery.credentialHost).toBe('local');expect(discovery.connections).toHaveLength(4);
  expect(JSON.stringify(discovery)).not.toContain('PRIVATE_');
  expect(discovery.connections.find(c=>c.host==='ghe-b.example.com').state).toBe('unavailable');
  const session=await create(repo);
  expect((await context(session)).status).toBe('unconfigured');
  await connection('github.com','personal');
  expect((await context(session)).status).toBe('unconfigured'); // never use public credentials for GHE
  await connection('ghe-a.example.com','work-a');
  expect(await context(session)).toMatchObject({status:'unavailable',connection:{host:'ghe-a.example.com',login:'work-a'}});
  await connection('ghe-a.example.com','alternate');
  expect((await context(session)).connection.login).toBe('work-a');
  const worktree=await create(linked);
  expect((await context(worktree)).connection.login).toBe('work-a');
  const metadata=await api(`/api/sessions/${worktree.id}/workspace`);
  expect(metadata).toMatchObject({origin:'ghe-a.example.com:team/repo.git',branch:'feature/topic',linkedWorktree:true});
  await connection('ghe-a.example.com','work-a',false);
  expect((await context(worktree)).status).toBe('connection_unavailable');
  await api(`/api/sessions/${worktree.id}/github`,{login:'alternate'});
  expect((await context(session)).connection.login).toBe('alternate');
  const links=[{host:'ghe-a.example.com',owner:'team',repo:'repo',kind:'issue',number:7}];
  await api(`/api/sessions/${session.id}/github`,{links});
  await stop();await start();
  expect(await context(session)).toMatchObject({connection:{login:'alternate'},links});
  const calls=(await readFile(join(fixture,'gh-calls'),'utf8')).trim().split('\n').map(JSON.parse);
  expect(calls.some(c=>c.args.join(' ')==='auth token --hostname ghe-a.example.com --user alternate')).toBe(true);
  expect(calls.some(c=>c.args.join(' ')==='auth status --hostname ghe-a.example.com --active --json hosts')).toBe(true);
  expect(calls.some(c=>c.args.join(' ')==='auth token --hostname ghe-a.example.com')).toBe(true);
  expect(calls.every(c=>!c.override)).toBe(true);
  expect(log).not.toContain('PRIVATE_TOKEN');
  expect(await readFile(join(fixture,'catalog.json'),'utf8')).not.toContain('PRIVATE_TOKEN');
});

test('same-host ambiguity requires selection and link inputs stay repository-scoped',async()=>{
  await connection('ghe-a.example.com','work-a');
  git(repo,'remote','set-url','origin','https://ghe-a.example.com/team/other.git');
  const session=await create(repo);
  expect((await context(session)).status).toBe('choose_account');
  const bad=await fetch(base+`/api/sessions/${session.id}/github`,{method:'POST',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify({links:[{host:'github.com',owner:'team',repo:'other',kind:'issue',number:7}]})});
  expect(bad.status).toBe(400);
  await api(`/api/sessions/${session.id}/github`,{login:'work-a'});
  expect((await context(session)).connection.login).toBe('work-a');
  git(repo,'remote','set-url','origin','git@ghe-a.example.com:team/repo.git');
});

for(const mobile of [false,true])test(`GitHub display, safe text and detached links ${mobile?'mobile':'desktop'}`,async({page})=>{
  await trackingSocket(page);
  const session=await create(linked);
  if(mobile)await page.setViewportSize({width:390,height:844});
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  const data={status:'ready',repository:{host:'ghe-a.example.com',owner:'team',name:'repo'},branch:'feature/topic',commit:'new-commit',connection:{host:'ghe-a.example.com',login:'work-a'},accounts:[],links:[],snapshot:{fetchedAt:Date.now(),complete:true,resources:[{kind:'pullRequest',number:12,title:'<img src=x onerror=alert(1)>',url:'javascript:alert(1)',state:'OPEN',draft:false,headSha:'old-commit',headMatches:false,explicit:false,reviewDecision:'CHANGES_REQUESTED',checks:{state:'FAILURE',complete:true,items:[{name:'tests',conclusion:'FAILURE',detailsUrl:'https://ghe-a.example.com/checks/1'}]}}]}};
  await page.route(`**/api/sessions/${session.id}/github*`,async route=>{
    if(route.request().method()==='POST'){const body=route.request().postDataJSON();expect(body.links[0]).toMatchObject({kind:'issue',number:7,host:'ghe-a.example.com'});data.links=body.links;await route.fulfill({json:{ok:true}});}
    else await route.fulfill({json:data});
  });
  async function openGithub(){if(mobile)await page.locator('#session-more').click();await page.locator('#session-github').click();}
  await page.goto(base);
  await page.locator('#prompt-editor .cm-content').fill('Keep my draft');await openGithub();
  await expect(page.locator('#github-resources')).toContainText('PR head differs from checkout');
  await expect(page.locator('#github-resources')).toContainText('Changes requested');
  await expect(page.locator('#github-resources img')).toHaveCount(0);
  await expect(page.locator('#github-resources a').first()).not.toHaveAttribute('href',/javascript/);
  await page.locator('#github-link-kind').selectOption('issue');await page.locator('#github-link-number').fill('7');await page.locator('#github-link-add').click();
  await expect(page.locator('#github-linked')).toContainText('Issue #7');
  expect(await page.locator('#github-dialog').evaluate(n=>{const r=n.getBoundingClientRect();return r.left>=0&&r.right<=innerWidth&&r.height<=innerHeight;})).toBe(true);
  await page.screenshot({path:join('.cache',`github-${mobile?'mobile':'desktop'}.png`)});
  await page.locator('#dismiss-github').click();await expect(page.locator('#prompt')).toHaveValue('Keep my draft');
  await openGithub();await page.locator('#github-settings').click();
  await expect(page.locator('#settings-panel-github')).toBeVisible();
  await expect(page.locator('#github-connections')).toContainText('ghe-b.example.com');
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
  expect(errors).toEqual([]);
});

for(const mobile of [false,true])test(`session browser PR badges ${mobile?'mobile':'desktop'}`,async({page})=>{
  await trackingSocket(page);
  const cases=[
    {title:'Fix account selection',number:1234,reviewDecision:'APPROVED',ci:'SUCCESS',tone:'success'},
    {title:'Simplify worker startup',number:5678,reviewDecision:'REVIEW_REQUIRED',ci:'PENDING',tone:'warning'},
    {title:'Handle expired credentials',number:9012,reviewDecision:'CHANGES_REQUESTED',ci:'FAILURE',tone:'danger'},
    {title:'Merged change',number:3456,state:'MERGED',reviewDecision:'APPROVED',ci:'FAILURE',tone:'merged'},
  ];
  const examples=new Map(),calls=new Map();
  for(const example of cases){const session=await api('/api/sessions',{provider:'demo',cwd:linked,title:example.title});examples.set(session.id,{...example,session});}
  const first=[...examples.values()][0].session;
  if(mobile)await page.setViewportSize({width:390,height:844});
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),first.id);
  await page.route('**/api/sessions/*/github*',route=>{
    const id=new URL(route.request().url()).pathname.split('/')[3],example=examples.get(id);
    calls.set(id,(calls.get(id)||0)+1);
    if(!example)return route.fulfill({json:{status:'no_origin'}});
    return route.fulfill({json:{status:'ready',repository:{host:'ghe-a.example.com',owner:'team',name:'repo'},connection:{host:'ghe-a.example.com',login:'work-a'},links:[],badgesAt:Date.now(),badges:[{id:`github.pr.${example.number}`,label:`PR#${example.number}`,tone:example.tone,tooltip:example.title,url:`https://ghe-a.example.com/team/repo/pull/${example.number}`,source:'@github'}],snapshot:{fetchedAt:Date.now(),complete:true,resources:[{kind:'pullRequest',number:example.number,title:example.title,state:example.state||'OPEN',draft:false,headMatches:true,headSha:'1234',reviewDecision:example.reviewDecision,checks:{state:example.ci,complete:true,items:[]}}]}}});
  });
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  if(mobile){await page.locator('#session-home').click();await expect(page.locator('#sidebar')).toHaveCSS('transform','none');}
  for(const [id,example] of examples){
    const row=page.locator(`.session-item[data-session-id="${id}"]`),badge=row.locator('.session-badge');
    await expect(badge).toHaveText(`PR#${example.number}`);await expect(badge).toHaveClass(`session-badge ${example.tone}`);
    expect(calls.get(id)).toBe(1); // selected session and browser share one request
    await expect(badge).toHaveAttribute('href',`https://ghe-a.example.com/team/repo/pull/${example.number}`);
    await expect(badge).toHaveAttribute('target','_blank');await expect(badge).toHaveAttribute('rel','noopener noreferrer');
    expect(await badge.evaluate(n=>n.closest('button'))).toBeNull(); // native link and selection button are siblings
    expect(await badge.evaluate(n=>n.dispatchEvent(new MouseEvent('contextmenu',{bubbles:true,cancelable:true})))).toBe(true);
    // The live sidebar can replace a row between separate geometry reads.
    await expect.poll(()=>row.evaluate(n=>{
      const meta=n.querySelector('small'),badge=n.querySelector('.session-badge');
      return !!meta?.getClientRects().length&&!!badge?.getClientRects().length&&badge.getBoundingClientRect().y>=meta.getBoundingClientRect().bottom;
    })).toBe(true);
  }
  await page.screenshot({path:join('.cache',`session-badges-third-line-${mobile?'mobile':'desktop'}-20261029.png`),animations:'disabled'});
  if(!mobile)await page.locator('#sessions').screenshot({path:join('.cache','session-badges-third-line-preview-20261029.png'),animations:'disabled'});
  await page.context().route('https://ghe-a.example.com/**',route=>route.fulfill({contentType:'text/html',body:'<title>PR link test</title>'}));
  const second=[...examples.values()][1],secondBadge=page.locator(`.session-item[data-session-id="${second.session.id}"] .session-badge`);
  const opened=page.waitForEvent('popup');await secondBadge.click();const popup=await opened;await popup.waitForLoadState();
  expect(popup.url()).toBe(`https://ghe-a.example.com/team/repo/pull/${second.number}`);await popup.close();
  expect(await page.evaluate(()=>localStorage.getItem('agentworks-session'))).toBe(first.id);
  const third=[...examples.values()][2],thirdBadge=page.locator(`.session-item[data-session-id="${third.session.id}"] .session-badge`);
  await thirdBadge.focus();const keyed=page.waitForEvent('popup');await page.keyboard.press('Enter');const keyboardPopup=await keyed;await keyboardPopup.waitForLoadState();
  expect(keyboardPopup.url()).toBe(`https://ghe-a.example.com/team/repo/pull/${third.number}`);await keyboardPopup.close();
  expect(await page.evaluate(()=>localStorage.getItem('agentworks-session'))).toBe(first.id);
  await page.locator(`.session-item[data-session-id="${second.session.id}"] .session-select`).click();
  expect(await page.evaluate(()=>localStorage.getItem('agentworks-session'))).toBe(second.session.id);
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);expect(errors).toEqual([]);
});

test('session list scroll stays put while refreshes repaint badges',async({page})=>{
  await trackingSocket(page);
  const ids=new Set();
  // Suspend each fixture so later tests stay under the live-session limit.
  for(let i=0;i<24;i++){const {id}=await api('/api/sessions',{provider:'demo',cwd:linked,title:`Scroll fixture ${i}`});ids.add(id);await api(`/api/sessions/${id}/suspend`,{});}
  await page.setViewportSize({width:1280,height:600});
  await page.route('**/api/sessions/*/github*',route=>{
    const id=new URL(route.request().url()).pathname.split('/')[3];
    if(!ids.has(id))return route.fulfill({json:{status:'no_origin'}});
    return route.fulfill({json:{status:'ready',links:[],badgesAt:Date.now(),badges:['bug','enhancement','needs-review','ci'].map(l=>({id:'label.'+l,label:l,tone:'info',tooltip:l}))}});
  });
  await page.goto(base);
  const area=page.locator('#sessions');
  // Badges load for visible rows only; scroll through once so every row has them.
  await expect.poll(()=>page.locator('.session-item .session-badge').count()).toBeGreaterThan(0);
  await expect.poll(async()=>{await area.evaluate(n=>n.scrollTop+=n.clientHeight/2);return page.locator('.session-item .session-badge').count();},{intervals:[300]}).toBeGreaterThanOrEqual(ids.size*4);
  for(const fraction of [0.5,0.9]){
    const target=await area.evaluate((n,f)=>{n.scrollTop=Math.round((n.scrollHeight-n.clientHeight)*f);return n.scrollTop;},fraction);
    expect(target).toBeGreaterThan(0);
    // The session list refreshes every 5 s; cover two refreshes.
    await page.waitForTimeout(11000);
    expect(await area.evaluate(n=>n.scrollTop)).toBe(target);
  }
});

test('existing hooks set/update/clear stored badges, isolate sessions, survive restart and push live updates',async({page})=>{
  const plain=join(fixture,'badge-plain');await mkdir(plain,{recursive:true});
  const source=`load("@agentworks//chat.star", "ChatContext")
def format_line(ctx: ChatContext, line: str) -> str | None:
    if line == "BADGE_SET":
        agent.set_badge("context", "Local", tone = "info", tooltip = "Set by an existing hook")
        agent.set_badge("ready", "Ready", tone = "success", url = "https://github.com/org/repo/pull/1")
    elif line == "BADGE_UPDATE":
        agent.set_badge("ready", "Updated", tone = "warning")
    elif line == "BADGE_FAIL":
        agent.set_badge("ready", "Must not persist")
        return str(1 // 0)
    elif line == "BADGE_INVALID":
        agent.set_badge("ready", "Invalid", url = "javascript:alert(1)")
    elif line == "BADGE_CLEAR":
        agent.clear_badge("context")
        agent.clear_badge("ready")
    return None
agent.register_formatter(format_line, message_type = "chat.user", text_pattern = "^BADGE_")
`;
  const installed=await api('/api/scripts/local_badges.star',{source},'PUT');
  expect(installed.scripts.find(s=>s.name==='local_badges.star').hooks[0].message_type).toBe('chat.user');
  const session=await api('/api/sessions',{provider:'demo',cwd:plain,title:'Stored badges from an existing hook'});
  const other=await api('/api/sessions',{provider:'demo',cwd:plain,title:'Independent badge target'});
  const run=(s,text)=>api(`/api/sessions/${s.id}/user-format`,{text});
  const stored=s=>api(`/api/sessions/${s.id}/badges`);
  expect((await stored(session)).badges).toEqual([]);
  await run(session,'BADGE_SET');
  const response=await stored(session);expect(response.badges.map(b=>b.label)).toEqual(['Local','Ready']);
  expect(response.badges[0].source).toBe('local_badges.star');expect(response.badgesAt).toEqual(expect.any(Number));
  expect((await stored(session)).badgeRevision).toBe(response.badgeRevision); // reading does not invoke hooks
  expect((await stored(other)).badges).toEqual([]);
  await run(session,'BADGE_FAIL');await run(session,'BADGE_INVALID');
  expect((await stored(session)).badges.map(b=>b.label)).toEqual(['Local','Ready']);
  await run(other,'BADGE_SET'); // identical formatter input must not share another session's side effects
  expect((await stored(other)).badges.map(b=>b.label)).toEqual(['Local','Ready']);
  await run(other,'BADGE_CLEAR');expect((await stored(other)).badges).toEqual([]);
  expect((await stored(session)).badges.map(b=>b.label)).toEqual(['Local','Ready']);
  await stop();await start();
  expect((await stored(session)).badges.map(b=>b.label)).toEqual(['Local','Ready']);
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);await page.goto(base);
  await expect(page.locator('#session-state')).toHaveText('Ready');
  const row=page.locator(`.session-item[data-session-id="${session.id}"]`);
  await expect(row.locator('.session-badge')).toHaveText(['Local','Ready']);await expect(row).toBeVisible();await row.scrollIntoViewIfNeeded();
  await expect(page.locator('#connection')).toHaveText('Connected');
  const withBadges=(await row.boundingBox()).height;
  await run(session,'BADGE_UPDATE');await expect(row.locator('.session-badge')).toHaveText(['Local','Updated']); // pushed, no read/refresh
  expect((await stored(session)).badges).toHaveLength(2);
  await run(session,'BADGE_CLEAR');await expect(row.locator('.session-badge')).toHaveCount(0);
  await expect(row.locator('.session-badges')).toHaveCSS('display','none');expect((await row.boundingBox()).height).toBeLessThan(withBadges);
  await run(session,'BADGE_SET');await expect(row.locator('.session-badge')).toHaveText(['Local','Ready']); // setter calls must not be memoized away
  await api('/api/scripts/local_badges.star/enabled',{enabled:false},'PUT');
  await page.evaluate(()=>document.dispatchEvent(new Event('session-badges-changed')));await expect(row.locator('.session-badge')).toHaveCount(0);
  await api('/api/scripts/local_badges.star',undefined,'DELETE');
});

test('pushed PR status refreshes the open panel and badge and emits a change event without reload',async({page})=>{
  const socket=await trackingSocket(page),session=await create(linked);
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);
  const data={status:'ready',repository:{host:'ghe-a.example.com',owner:'team',name:'repo'},connection:{host:'ghe-a.example.com',login:'work-a'},branch:'feature/topic',commit:'abc',accounts:[],links:[],tracking:{observedAt:1},badgeRevision:1,badgesAt:Date.now(),badges:[{id:'github.pr.12',source:'@github',label:'PR#12',tone:'warning',tooltip:'Awaiting review',url:'https://ghe-a.example.com/team/repo/pull/12'}],snapshot:{fetchedAt:Date.now(),complete:true,resources:[{kind:'pullRequest',number:12,title:'Tracked PR',url:'https://ghe-a.example.com/team/repo/pull/12',state:'OPEN',draft:false,headSha:'abc',headMatches:true,reviewSummary:{state:'REVIEW_REQUIRED',complete:true},checks:{state:'PENDING',complete:true,items:[]}}]}};
  await page.route(`**/api/sessions/${session.id}/github`,route=>route.fulfill({json:data}));
  await page.goto(base);await expect(page.locator('#connection')).toHaveText('Connected');await page.locator('#session-github').click();await expect(page.locator('#github-resources')).toContainText('Awaiting review');
  await page.evaluate(()=>document.addEventListener('github-event',event=>window.__prEvent=event.detail));
  const next=structuredClone(data);next.tracking.observedAt=2;next.badgeRevision=2;next.badges[0].tone='success';next.badges[0].tooltip='Approved';next.snapshot.resources[0].reviewSummary.state='APPROVED';next.snapshot.resources[0].checks.state='SUCCESS';
  socket().send(JSON.stringify({kind:'github_context',data:next}));
  await expect(page.locator('#github-resources')).toContainText('Approved');await expect(page.locator('#github-resources')).toContainText('SUCCESS');
  const row=page.locator(`.session-item[data-session-id="${session.id}"]`);await expect(row.locator('.session-badge.success')).toHaveText('PR#12');
  socket().send(JSON.stringify({kind:'github_event',data:{id:99,kind:'pr.status_changed',initial:false,before:{review:'REVIEW_REQUIRED'},after:{review:'APPROVED'},changed:['review']}}));
  await expect.poll(()=>page.evaluate(()=>window.__prEvent?.id)).toBe(99);expect(await page.evaluate(()=>window.__prEvent.sessionId)).toBe(session.id);
  const unavailable=structuredClone(next);unavailable.status='unavailable';unavailable.message='GitHub access is unavailable';unavailable.tracking.observedAt=3;unavailable.badgeRevision=3;unavailable.badges[0].tone='neutral';delete unavailable.snapshot;
  socket().send(JSON.stringify({kind:'github_context',data:unavailable}));await expect(page.locator('#github-status')).toHaveText('GitHub access is unavailable');await expect(row.locator('.session-badge.success')).toHaveCount(0);
  socket().send(JSON.stringify({kind:'github_context',data}));await expect(page.locator('#github-status')).toHaveText('GitHub access is unavailable');await expect(row.locator('.session-badge.success')).toHaveCount(0);
});

test('GitHub PR hook starter installs and its registration is displayed',async({page})=>{
  await page.goto(base);await page.locator('#nav-settings').evaluate(node=>node.click());await page.locator('#settings-tab-parsers').click();
  const panel=page.locator('#parser-script-controls');await panel.locator('[data-new]').click();await panel.locator('[data-starter]').selectOption('github');
  await panel.locator('[data-name]').fill('pr_status.star');await panel.locator('[data-save]').click();
  await expect(panel.locator('[data-script-entry="pr_status.star"]')).toContainText('GitHub · pr.tracked, pr.snapshot, pr.status_changed, pr.untracked, pr.unavailable');
  const scripts=await api('/api/scripts');expect(scripts.scripts.find(s=>s.name==='pr_status.star').hooks).toContainEqual({hook:'github',events:['pr.tracked','pr.snapshot','pr.status_changed','pr.untracked','pr.unavailable']});
  await api('/api/scripts/pr_status.star',undefined,'DELETE');
});

function githubBrowserData(){
  const sha=git(repo,'rev-parse','HEAD');
  const hosts=['github.com','ghe-a.example.com','ghe-b.example.com'].map((host,i)=>({host,accounts:[i?'work':'personal'],intervalMs:300000,nextPollAt:Date.now()+300000,messages:[],rows:[{repository:{host,owner:'team',name:'repo'},pr:{number:100+i,title:i===1?'<img src=x onerror=alert(1)>':'A pull request',author:'me',headBranch:'feature/topic',headSha:sha,state:'OPEN',draft:false,reviewSummary:{state:i===0?'APPROVED':'REVIEW_REQUIRED'},checks:{state:i===1?'FAILURE':'PENDING'},url:`https://${host}/team/repo/pull/${100+i}`},authored:i===0,assigned:i===1,reviewRequested:i===2,pendingReviews:{complete:true,accounts:[],stale:false},stale:false,badge:{label:`PR#${100+i}`,tone:['success','danger','warning'][i],tooltip:'PR status',url:`https://${host}/team/repo/pull/${100+i}`}}]}));
  return {hosts,defaultIntervalMs:300000};
}
for(const mobile of [false,true])test(`GitHub sidebar tables and PR-to-session prefill ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});
  const dataset=githubBrowserData();let reads=0;
  await page.route('**/api/github/sessions?*',route=>route.fulfill({json:{sessions:[]}}));
  await page.route('**/api/github/pulls',route=>{reads++;return route.fulfill({json:dataset});});
  await page.goto(base);await expect.poll(()=>reads).toBe(1);await page.locator('#nav-github').click();
  await expect(page.locator('.github-pr-table')).toHaveCount(3);await expect(page.locator('.github-browser-row')).toHaveCount(3);
  await expect(page.locator('#github-browser .session-badge.success')).toHaveText('PR#100');await expect(page.locator('#github-browser .session-badge.danger')).toHaveText('PR#101');await expect(page.locator('#github-browser .session-badge.warning')).toHaveText('PR#102');
  await expect(page.locator('#github-browser img')).toHaveCount(0);await expect(page.locator('#github-browser')).toContainText('Assigned to me');await expect(page.locator('#github-browser')).toContainText('Review requested');
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
  const host=page.locator('#github-browser>.github-browser-group').first();await host.locator(':scope>summary').click();await expect(host).not.toHaveAttribute('open','');await host.locator(':scope>summary').click();
  await page.screenshot({path:`.cache/github-browser-${mobile?'mobile':'desktop'}-20261030.png`});
  const beforeIds=new Set((await api('/api/sessions')).map(s=>s.id));
  const row=page.locator('.github-browser-row[data-number="101"]');
  await row.scrollIntoViewIfNeeded();await page.evaluate(()=>new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve))));
  if(mobile)await row.getByRole('button',{name:'Open in session…'}).click();else{await row.click({button:'right'});await page.getByRole('menuitem',{name:'Open in session…'}).click();}
  await expect(page.locator('#create-dialog')).toBeVisible();await expect(page.locator('#workspace-mode')).toHaveValue('newWorktree');await expect(page.locator('#worktree-branch')).toHaveValue(/pr-101-feature\/topic-/);await expect(page.locator('#worktree-base')).toHaveValue(dataset.hosts[1].rows[0].pr.headSha);await expect(page.locator('#create-github-note')).toContainText('ghe-a.example.com/team/repo');
  await expect(page.locator('#session-title')).toHaveValue('PR #101: <img src=x onerror=alert(1)>');expect((await api('/api/sessions')).every(s=>beforeIds.has(s.id))).toBe(true);
  await page.locator('#provider').selectOption('demo');await page.locator('#directory').fill(repo);
  const submitted=page.waitForRequest(request=>request.url()===base+'/api/sessions'&&request.method()==='POST');await page.locator('#create-submit').click();const payload=(await submitted).postDataJSON();expect(payload.workspace.pullRequest.number).toBe(101);expect(payload).not.toHaveProperty('prompt');
  await expect(page.locator('#create-dialog')).toBeHidden();await expect(page.locator('#session-state')).toHaveText('Ready');const created=(await api('/api/sessions')).find(s=>!beforeIds.has(s.id));expect(created.cwd).toContain('.worktrees');expect(git(created.cwd,'rev-parse','HEAD')).toBe(dataset.hosts[1].rows[0].pr.headSha);
  const snapshot=await api(`/api/sessions/${created.id}`);expect(snapshot.events.filter(e=>e.kind==='user')).toEqual([]);
});

test('GitHub listing shares its cadence across workspace views and per-host intervals save through settings',async({page})=>{
  await page.clock.install();let reads=0;await page.route('**/api/github/pulls',route=>{reads++;return route.fulfill({json:githubBrowserData()});});
  await page.goto(base);await page.locator('#nav-github').click();await expect.poll(()=>reads).toBe(1);
  await page.clock.fastForward(299000);expect(reads).toBe(1);await page.clock.fastForward(2000);await expect.poll(()=>reads).toBe(2);
  await page.locator('#nav-files').click();await page.clock.fastForward(300001);await expect.poll(()=>reads).toBe(3);
  await page.locator('#nav-settings').evaluate(node=>node.click());await page.locator('#settings-tab-github').click();
  const minutes=page.getByLabel('Polling minutes for github.com');await expect(minutes).toHaveValue('5');await minutes.fill('10');await minutes.locator('..').locator('..').getByRole('button',{name:'Save interval'}).click();await expect(minutes.locator('..').locator('..')).toContainText('Saved');
  const config=await api('/api/github/connections');expect(config.polling.find(p=>p.host==='github.com').intervalSeconds).toBe(600);
  await api('/api/github/polling',{host:'github.com',intervalSeconds:300},'PUT');
});

for(const mobile of [false,true])test(`octobot servers add, validate, report status, disable and remove through settings ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});
  await connection('github.com','personal');
  // Nothing listens on port 9, so the stream stays disconnected and retries.
  const endpoint=`http://127.0.0.1:9`;
  const rejected=await fetch(base+'/api/github/octobot',{method:'PUT',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify({servers:[{endpoint,host:'github.com',login:'personal',enabled:true,agentSocket:'relative.sock'}]})});
  expect(rejected.status).toBe(400);expect(await rejected.text()).toContain('absolute path');
  await page.goto(base);await page.locator('#nav-settings').evaluate(node=>node.click());await page.locator('#settings-tab-github').click();
  const address=page.getByLabel('Octobot address'),status=page.locator('#octobot-status'),servers=page.locator('#octobot-servers');
  await expect(page.getByLabel('Subscribe as GitHub account').locator('option',{hasText:'github.com · personal'})).toHaveCount(1);
  await address.fill('octobot.example.com');await page.getByRole('button',{name:'Add octobot server'}).click();
  await expect(status).toContainText('Enter an octobot address like');await expect(servers.locator('.octobot-server')).toHaveCount(0);
  await address.fill(endpoint+'/');await page.getByLabel('Subscribe as GitHub account').selectOption({label:'github.com · personal'});
  await expect(page.getByRole('button',{name:'Store key…'})).toHaveCount(0);
  await page.getByRole('button',{name:'Add octobot server'}).click();
  const row=servers.locator('.octobot-server');await expect(row).toHaveCount(1);
  await expect(row).toContainText(`${endpoint} · github.com · personal`);
  await expect(row.getByRole('button',{name:'Store key…'})).toBeFocused();
  const agent=row.getByLabel(`ssh-agent socket or directory for ${endpoint}`);
  await agent.fill('relative.sock');await row.getByRole('button',{name:'Save agent'}).click();
  await expect(row.locator('[data-state]')).toContainText('absolute path');
  await agent.fill('/nonexistent/agent.sock');await row.getByRole('button',{name:'Save agent'}).click();
  await expect(row).toContainText('ssh-agent: /nonexistent/agent.sock');
  const interval=row.getByLabel(`Polling minutes while connected to ${endpoint}`);
  await interval.fill('3');await row.getByRole('button',{name:'Save interval'}).click();
  await expect(row.locator('[data-state]')).toContainText('Poll every 5 to 240 minutes');
  await interval.fill('45');await row.getByRole('button',{name:'Save interval'}).click();
  await expect.poll(async()=>(await api('/api/github/octobot')).servers[0].server.pollMinutes).toBe(45);
  await expect(address).toHaveValue('');
  await expect(row.locator('[data-state="disconnected"]')).toContainText('retrying at',{timeout:10000});
  // After ssh-add the user can skip the backoff; the stream restarts at once.
  const reconnect=page.waitForResponse(r=>r.url().endsWith('/api/github/octobot/reconnect')&&r.request().method()==='POST');
  await row.getByRole('button',{name:'Reconnect now'}).click();expect((await reconnect).ok()).toBe(true);
  await expect(row.locator('[data-state="disconnected"]')).toContainText('retrying at',{timeout:10000});
  const unknown=await fetch(base+'/api/github/octobot/reconnect',{method:'POST',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify({endpoint:'https://nowhere.example.com',login:'personal'})});
  expect(unknown.status).toBe(409);
  await mkdir('.cache/screenshots',{recursive:true});await page.locator('#settings-panel-github').screenshot({path:`.cache/screenshots/octobot-settings-${mobile?'mobile':'desktop'}.png`});
  const saved=await api('/api/github/octobot');expect(saved.servers).toHaveLength(1);expect(saved.servers[0].server).toEqual({endpoint,host:'github.com',login:'personal',enabled:true,agentSocket:'/nonexistent/agent.sock',pollMinutes:45});
  const poll=row.getByLabel(`Polling minutes while connected to ${endpoint}`);await expect(poll).toHaveValue('45');await poll.fill('90');await row.getByRole('button',{name:'Save interval'}).click();
  await expect.poll(async()=>(await api('/api/github/octobot')).servers[0].server.pollMinutes).toBe(90);
  // A passphrase-protected key (a throwaway registered nowhere; passphrase "correct horse"),
  // stored with the secrets so no agent is needed.
  const encrypted=`-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABDx68fXYM
DRslL4BZ+PBrCMAAAABAAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIBUsUoqHbn9djNQ4
wpfald6ow01ajTR/w/u5+cWFacK+AAAAoB9LNlr05exibvRAeil5q+h1T1IEM9clFFc63Z
FUpKn4irUm2f9+iTWk5TWt2plz1JgE8CkP5ugyzenjPY000EYd0453hpd0HuiIKHOiiCbw
DGlAsZl6pVY4KvqZBjwycczcEoKNzos3oYIgSbg5VRLERs1MFdgRShFcU5BYs1DAAJSlI9
oOdUc9VH9zdk9jFNV07OzT8ttIocm9KTfBjwE=
-----END OPENSSH PRIVATE KEY-----
`;
  await row.getByRole('button',{name:'Store key…'}).click();
  await page.screenshot({path:`.cache/screenshots/octobot-flow-${mobile?'mobile':'desktop'}.png`});
  await row.getByLabel('Private key').fill(encrypted);await row.getByLabel('Passphrase, if the key has one').fill('wrong');
  await row.getByRole('button',{name:'Save key'}).click();await expect(row.locator('.octobot-key-status')).toHaveText('The passphrase is not correct');
  await expect(row.getByLabel('Passphrase, if the key has one')).toHaveValue('');await expect(row.getByLabel('Private key')).not.toHaveValue('');
  await row.locator('.octobot-key-form').screenshot({path:`.cache/screenshots/octobot-key-form-${mobile?'mobile':'desktop'}.png`});
  await row.getByLabel('Passphrase, if the key has one').fill('correct horse');await row.getByRole('button',{name:'Save key'}).click();
  await expect(row).toContainText('SSH key: stored with secrets · SHA256:hyaL7x11Sg4BH93spnd5NAPg8HiWm97N/JH7SZUtC4s');
  await expect(row).toContainText('Fallback ssh-agent: /nonexistent/agent.sock');await expect(row.locator('.octobot-key-form')).toHaveCount(0);
  expect((await api('/api/github/octobot')).servers[0].server.storedKey).toBe('SHA256:hyaL7x11Sg4BH93spnd5NAPg8HiWm97N/JH7SZUtC4s');
  await row.locator('.octobot-key').screenshot({path:`.cache/screenshots/octobot-key-stored-${mobile?'mobile':'desktop'}.png`});
  await row.getByRole('button',{name:'Remove key'}).click();await expect(row).toContainText('Authentication: store an SSH key with secrets');
  expect((await api('/api/github/octobot')).servers[0].server.storedKey).toBeUndefined();
  await row.getByRole('checkbox').uncheck();await expect(row.locator('[data-state="disabled"]')).toHaveText('Disabled');
  expect((await api('/api/github/octobot')).servers[0].server.enabled).toBe(false);
  await row.getByRole('button',{name:'Remove',exact:true}).click();await expect(servers.locator('.octobot-server')).toHaveCount(0);
  expect((await api('/api/github/octobot')).servers).toEqual([]);
});

for(const mobile of [false,true])test(`the GitHub tab warns when octobot hints stop and offers a reconnect ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});
  // Real backend: an enabled server whose GitHub connection is off needs action at once.
  await connection('github.com','personal');
  await api('/api/github/octobot',{servers:[{endpoint:'http://127.0.0.1:9',host:'github.com',login:'personal',enabled:true}]},'PUT');
  await connection('github.com','personal',false);
  try{
    const pulls=await api('/api/github/pulls');expect(pulls.octobotEnabled).toBe(true);
    expect(pulls.octobot).toEqual([expect.objectContaining({endpoint:'http://127.0.0.1:9',login:'personal',cause:'connection'})]);
  }finally{await connection('github.com','personal');await api('/api/github/octobot',{servers:[]},'PUT');}
  // A dropped stream past the grace period, as the server reports it.
  const data=githubBrowserData();data.octobotEnabled=true;
  data.octobot=[{endpoint:'https://octobot.example.com',host:'github.com',login:'personal',cause:'ended',error:'stream ended by server',since:Date.now()-120000,retryAt:Date.now()+30000,pollMinutes:5}];
  await page.route('**/api/github/pulls',route=>route.fulfill({json:data}));
  let reconnected;await page.route('**/api/github/octobot/reconnect',route=>{reconnected=route.request().postDataJSON();data.octobot=[];return route.fulfill({json:{servers:[]}});});
  await page.goto(base+'/?view=github');
  const banner=page.locator('.github-octobot-alert');await expect(banner).toHaveCount(1);
  await expect(banner).toContainText('Octobot is not connected for personal on github.com');
  await expect(banner).toContainText('Updates fall back to polling every 5 min.');await expect(banner).toContainText('stream ended by server');
  await expect(page.locator('.github-draft-review-summary')).toHaveCount(0);
  await mkdir('.cache/screenshots',{recursive:true});await banner.screenshot({path:`.cache/screenshots/octobot-banner-${mobile?'mobile':'desktop'}.png`});
  await banner.getByRole('button',{name:'Reconnect now'}).click();
  await expect(banner).toHaveCount(0);expect(reconnected).toEqual({endpoint:'https://octobot.example.com',login:'personal'});
});

test('each host keeps one table while its repository groups collapse independently',async({page})=>{
  const data=githubBrowserData();data.hosts=data.hosts.slice(0,1);const extra=structuredClone(data.hosts[0].rows[0]);extra.repository.name='other';extra.pr.number=104;extra.pr.url='https://github.com/team/other/pull/104';extra.badge.label='PR#104';extra.badge.url=extra.pr.url;data.hosts[0].rows.push(extra);
  await page.route('**/api/github/pulls',route=>route.fulfill({json:data}));await page.goto(base+'/?view=github');await expect(page.locator('.github-pr-table')).toHaveCount(1);await expect(page.locator('.github-browser-row')).toHaveCount(2);
  await page.getByLabel('Group by repository',{exact:true}).check();
  await page.getByRole('button',{name:'Toggle github.com/team/repo',exact:true}).click();await expect(page.locator('.github-browser-row[data-number="100"]')).toBeHidden();await expect(page.locator('.github-browser-row[data-number="104"]')).toBeVisible();
});

for(const mobile of [false,true])test(`PR pivots to existing sessions and still offers new session ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});
  const dataset=githubBrowserData(),number=mobile?821:820;
  const item=dataset.hosts[1].rows[0];item.pr.number=number;item.badge.label=`PR#${number}`;
  dataset.hosts=[dataset.hosts[1]];
  const first=await api('/api/sessions',{provider:'demo',cwd:repo,title:'Review <b>one</b>'});
  const second=await api('/api/sessions',{provider:'demo',cwd:linked,title:'Review two'});
  const wrongNumber=await api('/api/sessions',{provider:'demo',cwd:repo,title:'Wrong host'});
  const archived=await api('/api/sessions',{provider:'demo',cwd:repo,title:'Archived review'});
  const links=[{host:'ghe-a.example.com',owner:'team',repo:'repo',kind:'pullRequest',number}];
  for(const s of [first,second,archived])await api(`/api/sessions/${s.id}/github`,{links});
  await api(`/api/sessions/${wrongNumber.id}/github`,{links:[{...links[0],number:number+10000}]});
  await api(`/api/sessions/${archived.id}`,{archived:true},'PATCH');
  await page.route('**/api/github/pulls',route=>route.fulfill({json:dataset}));
  let creates=0,prompts=0;
  page.on('request',request=>{if(request.method()==='POST'&&request.url()===base+'/api/sessions')creates++;if(request.method()==='POST'&&request.url().endsWith('/prompt'))prompts++;});
  await page.goto(base+'/?view=github');
  const row=page.locator('.github-browser-row').first();
  if(mobile)await row.getByRole('button',{name:'Open in session…'}).click();else{await row.click({button:'right'});await page.getByRole('menuitem',{name:'Open in session…'}).click();}
  const dialog=page.locator('#github-session-dialog');await expect(dialog).toBeVisible();await expect(dialog.locator('.github-session-active .github-session-choice')).toHaveCount(2);await expect(dialog.locator('.github-session-archived')).not.toHaveAttribute('open','');await expect(dialog.locator('.github-session-archived .github-session-choice')).toHaveCount(1);
  await expect(dialog).toContainText('Ungrouped · Local');await expect(dialog.locator('b')).toHaveCount(0);
  await page.screenshot({path:`.cache/github-session-pivot-${mobile?'mobile':'desktop'}-20261101.png`});
  await dialog.getByRole('button',{name:/Review two/}).click();
  await expect(dialog).toBeHidden();await expect(page.locator('body')).toHaveAttribute('data-workspace-view','sessions');await expect(page.locator('#header-title')).toHaveText('Review two');
  expect(creates).toBe(0);expect(prompts).toBe(0);
  expect((await api(`/api/sessions/${second.id}`)).events.filter(e=>e.kind==='user')).toEqual([]);
  // Return and choose a new session even though existing matches are available.
  if(mobile)await page.locator('#session-home').click();
  await page.locator('#nav-github').click();await row.getByRole('button',{name:'Open in session…'}).click();await expect(dialog).toBeVisible();
  await dialog.getByRole('button',{name:'New session…',exact:true}).click();await expect(page.locator('#create-dialog')).toBeVisible();await expect(page.locator('#worktree-branch')).toHaveValue(new RegExp(`pr-${number}-`));
  expect(creates).toBe(0);expect(prompts).toBe(0);
});

test('PR session lookup cancellation and errors never create a session or navigate',async({page})=>{
  await page.route('**/api/github/pulls',route=>route.fulfill({json:githubBrowserData()}));
  let release;const blocked=new Promise(resolve=>release=resolve);
  await page.route('**/api/github/sessions?*',async route=>{await blocked;await route.fulfill({json:{sessions:[]}});});
  await page.goto(base+'/?view=github');await page.locator('.github-browser-row').first().getByRole('button',{name:'Open in session…'}).click();
  const dialog=page.locator('#github-session-dialog');await expect(dialog).toBeVisible();await page.keyboard.press('Escape');release();
  await expect(dialog).toBeHidden();await expect(page.locator('#create-dialog')).toBeHidden();
  await page.unroute('**/api/github/sessions?*');await page.route('**/api/github/sessions?*',route=>route.fulfill({status:503,body:'Lookup unavailable'}));
  await page.locator('.github-browser-row').first().getByRole('button',{name:'Open in session…'}).click();await expect(dialog).toContainText('Lookup unavailable');await expect(page.locator('#create-dialog')).toBeHidden();
  await dialog.getByRole('button',{name:'Cancel',exact:true}).click();
  // Direct New session remains reachable from the keyboard context menu.
  const row=page.locator('.github-browser-row').first();await row.focus();await page.keyboard.press('Shift+F10');await page.getByRole('menuitem',{name:'New session…',exact:true}).click();await expect(page.locator('#create-dialog')).toBeVisible();
});

test('PR pivot rechecks archived/deleted sessions and cancellation during selection',async({page})=>{
  const session=await create(repo),item=githubBrowserData().hosts[1].rows[0];item.pr.number=940;item.badge.label='PR#940';
  await api(`/api/sessions/${session.id}/github`,{links:[{host:'ghe-a.example.com',owner:'team',repo:'repo',kind:'pullRequest',number:940}]});
  const data=githubBrowserData();data.hosts=[{...data.hosts[1],rows:[item]}];
  await page.route('**/api/github/pulls',route=>route.fulfill({json:data}));
  await page.goto(base+'/?view=github');const dialog=page.locator('#github-session-dialog'),open=page.locator('.github-browser-row').getByRole('button',{name:'Open in session…'});
  await open.click();await expect(dialog.locator('.github-session-choice')).toHaveCount(1);
  await api(`/api/sessions/${session.id}`,{archived:true},'PATCH');await dialog.locator('.github-session-choice').click();await expect(dialog).toContainText('This session has been archived');await expect(page.locator('body')).toHaveAttribute('data-workspace-view','github');
  await dialog.getByRole('button',{name:'Cancel',exact:true}).click();await api(`/api/sessions/${session.id}`,{archived:false},'PATCH');
  await open.click();await expect(dialog.locator('.github-session-choice')).toHaveCount(1);
  await page.route(`**/api/sessions/${session.id}?view=meta`,route=>route.fulfill({status:404,body:'Session not found'}));
  await dialog.locator('.github-session-choice').click();await expect(dialog).toContainText('Session not found');await expect(page.locator('#create-dialog')).toBeHidden();
  await dialog.getByRole('button',{name:'Cancel',exact:true}).click();await page.unroute(`**/api/sessions/${session.id}?view=meta`);
  let release;const blocked=new Promise(resolve=>release=resolve);await page.route(`**/api/sessions/${session.id}?view=meta`,async route=>{await blocked;await route.fulfill({json:session});});
  await open.click();await dialog.locator('.github-session-choice').click();await page.keyboard.press('Escape');release();await expect(dialog).toBeHidden();await expect(page.locator('body')).toHaveAttribute('data-workspace-view','github');
});

for(const mobile of [false,true])test(`archived-only PR matches open from the lower section without unarchiving ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});
  const number=mobile?951:950,session=await api('/api/sessions',{provider:'demo',cwd:repo,title:'Earlier PR review'});
  // A restart-suspended archived session must stay suspended on initial selection
  // and when its websocket snapshot arrives.
  await page.route(`**/api/sessions/${session.id}?view=meta`,route=>route.fulfill({json:{...session,archived:true,status:'suspended',explicitlySuspended:false}}));
  await page.routeWebSocket(`**/api/sessions/${session.id}/events*`,ws=>{
    const server=ws.connectToServer();server.onMessage(message=>{const event=decode(message);if(event.kind==='snapshot')Object.assign(event.session,{archived:true,status:'suspended',explicitlySuspended:false});ws.send(JSON.stringify(event));});
  });
  await api(`/api/sessions/${session.id}/github`,{links:[{host:'ghe-a.example.com',owner:'team',repo:'repo',kind:'pullRequest',number}]});
  await api(`/api/sessions/${session.id}`,{archived:true},'PATCH');
  const data=githubBrowserData();data.hosts=[data.hosts[1]];data.hosts[0].rows[0].pr.number=number;data.hosts[0].rows[0].badge.label=`PR#${number}`;
  await page.route('**/api/github/pulls',route=>route.fulfill({json:data}));
  let mutations=0;page.on('request',request=>{if(['POST','PATCH','DELETE','PUT'].includes(request.method())&&new URL(request.url()).pathname.startsWith('/api/sessions'))mutations++;});
  await page.goto(base+'/?view=github');await page.locator('.github-browser-row').getByRole('button',{name:'Open in session…'}).click();
  const dialog=page.locator('#github-session-dialog'),archived=dialog.locator('.github-session-archived');
  await expect(dialog).toContainText('No active sessions for this PR.');await expect(archived).not.toHaveAttribute('open','');await expect(archived.locator('.github-session-choice')).toBeHidden();
  await archived.locator('summary').click();await expect(archived.locator('.github-session-choice')).toBeVisible();
  await page.screenshot({path:`.cache/github-session-pivot-archived-${mobile?'mobile':'desktop'}-20261102.png`});
  await archived.getByRole('button',{name:/Earlier PR review/}).click();await expect(dialog).toBeHidden();await expect(page.locator('body')).toHaveAttribute('data-workspace-view','sessions');await expect(page.locator('#header-title')).toHaveText('Earlier PR review');
  await expect(page.locator('#resume-session')).toBeVisible();expect((await api(`/api/sessions/${session.id}?view=meta`)).archived).toBe(true);expect(mutations).toBe(0);
});

function tableControlData(){
  const data=githubBrowserData(),host=data.hosts[0],base=host.rows[0];
  const entry=(number,title,repo,author,updated,created,flags,review,checks)=>{
    const row=structuredClone(base);Object.assign(row,{authored:false,assigned:false,reviewRequested:false,...flags});row.repository.name=repo;
    Object.assign(row.pr,{number,title,author,updatedAt:updated,createdAt:created,headBranch:`feature/${number}`,reviewSummary:{state:review},checks:{state:checks},url:`https://github.com/team/${repo}/pull/${number}`});row.badge.label=`PR#${number}`;return row;
  };
  host.rows=[
    entry(11,'Alpha','zeta','bob','2026-10-01T12:00:00Z','2026-09-01T12:00:00Z',{assigned:true},'REVIEW_REQUIRED','PENDING'),
    entry(16,'Undated','zeta','bob',null,null,{authored:true},'NONE','UNKNOWN'),
    entry(13,'Middle','zeta','alice','2026-11-02T23:59:59Z','2026-10-03T12:00:00Z',{authored:true},'CHANGES_REQUESTED','FAILURE'),
    entry(15,'Draft review','gamma','charlie','2026-11-01T12:00:00Z','2026-10-05T12:00:00Z',{reviewRequested:true},'UNKNOWN','UNKNOWN'),
    entry(12,'Zulu','beta','zoe','2026-11-03T13:00:00Z','2026-10-02T12:00:00Z',{assigned:true},'APPROVED','SUCCESS'),
    entry(14,'Review me','alpha','alice','2026-11-03T15:00:00Z','2026-10-04T12:00:00Z',{reviewRequested:true,assigned:true},'REVIEW_REQUIRED','PENDING'),
  ];host.rows.find(r=>r.pr.number===15).pr.draft=true;data.hosts=[host];return data;
}
const prNumbers=area=>area.locator('.github-browser-row').evaluateAll(rows=>rows.map(row=>Number(row.dataset.number)));

for(const mobile of [false,true])test(`PR table sorting, column filters and review section ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});let reads=0;
  await page.route('**/api/github/pulls',route=>{reads++;return route.fulfill({json:tableControlData()});});
  await page.goto(base+'/?view=github');const requested=page.locator('.github-pr-category[data-category=requested]'),other=page.locator('.github-pr-category[data-category=other]');
  await expect(other.locator('.github-browser-row')).toHaveCount(4);expect(await prNumbers(requested)).toEqual([14,15]);expect(await prNumbers(other)).toEqual([12,13,11,16]);
  await expect(page.locator('.github-pr-category').first()).toHaveAttribute('data-category','requested');await expect(page.locator('.github-browser-row[data-number="14"]')).toHaveCount(1);await expect(requested).toContainText('Assigned to me · Review requested');
  await other.getByRole('button',{name:'Sort by Updated',exact:true}).click();expect(await prNumbers(other)).toEqual([11,13,12,16]);await expect(other.locator('th[aria-sort=ascending]')).toContainText('Updated');
  await page.getByRole('combobox',{name:'Sort PRs by',exact:true}).selectOption('created');expect(await prNumbers(other)).toEqual([13,12,11,16]);
  await page.getByRole('combobox',{name:'Sort PRs by',exact:true}).selectOption('title');expect(await prNumbers(other)).toEqual([11,13,16,12]);
  await page.getByRole('combobox',{name:'Sort PRs by',exact:true}).selectOption('updated');
  await page.locator('.github-column-filters>summary').click();await page.getByLabel('Filter Author',{exact:true}).fill('ALICE');await expect(page.locator('.github-browser-row')).toHaveCount(2);
  await page.getByLabel('Filter CI',{exact:true}).selectOption('Failing');await expect(page.locator('.github-browser-row')).toHaveCount(1);expect(await prNumbers(other)).toEqual([13]);
  await page.getByRole('button',{name:'Clear filters',exact:true}).click();await page.getByLabel('Filter Updated from',{exact:true}).fill('2026-11-02');await page.getByLabel('Filter Updated through',{exact:true}).fill('2026-11-02');expect(await prNumbers(other)).toEqual([13]);await expect(requested).toHaveCount(0);
  await page.getByRole('button',{name:'Clear filters',exact:true}).click();await page.getByLabel('Filter Included because',{exact:true}).selectOption('reviewRequested');expect(await prNumbers(requested)).toEqual([14,15]);await expect(other).toHaveCount(0);
  await page.getByRole('button',{name:'Clear filters',exact:true}).click();
  const title=page.getByLabel('Filter Pull request',{exact:true});await title.pressSequentially('feature/13');await expect(title).toBeFocused();await expect(title).toHaveValue('feature/13');expect(await prNumbers(other)).toEqual([13]);
  await page.getByRole('button',{name:'Clear filters',exact:true}).click();await page.getByLabel('Filter Repository',{exact:true}).fill('absent');await expect(page.locator('#github-browser')).toContainText('No PRs match the column filters.');
  await page.getByRole('button',{name:'Clear filters',exact:true}).click();
  await page.locator('.github-column-filters>summary').click();await page.screenshot({path:`.cache/github-pr-table-controls-${mobile?'mobile':'desktop'}-20261102.png`});
  expect(reads).toBe(1);expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
  await page.getByRole('combobox',{name:'Sort PRs by',exact:true}).selectOption('number');await page.reload();await expect(page.getByRole('combobox',{name:'Sort PRs by',exact:true})).toHaveValue('number');expect(await prNumbers(other)).toEqual([11,12,13,16]);
});

test('PR context menu opens a validated PR URL in a new tab and omits unsafe URLs',async({page})=>{
  const data=tableControlData();data.hosts[0].rows.find(r=>r.pr.number===11).pr.url='javascript:alert(1)';
  await page.route('**/api/github/pulls',route=>route.fulfill({json:data}));
  await page.route('https://github.com/team/beta/pull/12',route=>route.fulfill({body:'PR fixture'}));
  await page.goto(base+'/?view=github');const row=page.locator('.github-browser-row[data-number="12"]');await row.scrollIntoViewIfNeeded();await row.focus();await page.evaluate(()=>new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve))));await page.keyboard.press('Shift+F10');
  const popup=page.waitForEvent('popup');await page.getByRole('menuitem',{name:'Open PR in new tab',exact:true}).click();const tab=await popup;await tab.waitForLoadState();expect(tab.url()).toBe('https://github.com/team/beta/pull/12');expect(await tab.evaluate(()=>window.opener)).toBe(null);await tab.close();
  const unsafe=page.locator('.github-browser-row[data-number="11"]');await unsafe.focus();await page.evaluate(()=>new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve))));await page.keyboard.press('Shift+F10');await expect(page.getByRole('menuitem',{name:'Open PR in new tab',exact:true})).toHaveCount(0);
});

for(const mobile of [false,true])test(`unsubmitted reviews get loud row reminders that survive filters and clear after polling ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});await page.clock.install();
  const data=githubBrowserData();
  data.hosts[0].rows[0].pendingReviews={complete:true,stale:false,accounts:[{login:'personal',commentCount:3},{login:'alternate',commentCount:2}],fetchedAt:Date.now()};
  data.hosts[1].rows[0].pendingReviews={complete:false,stale:true,accounts:[{login:'work',commentCount:0}],fetchedAt:Date.now()};
  data.hosts[2].rows[0].pr.draft=true;data.hosts[2].rows[0].pendingReviews={complete:false,accounts:[],stale:false};
  let reads=0;await page.route('**/api/github/pulls',route=>{reads++;for(const host of data.hosts)host.nextPollAt=Date.now()+300000;return route.fulfill({json:data});});
  await page.addInitScript(()=>{localStorage.setItem('agentworks-github-collapsed',JSON.stringify(['host:github.com','github.com/team/repo']));localStorage.setItem('agentworks-github-table',JSON.stringify({field:'updated',direction:'desc',groupRepos:true}));});
  await page.goto(base+'/?view=github');const summary=page.locator('.github-draft-review-summary');await expect(summary).toContainText('2 PRs have unsubmitted reviews');await expect(page.locator('.github-browser-row.has-pending-review')).toHaveCount(2);
  await page.locator('.github-column-filters>summary').click();await page.getByLabel('Filter Author',{exact:true}).fill('nobody');await expect(page.locator('.github-browser-row')).toHaveCount(0);await expect(summary).toBeVisible();
  await summary.getByRole('button',{name:'Show these PRs'}).click();await expect(page.locator('.github-browser-row')).toHaveCount(2);
  const first=page.locator('.github-browser-row[data-number="100"]'),stale=page.locator('.github-browser-row[data-number="101"]');
  await expect(first).toBeVisible();await expect(first.locator('.github-draft-review-alert')).toContainText('5 draft comments');await expect(first.locator('.github-draft-review-alert')).toHaveAttribute('href','https://github.com/team/repo/pull/100/files');await expect(first.locator('.github-draft-review-alert')).toHaveAttribute('target','_blank');await expect(first.locator('.github-draft-review-alert')).toHaveAttribute('title',/personal: 3.*alternate: 2/);
  await expect(stale.locator('.github-draft-review-alert')).toContainText('Unsubmitted review');await expect(stale.locator('.github-draft-review-alert')).toContainText('last seen');await expect(stale.locator('.github-draft-review-alert')).not.toContainText('0 draft comments');
  await page.locator('.github-column-filters>summary').click();await expect(page.locator('.github-column-filters')).not.toHaveAttribute('open','');await first.scrollIntoViewIfNeeded();
  await page.screenshot({path:`.cache/github-unsubmitted-review-${mobile?'mobile':'desktop'}-20261103.png`});expect(reads).toBe(1);
  await page.locator('.github-column-filters>summary').click();
  await page.getByRole('button',{name:'Clear filters',exact:true}).click();await expect(page.locator('.github-browser-row[data-number="102"] .github-draft-review-alert')).toHaveCount(0);await expect(page.locator('#github-browser')).toContainText('Draft review status is unavailable for 1 PR.');
  for(const host of data.hosts)for(const row of host.rows){row.pendingReviews={complete:true,accounts:[],stale:false};row.stale=false;}
  await page.clock.fastForward(300001);await expect(summary).toHaveCount(0);await expect(page.locator('.github-browser-row.has-pending-review')).toHaveCount(0);await expect(page.locator('.github-browser-row')).toHaveCount(3);expect(reads).toBe(2);
});

for(const mobile of [false,true])test(`attaching a PR preserves all displayed badges until the scoped refresh succeeds ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});await trackingSocket(page);
  const edited=await api('/api/sessions',{provider:'demo',cwd:linked,title:'Attach without flicker'}),other=await api('/api/sessions',{provider:'demo',cwd:linked,title:'Keep other badges'});
  const badge=number=>({id:`github.pr.${number}`,label:`PR#${number}`,tone:'success',tooltip:`PR ${number}`,source:'@github',url:`https://ghe-a.example.com/team/repo/pull/${number}`});
  const data={status:'ready',repository:{host:'ghe-a.example.com',owner:'team',name:'repo'},connection:{host:'ghe-a.example.com',login:'work-a'},accounts:[],links:[],snapshot:{fetchedAt:Date.now(),complete:true,resources:[]},badgesAt:Date.now(),badges:[badge(11)]};
  let attaching=false,release;const blocked=new Promise(resolve=>release=resolve);let otherReads=0;
  await page.route('**/api/sessions/*/github',async route=>{
    const request=route.request(),id=new URL(request.url()).pathname.split('/')[3];
    if(id===edited.id){
      if(request.method()==='POST'){data.links=request.postDataJSON().links;attaching=true;return route.fulfill({json:{ok:true}});}
      if(attaching)await blocked;
      return route.fulfill({json:data});
    }
    if(id===other.id){otherReads++;return route.fulfill({json:{...data,links:[],badges:[badge(22)]}});}
    return route.fulfill({json:{status:'no_origin'}});
  });
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),edited.id);await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  if(mobile)await page.locator('#session-home').click();
  const editedRow=page.locator(`.session-item[data-session-id="${edited.id}"]`),otherRow=page.locator(`.session-item[data-session-id="${other.id}"]`);
  await expect(editedRow.locator('.session-badge')).toHaveText('PR#11');await expect(otherRow.locator('.session-badge')).toHaveText('PR#22');const beforeOtherReads=otherReads;
  if(mobile){await editedRow.locator('.session-select').click();await page.locator('#session-more').click();}
  await page.locator('#session-github').click();
  await page.evaluate(({edited,other})=>{
    window.badgeBlanks=[];
    for(const [id,label] of [[edited,'PR#11'],[other,'PR#22']]){
      const node=document.querySelector(`.session-item[data-session-id="${id}"] .session-badges`);
      new MutationObserver(()=>{if(!node.textContent.includes(label))window.badgeBlanks.push(label);}).observe(node,{childList:true,subtree:true});
    }
  },{edited:edited.id,other:other.id});
  try{
    await page.locator('#github-link-kind').selectOption('pullRequest');await page.locator('#github-link-number').fill('12');
    const refresh=page.waitForRequest(r=>r.method()==='GET'&&r.url()===base+`/api/sessions/${edited.id}/github`);
    await page.locator('#github-link-add').click();await refresh;
    await expect(editedRow.locator('.session-badge')).toHaveText('PR#11');await expect(otherRow.locator('.session-badge')).toHaveText('PR#22');expect(otherReads).toBe(beforeOtherReads);expect(await page.evaluate(()=>window.badgeBlanks)).toEqual([]);
    data.badges=[badge(11),badge(12)];data.badgesAt=Date.now();release();
    await expect(editedRow.locator('.session-badge')).toHaveText(['PR#11','PR#12']);await expect(otherRow.locator('.session-badge')).toHaveText('PR#22');expect(await page.evaluate(()=>window.badgeBlanks)).toEqual([]);
  }finally{release();}
});

for(const mobile of [false,true])test(`GitHub navigation warns about draft reviews without opening the page ${mobile?'mobile':'desktop'}`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});
  await page.clock.install();let reads=0,fail=false;
  const data=githubBrowserData();data.hosts[0].rows[0].pendingReviews={complete:true,accounts:[{login:'personal',commentCount:2}],stale:false};
  await page.route('**/api/github/pulls',route=>{
    reads++;if(fail)return route.fulfill({status:503,body:'Temporary failure'});
    for(const host of data.hosts)host.nextPollAt=Date.now()+300000;
    return route.fulfill({json:data});
  });
  await page.goto(base);const warning=page.locator('#github-nav-warning'),nav=page.locator('#nav-github');
  await expect(warning).toBeVisible();await expect(nav).toHaveAttribute('aria-label',/1 PR has unsubmitted reviews/);
  await expect(page.locator('#workspace-github')).toBeHidden();expect(reads).toBe(1);
  await page.screenshot({path:`.cache/github-nav-warning-${mobile?'mobile':'desktop'}-20261110.png`});
  fail=true;await page.clock.fastForward(300001);await expect(nav).toHaveAttribute('title',/last seen/);await expect(warning).toBeVisible();
  fail=false;data.hosts[0].rows[0].pendingReviews={complete:true,accounts:[],stale:false};
  await page.clock.fastForward(300001);await expect(warning).toBeHidden();await expect(nav).toHaveAttribute('aria-label','GitHub');
  await nav.click();await expect(page.locator('.github-pr-table')).toHaveCount(3);expect(reads).toBe(3);
});
