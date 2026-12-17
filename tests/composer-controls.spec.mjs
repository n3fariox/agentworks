import {test,expect} from '@playwright/test';
import {createServer} from 'node:http';
import {readFile} from 'node:fs/promises';
import {resolve,extname} from 'node:path';
const base='http://127.0.0.1:4523';let server;
test.beforeAll(async()=>{
  server=createServer(async(req,res)=>{
    // Session selection adds a query string that must survive document reloads.
    const {pathname}=new URL(req.url,base);
    const name=pathname==='/'?'index.html':pathname.slice(1);
    if(!/^[\w.-]+$/.test(name)){res.writeHead(404);res.end();return;}
    try{const data=await readFile(resolve('web',name));res.setHeader('Content-Type',({'.js':'text/javascript','.css':'text/css','.html':'text/html'})[extname(name)]||'text/plain');res.end(data);}catch{res.writeHead(404);res.end();}
  });await new Promise(ok=>server.listen(4523,'127.0.0.1',ok));
});
test.afterAll(async()=>{await new Promise(ok=>server.close(ok));});
async function fixture(page,{delaySend=false,finishFirst=false,partialOutput=true,commands=[],provider='demo'}={}){
  const sessions=['one','two'].map(id=>({id,title:id,provider,cwd:'/fixture',status:'idle',hostId:'local'}));
  const history=new Map(sessions.map(s=>[s.id,[]])),sockets=new Map(),writes=[];let release,seq=0;
  const send=(kind,data,id='one')=>{const event={kind,data,seq:++seq};history.get(id).push(event);if(kind==='status')sessions.find(s=>s.id===id).status=data.status;sockets.get(id)?.send(JSON.stringify(event));return event;};
  const snapshot=s=>({kind:'snapshot',session:s,events:history.get(s.id),approvals:[],commands});
  await page.addInitScript(()=>localStorage.setItem('agentworks-session','one'));
  await page.routeWebSocket('**/api/sessions/*/events',ws=>{const s=sessions.find(s=>ws.url().includes('/'+s.id+'/'));sockets.set(s.id,ws);ws.send(JSON.stringify(snapshot(s)));});
  await page.route('**/api/**',async route=>{
    const req=route.request(),url=new URL(req.url()),path=url.pathname,json=data=>route.fulfill({json:data});
    if(path==='/api/status')return json({roots:['/fixture'],defaultModels:{},providers:[{id:'demo',name:'Demo agent',installed:true}]});
    if(path==='/api/catalog')return json({projects:[],hosts:[{id:'local',name:'Local',status:'connected'}],locations:[]});
    if(path==='/api/sessions')return json(sessions);
    if(path==='/api/automations')return json([]);
    if(path.endsWith('/prompt')){
      const body=req.postDataJSON();writes.push({path,body});send('user',body);send('status',{status:'running'});
      if(partialOutput)send('acp',{sessionUpdate:'agent_message_chunk',content:{type:'text',text:'Partial answer'}});
      if(delaySend)await new Promise(ok=>release=ok);return json({accepted:true});
    }
    if(path.endsWith('/cancel')){
      const user=history.get('one').findLast(e=>e.kind==='user');writes.push({path,seq:url.searchParams.get('userSeq')});
      if(finishFirst){send('turn_end',{stopReason:'end_turn'});send('status',{status:'idle'});}else send('status',{status:'cancelling'});
      send('stop_requested',{userSeq:user.seq,...user.data,alreadyFinished:finishFirst,historyRewound:false});return json({ok:true});
    }
    const s=sessions.find(s=>path===`/api/sessions/${s.id}`);if(s)return json(snapshot(s));
    if(path==='/api/markdown/batch')return json({results:route.request().postDataJSON().items.map(i=>({html:`<p>${String(i.text||'').replace(/[&<>]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;'}[c]))}</p>`}))});return json({});
  });
  await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  return {send,writes,release:()=>release?.()};
}
const prompt=page=>page.locator('#prompt');
const editor=page=>page.locator('#prompt-editor .cm-content');
const sourceMode=page=>page.addInitScript(()=>localStorage.setItem('agentworks-composer-source','true'));
const recovery=page=>page.locator('.notice-card').filter({hasText:'History'});
async function reloadComposer(page){
  const response=await page.reload();expect(response.status()).toBe(200);
  await expect(prompt(page)).toBeAttached();
}
test('session URL reload preserves the selected session and its draft',async({page})=>{
  await fixture(page);
  await page.locator('#sessions .session-item[data-session-id="two"]').click();
  await editor(page).fill('session two draft');await expect(prompt(page)).toHaveValue('session two draft');
  await expect(page).toHaveURL(`${base}/?session=two`);
  await reloadComposer(page);await expect(page.locator('#session-heading-title')).toHaveText('two');
  await expect(prompt(page)).toHaveValue('session two draft');await expect(editor(page)).toHaveText('session two draft');
});
test('Stop before output restores exact whitespace and waits for deliberate retry',async({page})=>{
  const f=await fixture(page,{partialOutput:false}),text='  Original prompt\n\nwith trailing spaces  \n';
  await editor(page).fill(text);await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');
  await page.locator('#stop').click();await expect(prompt(page)).toHaveValue(text);await expect(recovery(page)).toContainText('Stop requested');
  await expect(page.locator('#send')).toBeDisabled();
  f.send('acp',{sessionUpdate:'agent_message_chunk',content:{type:'text',text:' late'}});
  f.send('turn_end',{stopReason:'cancelled'});f.send('status',{status:'idle'});
  await expect(page.locator('#messages')).toContainText('late');
  await expect(recovery(page)).toContainText('Cancelled.');await expect(prompt(page)).toHaveValue(text);expect(f.writes.filter(w=>w.path.endsWith('/prompt'))).toHaveLength(1);
  await editor(page).fill('Edited retry');await page.locator('#send').click();expect(f.writes[2].body.requestId).not.toBe(f.writes[0].body.requestId);
});
test('Stop after output keeps composer empty and loads previous prompt on demand',async({page})=>{
  const f=await fixture(page,{partialOutput:true}),text='  Original prompt\n\nwith trailing spaces  \n';
  await editor(page).fill(text);await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');
  await expect(page.locator('#messages')).toContainText('Partial answer');
  await page.locator('#stop').click();
  await expect(prompt(page)).toHaveValue('');
  await expect(recovery(page)).toContainText('Stop requested');
  await expect(recovery(page).getByRole('button',{name:'Load previous prompt'})).toBeVisible();
  f.send('turn_end',{stopReason:'cancelled'});f.send('status',{status:'idle'});
  await expect(recovery(page)).toContainText('Cancelled.');
  await expect(prompt(page)).toHaveValue('');
  await recovery(page).getByRole('button',{name:'Load previous prompt'}).click();
  await expect(prompt(page)).toHaveValue(text);
  await expect(recovery(page).getByRole('button',{name:'Dismiss'})).toBeVisible();
});
test('Stop after tool call keeps composer empty and dismisses without confirm',async({page})=>{
  const f=await fixture(page,{partialOutput:false});
  await editor(page).fill('run checks');await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');
  f.send('acp',{sessionUpdate:'tool_call',toolCallId:'t1',title:'Shell',status:'in_progress'});
  await expect(page.locator('#messages')).toContainText('Shell');
  let dialogSeen=false;page.on('dialog',d=>{dialogSeen=true;d.dismiss();});
  await page.locator('#stop').click();
  await expect(prompt(page)).toHaveValue('');
  await expect(recovery(page).getByRole('button',{name:'Load previous prompt'})).toBeVisible();
  await recovery(page).getByRole('button',{name:'Dismiss'}).click();
  await expect(recovery(page)).toHaveCount(0);
  expect(dialogSeen).toBe(false);
});
test('completion winning Stop is explicit; replay does not replace edited draft',async({page})=>{
  const f=await fixture(page,{finishFirst:true});await editor(page).fill('original');await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');
  await page.locator('#stop').click();await expect(prompt(page)).toHaveValue('');await expect(recovery(page)).toContainText('completed while Stop');
  await expect(recovery(page).getByRole('button',{name:'Load previous prompt'})).toBeVisible();
  await editor(page).fill('edited draft');await expect(prompt(page)).toHaveValue('edited draft');
  await expect(recovery(page).getByRole('button',{name:/Edit recovered prompt/})).toBeVisible();
  await expect(page).toHaveURL(`${base}/?session=one`);await reloadComposer(page);
  await expect(page.locator('#messages')).toContainText('Partial answer');await expect(recovery(page)).toContainText('completed while Stop');
  await expect(prompt(page)).toHaveValue('edited draft');await expect(editor(page)).toHaveText('edited draft');
  expect(f.writes.filter(w=>w.path.endsWith('/prompt'))).toHaveLength(1);
});
test('a newer draft is preserved and recovery swaps it without discarding it',async({page})=>{
  const f=await fixture(page);await editor(page).fill('original');await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');
  await editor(page).fill('newer draft');await page.locator('#stop').click();await expect(prompt(page)).toHaveValue('newer draft');
  await recovery(page).getByRole('button',{name:/Edit recovered prompt/}).click();await expect(prompt(page)).toHaveValue('original');
  await recovery(page).getByRole('button',{name:/Edit recovered prompt/}).click();await expect(prompt(page)).toHaveValue('newer draft');expect(f.writes).toHaveLength(2);
});
test('late POST acknowledgement cannot clear the restored prompt or reuse its identity',async({page})=>{
  const f=await fixture(page,{delaySend:true,partialOutput:false});await editor(page).fill('original');await page.locator('#send').click();await expect(page.locator('#stop')).toBeVisible();
  await page.locator('#stop').click();await expect(recovery(page)).toContainText('Stop requested');f.release();
  await expect(page.locator('#send')).toBeDisabled();await expect(prompt(page)).toHaveValue('original');
  f.send('turn_end',{stopReason:'cancelled'});f.send('status',{status:'idle'});await expect(page.locator('#send')).toBeEnabled();await page.locator('#send').click();
  await expect.poll(()=>f.writes.length).toBe(3);expect(f.writes[2].body.requestId).not.toBe(f.writes[0].body.requestId);f.release();
});
for(const mobile of [false,true])test(`textarea grows, caps, shrinks and respects manual size ${mobile?'phone':'desktop'}`,async({page})=>{
  await sourceMode(page);if(mobile)await page.setViewportSize({width:390,height:844});await fixture(page);
  const height=()=>prompt(page).evaluate(n=>n.getBoundingClientRect().height),initial=await height();
  await prompt(page).fill(Array(8).fill('line').join('\n'));await expect.poll(height).toBeGreaterThan(initial+50);
  await prompt(page).fill(Array(100).fill('line').join('\n'));await expect.poll(height).toBeLessThanOrEqual(mobile?338:322);
  await expect(prompt(page)).toHaveCSS('resize','vertical');expect(await prompt(page).evaluate(n=>n.scrollHeight>n.clientHeight)).toBe(true);
  await prompt(page).fill('short');await expect.poll(height).toBe(initial);
  // Chromium's native resize handle writes inline height. Exercise its observer
  // contract directly since headless platforms expose different drag hitboxes.
  await prompt(page).evaluate(n=>n.style.height='180px');await expect.poll(height).toBe(180);
  await prompt(page).fill('small');await expect.poll(height).toBe(180);
  await prompt(page).fill(Array(30).fill('line').join('\n'));await expect.poll(height).toBeGreaterThan(180);
  await prompt(page).fill('small');await expect.poll(height).toBe(180);
});
test('exact editor text survives mention expansion and a later queued submission',async({page})=>{
  await fixture(page);
  const result=await page.evaluate(async()=>{
    const {setupPromptRecovery}=await import('/input-queue.js');
    const form=document.createElement('form'),area=document.createElement('textarea');form.append(area);document.body.append(form);
    const values=new Map(),storage={getItem:k=>values.get(k),setItem:(k,v)=>values.set(k,v)};
    const recovery=setupPromptRecovery({area,storage,getSession:()=> 'fixture',onChange:()=>{}});
    const draft='  @two\nPlease inspect this  \n';
    recovery.submitted('fixture',{requestId:'active',text:'[expanded peer context]'},draft);
    recovery.submitted('fixture',{requestId:'queued',text:'queued follow-up'},'queued follow-up');
    recovery.consume('fixture',{kind:'user',seq:1,data:{requestId:'active'}});
    recovery.consume('fixture',{kind:'stop_requested',data:{userSeq:1,requestId:'active',text:'[expanded peer context]'}});
    return {value:area.value,recovered:recovery.recovered('fixture','active'),draft};
  });expect(result.value).toBe(result.draft);expect(result.recovered).toBe(true);
});
test('a stale cancellation marker in replay cannot recover a prompt from an older turn',async({page})=>{
  const f=await fixture(page);await editor(page).fill('old prompt');await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');
  await page.locator('#stop').click();f.send('turn_end',{stopReason:'cancelled'});f.send('status',{status:'idle'});await expect(page.locator('#send')).toBeEnabled();
  await editor(page).fill('new prompt');await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');
  // A fresh tab has not acknowledged old recovery markers. The later user event
  // still makes the older marker ineligible to restore anything.
  await page.evaluate(()=>{for(const key of Object.keys(sessionStorage))if(/recovered-stops|stop-recovery/.test(key))sessionStorage.removeItem(key);});
  await expect(page).toHaveURL(`${base}/?session=one`);await reloadComposer(page);
  await expect(page.locator('#messages')).toContainText('new prompt');await expect(page.locator('#messages')).toContainText('Partial answer');
  await expect(prompt(page)).toHaveValue('');await expect(editor(page).locator('.cm-placeholder')).toBeVisible();await expect(recovery(page)).toHaveCount(0);
  expect(f.writes.filter(w=>w.path.endsWith('/prompt'))).toHaveLength(2);
});
test('cancellation failure leaves the prompt and history available for inspection',async({page})=>{
  const f=await fixture(page);await editor(page).fill('original');await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');await page.locator('#stop').click();
  f.send('error',{message:'Provider did not stop within grace period'});f.send('status',{status:'error'});
  await expect(prompt(page)).toHaveValue('');await expect(page.locator('#messages')).toContainText('Partial answer');await expect(recovery(page)).toContainText('ended with an error');
  await recovery(page).getByRole('button',{name:'Load previous prompt'}).click();
  await expect(prompt(page)).toHaveValue('original');
});
test('repeated cancellations preserve previously recovered drafts',async({page})=>{
  const f=await fixture(page,{partialOutput:false});await editor(page).fill('first prompt');await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');
  await editor(page).fill('separate draft');await page.locator('#stop').click();f.send('turn_end',{stopReason:'cancelled'});f.send('status',{status:'idle'});await expect(page.locator('#send')).toBeEnabled();
  await editor(page).fill('second prompt');await page.locator('#send').click();await expect(prompt(page)).toHaveValue('');await page.locator('#stop').click();await expect(prompt(page)).toHaveValue('second prompt');
  await recovery(page).getByRole('button',{name:/Edit recovered prompt/}).click();await expect(prompt(page)).toHaveValue('first prompt');
  await recovery(page).getByRole('button',{name:/Edit recovered prompt/}).click();await expect(prompt(page)).toHaveValue('second prompt');
});
test('native textarea drag retains the chosen height when typing resumes',async({page})=>{
  await sourceMode(page);await fixture(page);const box=await prompt(page).boundingBox();
  await page.mouse.move(box.x+box.width-3,box.y+box.height-3);await page.mouse.down();await page.mouse.move(box.x+box.width-3,box.y+box.height+90,{steps:8});await page.mouse.up();
  const height=await prompt(page).evaluate(n=>n.getBoundingClientRect().height);expect(height).toBeGreaterThan(box.height+40);
  await prompt(page).fill('Writing after a manual drag');await expect.poll(()=>prompt(page).evaluate(n=>n.getBoundingClientRect().height)).toBe(height);
});

