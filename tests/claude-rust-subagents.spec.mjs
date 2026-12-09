import {test,expect} from '@playwright/test';
import {spawn} from 'node:child_process';
import {mkdtemp,mkdir,writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {serverReady,stopChild,removeFixture} from './support/cleanup.mjs';
// The Rust Claude bridge against the fake stream-json CLI: no Node adapter, no inference.
const base='http://127.0.0.1:4497';
let dir,server,output='';
async function api(path,body){
  const response=await fetch(base+path,{method:body===undefined?'GET':'POST',headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body)});
  expect(response.ok,await response.clone().text()).toBeTruthy();return response.json();
}
async function state(id,status){await expect.poll(async()=>(await api('/api/sessions/'+id)).session.status).toBe(status);}
// Fake CLI fixtures use only their supplied environment, without interactive shell startup.
async function startServer(extraEnv={}){
  server=spawn(resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks'),[],{env:{...process.env,...extraEnv,CLAUDE_CODE_EXECUTABLE:resolve('tests/claude-acp.test.py'),CLAUDE_CONFIG_DIR:join(dir,'claude'),AGENTWORKS_RUNTIME_DIR:dir,AGENTWORKS_LOGIN_ENV:'0',AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4497',AGENTWORKS_ROOTS:dir,AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3')},stdio:['ignore','pipe','pipe']});
  server.stdout.on('data',b=>output+=b);server.stderr.on('data',b=>output+=b);
  let error;server.on('error',e=>error=e);
  await expect.poll(async()=>{if(error)throw error;if(server.exitCode!==null)throw Error(output);return serverReady(server,base);},{timeout:10000}).toBe(true);
}
test.beforeAll(async()=>{
  dir=await mkdtemp(join(tmpdir(),'agentworks-claude-rust-'));
  await startServer();
});

test.afterAll(async()=>{await stopChild(server);await removeFixture(dir);});

test('claude-rust background subagents get their own tab and approvals',async({page})=>{
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  const s=await api('/api/sessions',{provider:'claude-rust',cwd:dir});await state(s.id,'idle');
  await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),s.id);await page.reload();
  await api('/api/sessions/'+s.id+'/prompt',{text:'agent',requestId:'claude-rust-agent'});
  // The subagent asks after Claude's first result; the turn is still open, so it waits.
  await state(s.id,'waiting');
  const tab=page.getByRole('tab',{name:'Sub: Look around',exact:true});
  await expect(tab).toBeVisible();
  await expect(page.locator('#approval-area')).toContainText('Look around');
  await expect(page.locator('#messages')).toContainText('Waiting for the agent');
  await expect(page.locator('#messages')).not.toContainText('Found 3 files');
  await tab.click();
  await expect(page.locator('#subagent-view')).toContainText('Found 3 files');
  await page.locator('#approval-area').getByRole('button',{name:'Yes',exact:true}).click();
  await state(s.id,'idle');
  await page.getByRole('tab',{name:'Chat',exact:true}).click();
  await expect(page.locator('#messages')).toContainText('done');
  await page.reload();
  await expect(page.getByRole('tab',{name:'Sub: Look around',exact:true})).toBeVisible();
  expect(errors).toEqual([]);
});

// A saved Claude Code conversation: a background subagent that started a nested one.
async function savedConversation(cwd,session){
  const project=join(dir,'claude/projects',cwd.replace(/[^a-zA-Z0-9]/g,'-')),agents=join(project,session,'subagents');
  await mkdir(agents,{recursive:true});
  const row=(type,uuid,parentUuid,message,extra={})=>({type,uuid,parentUuid,sessionId:session,cwd,isSidechain:false,timestamp:'2026-10-22T10:00:00.000Z',message,...extra});
  const lines=rows=>rows.map(r=>JSON.stringify(r)+'\n').join('');
  const side=(...a)=>row(...a,{isSidechain:true});
  await writeFile(join(project,session+'.jsonl'),lines([
    row('user','m1',null,{role:'user',content:'go'}),
    row('assistant','m2','m1',{id:'msg_root',role:'assistant',content:[{type:'tool_use',id:'toolu_A',name:'Agent',input:{description:'Look',prompt:'Inspect the code'}}]}),
    row('user','m3','m2',{role:'user',content:[{type:'tool_result',tool_use_id:'toolu_A',content:'Async agent launched successfully'}]}),
    row('assistant','m4','m3',{id:'msg_done',role:'assistant',content:[{type:'text',text:'all done'}]}),
  ]));
  await writeFile(join(agents,'agent-aaa.meta.json'),JSON.stringify({toolUseId:'toolu_A',description:'Look',agentType:'general-purpose'}));
  await writeFile(join(agents,'agent-aaa.jsonl'),lines([
    side('user','c1',null,{role:'user',content:'Inspect the code'}),
    side('assistant','c2','c1',{id:'msg_c2',role:'assistant',content:[{type:'text',text:'Child says hi'}]}),
    side('assistant','c3','c2',{id:'msg_c3',role:'assistant',content:[{type:'tool_use',id:'toolu_B',name:'Agent',input:{description:'Nested',prompt:'Go deeper'}}]}),
    side('user','c4','c3',{role:'user',content:[{type:'tool_result',tool_use_id:'toolu_B',content:'nested done'}]}),
  ]));
  await writeFile(join(agents,'agent-bbb.meta.json'),JSON.stringify({toolUseId:'toolu_B',description:'Nested',agentType:'Explore'}));
  await writeFile(join(agents,'agent-bbb.jsonl'),lines([side('assistant','n2',null,{id:'msg_n2',role:'assistant',content:[{type:'text',text:'Nested says hi'}]})]));
}

test('importing a saved Claude conversation rebuilds its subagent tabs',async({page})=>{
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  const session='33333333-3333-4333-8333-333333333333';
  await savedConversation(dir,session);
  const imported=await api('/api/sessions/import',{provider:'claude-rust',providerSessionId:session,cwd:dir,title:'Imported'});
  const id=imported.session?.id??imported.id;await state(id,'idle');
  await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),id);await page.reload();
  await expect(page.locator('#messages')).toContainText('all done');
  await expect(page.locator('#messages')).not.toContainText('Child says hi');
  const look=page.getByRole('tab',{name:'Sub: Look',exact:true}),nested=page.getByRole('tab',{name:'Sub: Nested',exact:true});
  await expect(look).toBeVisible();await expect(nested).toBeVisible();
  await look.click();await expect(page.locator('#subagent-view')).toContainText('Child says hi');
  await nested.click();await expect(page.locator('#subagent-view')).toContainText('Nested says hi');
  await page.reload();await expect(page.getByRole('tab',{name:'Sub: Nested',exact:true})).toBeVisible();
  expect(errors).toEqual([]);
});

test('a crashed Claude CLI is reported and the session resumes deliberately',async({page})=>{
  const s=await api('/api/sessions',{provider:'claude-rust',cwd:dir});await state(s.id,'idle');
  await api('/api/sessions/'+s.id+'/prompt',{text:'hello',requestId:'before-crash'});await state(s.id,'idle');
  await api('/api/sessions/'+s.id+'/prompt',{text:'exit',requestId:'crash'});
  await state(s.id,'error');
  await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),s.id);await page.reload();
  await expect(page.locator('#messages')).toContainText('not retried');
  await api('/api/sessions/'+s.id+'/resume',{});await state(s.id,'idle');
  await api('/api/sessions/'+s.id+'/prompt',{text:'hello',requestId:'after-resume'});await state(s.id,'idle');
  const events=(await api('/api/sessions/'+s.id)).events||[];
  expect(JSON.stringify(events)).toContain('Claude Code exited unexpectedly');
});

test('claude-rust accepts role instructions as an appended system prompt',async()=>{
  const status=await api('/api/status');
  expect(status.providers.find(p=>p.id==='claude-rust').roles).toBe(true);
  const s=await api('/api/sessions',{provider:'claude-rust',cwd:dir,role:'reviewer'});await state(s.id,'idle');
  await api('/api/sessions/'+s.id+'/prompt',{text:'args',requestId:'role-args'});await state(s.id,'idle');
  const text=JSON.stringify((await api('/api/sessions/'+s.id)).events||[]);
  expect(text).toContain('--append-system-prompt');
  expect(text).toContain('You are reviewing changes');
});