for(const provider of ['claude-rust','antigravity'])test(`${provider} slash skills complete mid-text, but paths and non-matches stay closed`,async({page})=>{
  await page.addInitScript(()=>localStorage.setItem('agentworks-composer-source','true'));
  await fixture(page,{provider,commands:[{name:'review'},{name:'deploy-app'}]});
  const area=prompt(page),list=page.locator('#command-list');
  await area.fill('Please run /dep');await expect(list.getByRole('button')).toHaveText('/deploy-app');
  await list.getByRole('button').click();await expect(area).toHaveValue('Please run /deploy-app ');
  await area.fill('First line\n/rev');await expect(list.getByRole('button')).toHaveText('/review');
  for(const text of ['Look at /tmp/x','Look at /zzz','word/rev']){await area.fill(text);await expect(list).toBeHidden();}
});
for(const source of [true,false])test(`skills complete at the caret while slash commands stay at the start (${source?'source':'formatted'})`,async({page})=>{
  await page.addInitScript(source=>localStorage.setItem('agentworks-composer-source',String(source)),source);
  const f=await fixture(page,{commands:[{name:'help'},{name:'$demo-skill'},{name:'$other-skill'}]});
  const area=prompt(page),input=source?area:page.locator('#prompt-editor .cm-content'),list=page.locator('#command-list');
  await input.fill('/');await expect(list.getByRole('button')).toHaveCount(3);
  await input.fill('/demo');await expect(list.getByRole('button')).toHaveText('$demo-skill');
  await list.getByRole('button').click();await expect(area).toHaveValue('$demo-skill ');
  await input.fill('$demo');await expect(list.getByRole('button')).toHaveCount(1);
  await list.getByRole('button').click();await expect(area).toHaveValue('$demo-skill ');
  await input.fill('Please use $demo');await expect(list.getByRole('button')).toHaveCount(1);
  await list.getByRole('button').click();await expect(area).toHaveValue('Please use $demo-skill ');
  await input.fill('First line\nUse $demo for this task');
  await area.evaluate(n=>{n.setSelectionRange(20,20);n.dispatchEvent(new Event('click'));});
  await expect(list.getByRole('button')).toHaveCount(1);await list.getByRole('button').click();
  await expect(area).toHaveValue('First line\nUse $demo-skill for this task');
  expect(await area.evaluate(n=>n.selectionStart)).toBe(27);
  for(const text of ['Please /help','First line\n/help','word$demo']){
    await input.fill(text);await expect(list).toBeHidden();
  }
  await input.fill('/he');await expect(list.getByRole('button')).toHaveText('/help');
  await list.getByRole('button').click();await expect(area).toHaveValue('/help ');
  await input.fill('Please use $');await expect(list.getByRole('button')).toHaveCount(2);
  await area.evaluate(n=>{n.setSelectionRange(0,12);n.dispatchEvent(new Event('click'));});
  await expect(list).toBeHidden();expect(f.writes).toHaveLength(0);
});
test.describe('Android EditContext input',()=>{
  test.use({userAgent:'Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Mobile Safari/537.36'});
  test('switching sessions keeps keyboard edits inside the new draft',async({page})=>{
    const errors=[];page.on('pageerror',error=>errors.push(error.message));
    await fixture(page);
    const area=prompt(page),input=editor(page);
    expect(await input.evaluate(n=>!!n.editContext)).toBe(true);
    await input.click();await page.keyboard.type('A draft long enough to outrun the next one');
    await expect(area).toHaveValue('A draft long enough to outrun the next one');
    await page.locator('#sessions .session-item[data-session-id="two"]').click();
    await expect(area).toHaveValue('');
    // Chrome's keyboard edits are positioned against the EditContext text.
    expect(await input.evaluate(n=>n.editContext.text)).toBe('');
    await input.click();await page.keyboard.type('hi');
    expect(await input.evaluate(n=>n.editContext.text)).toBe('hi');
    await expect(area).toHaveValue('hi');await expect(input).toHaveText('hi');
    await page.locator('#sessions .session-item[data-session-id="one"]').click();
    await input.click();await page.keyboard.press('End');await page.keyboard.type('!');
    await expect(area).toHaveValue(/!$/);
    expect(errors).toEqual([]);
  });
});