test('claude-rust background commands become jobs that stop individually',async({page})=>{
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  const s=await api('/api/sessions',{provider:'claude-rust',cwd:dir});await state(s.id,'idle');
  await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),s.id);await page.reload();
  await api('/api/sessions/'+s.id+'/prompt',{text:'background',requestId:'claude-rust-background'});await state(s.id,'idle');
  const panel=page.locator('#background-jobs');await expect(panel).toBeVisible();await panel.locator('summary').click();
  await expect(panel.locator('.background-job')).toHaveCount(2);await expect(panel).not.toContainText('Watch');
  const build=panel.locator('.background-job').filter({hasText:'Build'}),sleep=panel.locator('.background-job').filter({hasText:'Sleep'});
  await expect(build.locator('.background-job-state')).toHaveText('Running');await expect(build).toContainText('/tmp/x y/tasks/b1.output');
  await expect(page.locator('#messages')).toContainText('Background · Running');
  await api('/api/sessions/'+s.id+'/prompt',{text:'later',requestId:'claude-rust-later'});await state(s.id,'idle');
  // The fake CLI's level drops Sleep before its completion; Agentworks keeps the first terminal state.
  // Finished jobs leave the panel and their outcome moves to the work log.
  await expect(sleep).toHaveCount(0);await expect(page.locator('#messages')).toContainText('Background job · Sleep · stopped');
  await expect(panel.locator('.background-job')).toHaveCount(2);
  await build.getByRole('button',{name:'Stop Build'}).click();
  await expect(build).toHaveCount(0);await expect(page.locator('#messages')).toContainText('Background job · Build · stopped');
  await expect(panel.locator('.background-job').filter({hasText:'spec'}).locator('.background-job-state')).toHaveText('Running');
  expect((await api('/api/sessions/'+s.id)).session.status).toBe('idle');
  await page.reload();await expect(panel).toBeVisible();
  expect(errors).toEqual([]);
});

test('messages and plans render once through reload with either ACP version',async({page})=>{
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  const s=await api('/api/sessions',{provider:'claude-rust',cwd:dir});await state(s.id,'idle');
  await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),s.id);await page.reload();
  await api('/api/sessions/'+s.id+'/prompt',{text:'hello',requestId:'protocol-message'});await state(s.id,'idle');
  await expect(page.locator('#messages')).toContainText('hello world');
  await expect(page.locator('#messages .message.user')).toHaveCount(1);
  await api('/api/sessions/'+s.id+'/prompt',{text:'tasks',requestId:'protocol-plan'});await state(s.id,'idle');
  await expect(page.locator('#messages')).toContainText('Writing tests');
  await page.reload();
  await expect(page.locator('#messages')).toContainText('hello world');
  await expect(page.locator('#messages')).toContainText('Writing tests');
  await expect(page.locator('#messages .message.user')).toHaveCount(2);
  expect(errors).toEqual([]);
});


test('Claude v2 standard terminals stream and background jobs stop through standard controls',async({page})=>{
  const initial=await api('/api/settings');
  async function save(settings){
    const response=await fetch(base+'/api/settings',{method:'PUT',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify(settings)});
    expect(response.ok,await response.clone().text()).toBeTruthy();
  }
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  try{
    await save({...initial,claudeAcpV2:true});
    const s=await api('/api/sessions',{provider:'claude-rust',cwd:dir});await state(s.id,'idle');
    await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),s.id);await page.reload();
    await expect(page.locator('#provider-protocol')).toHaveText('v2');
    await api('/api/sessions/'+s.id+'/prompt',{text:'fg-stream',requestId:'v2-stream'});await state(s.id,'idle');
    let events=(await api('/api/sessions/'+s.id)).events;
    expect(events.some(e=>e.kind==='acp'&&e.data.sessionUpdate==='terminal_output_chunk')).toBe(true);
    expect(events.some(e=>e.kind==='acp'&&e.data._meta?.terminal_output?.data==='line1\nline2\nline3\nline4\n')).toBe(true);
    await api('/api/sessions/'+s.id+'/prompt',{text:'background',requestId:'v2-background'});await state(s.id,'idle');
    const panel=page.locator('#background-jobs');await expect(panel).toBeVisible();await panel.locator('summary').click();
    await expect(panel.locator('.background-job')).toHaveCount(2);
    const build=panel.locator('.background-job').filter({hasText:'Build'});
    await expect(build).toContainText('/tmp/x y/tasks/b1.output');
    await build.getByRole('button',{name:'Stop Build'}).click();await expect(build).toHaveCount(0);
    await expect(page.locator('#messages')).toContainText('Background job · Build · stopped');
    events=(await api('/api/sessions/'+s.id)).events;
    expect(events.some(e=>e.kind==='acp'&&e.data.sessionUpdate==='state_update'&&e.data.background?.some(b=>b.type==='terminal'))).toBe(true);
    expect(events.some(e=>e.kind==='acp'&&e.data.sessionUpdate?.startsWith('_agentworks/async_task_'))).toBe(false);
    await page.reload();await expect(panel.locator('.background-job')).toHaveCount(1);
    expect(errors).toEqual([]);
  }finally{await save(initial);}
});

test('Claude ACP toggle applies to new and restarted sessions without restarting the service',async({page})=>{
  const initial=await api('/api/settings'),pid=server.pid;
  async function save(settings){
    const response=await fetch(base+'/api/settings',{method:'PUT',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify(settings)});
    expect(response.ok,await response.clone().text()).toBeTruthy();return response.json();
  }
  async function toggle(enabled){
    await page.locator('#nav-settings').click();await page.locator('#settings-tab-models').click();
    await page.getByLabel('Use ACP v2 (Preview)',{exact:true}).setChecked(enabled);
    await page.locator('#save-settings').click();await expect(page.locator('#settings-dialog')).toBeHidden();
    expect((await api('/api/settings')).claudeAcpV2).toBe(enabled);
  }
  async function usesV2(id,requestId){
    const before=(await api('/api/sessions/'+id)).events.at(-1)?.seq??0;
    await api('/api/sessions/'+id+'/prompt',{text:'hello',requestId});await state(id,'idle');
    const events=(await api('/api/sessions/'+id)).events.filter(e=>e.seq>before&&e.kind==='acp');
    expect(events.length).toBeGreaterThan(0);
    return events.some(e=>e.data.acpProtocolVersion===2);
  }
  try{
    await save({...initial,claudeAcpV2:false});
    const existing=await api('/api/sessions',{provider:'claude-rust',cwd:dir});await state(existing.id,'idle');
    expect(await usesV2(existing.id,'toggle-before')).toBe(false);
    await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),existing.id);await page.reload();
    await expect(page.locator('#provider-protocol')).toHaveText('v1');
    await expect(page.locator('#provider-label')).toContainText('Claude');
    await toggle(true);
    await expect(page.locator('#provider-protocol')).toHaveText('v1');
    const saved=await api('/api/settings');delete saved.claudeAcpV2;
    expect((await save(saved)).claudeAcpV2).toBe(true); // older forms preserve the choice
    const fresh=await api('/api/sessions',{provider:'claude-rust',cwd:dir});await state(fresh.id,'idle');
    expect(await usesV2(fresh.id,'toggle-new-v2')).toBe(true);
    expect(await usesV2(existing.id,'toggle-live-stays-v1')).toBe(false);
    await api('/api/sessions/'+existing.id+'/restart',{});await state(existing.id,'idle');
    expect(await usesV2(existing.id,'toggle-restarted-v2')).toBe(true);
    await expect(page.locator('#provider-protocol')).toHaveText('v2');
    expect((await api('/api/sessions/'+existing.id)).session.acpProtocolVersion).toBe(2);
    await page.reload();await expect(page.locator('#provider-protocol')).toHaveText('v2');
    await page.locator('#conversation .session-bar').screenshot({path:'.cache/acp-v2-session-bar.png'});
    await page.setViewportSize({width:390,height:844});
    await expect(page.locator('#provider-protocol')).toBeVisible();
    await page.setViewportSize({width:1280,height:720});
    await toggle(false);
    await expect(page.locator('#provider-protocol')).toHaveText('v2');
    expect(await usesV2(fresh.id,'toggle-live-stays-v2')).toBe(true);
    await api('/api/sessions/'+fresh.id+'/restart',{});await state(fresh.id,'idle');
    expect(await usesV2(fresh.id,'toggle-restarted-v1')).toBe(false);
    const legacy=await api('/api/sessions',{provider:'claude-rust',cwd:dir});await state(legacy.id,'idle');
    expect(await usesV2(legacy.id,'toggle-new-v1')).toBe(false);
    expect(server.pid).toBe(pid);expect(server.exitCode).toBeNull();
    // Persistence also overrides the old environment opt-in on a later service start.
    await stopChild(server);await startServer({AGENTWORKS_ACP_V2:'1'});
    expect((await api('/api/settings')).claudeAcpV2).toBe(false);
    await page.reload();await expect(page.locator('#provider-protocol')).toHaveText('v2');
    await page.locator('#nav-settings').click();await page.locator('#settings-tab-models').click();
    await expect(page.getByLabel('Use ACP v2 (Preview)',{exact:true})).not.toBeChecked();
  }finally{
    await save(initial);
  }
});
