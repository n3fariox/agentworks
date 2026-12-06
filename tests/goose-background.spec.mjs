// Background Goose subagents and background shell jobs, against a loopback model.
import {test,expect} from '@playwright/test';
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createServer} from 'node:http';
import {mkdtemp,mkdir,readFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {randomUUID} from 'node:crypto';
import {serverReady,stopChild,removeFixture} from './support/cleanup.mjs';

const port=process.env.AGENTWORKS_GOOSE_BACKGROUND_TEST_PORT||'4495';
const base=`http://127.0.0.1:${port}`;
let dir,server,fixture,env,fixtureError,output='';

async function api(path,body){
  const response=await fetch(base+path,{method:body===undefined?'GET':'POST',headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body)});
  expect(response.ok,await response.clone().text()).toBeTruthy();return response.json();
}
async function start(){
  output='';
  server=spawn(resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks'),[],{env,stdio:['ignore','pipe','pipe']});
  let error;server.on('error',e=>error=e);server.stdout.on('data',b=>output+=b);server.stderr.on('data',b=>output+=b);
  await expect.poll(async()=>{if(error)throw error;if(server.exitCode!==null)throw Error(output);return serverReady(server,base);},{timeout:15000}).toBe(true);
}
async function state(id,status,timeout=30000){
  await expect.poll(async()=>{if(fixtureError)throw fixtureError;return (await api('/api/sessions/'+id)).session.status;},{timeout}).toBe(status);
}
async function open(page,id){await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),id);await page.reload();}
async function allow(page){
  const button=page.getByRole('button',{name:/^allow[ _]once$/i}).first();
  await expect(button).toBeVisible({timeout:20000});await button.click();
}
async function newSession(page,text){
  const session=await api('/api/sessions',{provider:'goose',cwd:join(dir,'project')});await state(session.id,'idle');await open(page,session.id);
  await api('/api/sessions/'+session.id+'/prompt',{text,requestId:randomUUID()});
  return session;
}
const events=async id=>(await api('/api/sessions/'+id)).events;
const agentText=evs=>evs.filter(e=>e.data?.sessionUpdate==='agent_message_chunk'&&!e.data.parentSessionId).map(e=>e.data.content?.text||'').join('');
const alive=pid=>{try{process.kill(pid,0);return true;}catch{return false;}};
async function pidFrom(path){
  let pid;await expect.poll(async()=>{try{pid=Number((await readFile(path,'utf8')).trim());}catch{pid=0;}return pid>0;},{timeout:15000}).toBe(true);return pid;
}

test.beforeAll(async()=>{
  dir=await mkdtemp(join(tmpdir(),'agentworks-goose-background-'));await mkdir(join(dir,'project'));
  fixture=createServer(async(req,res)=>{
    try{
      if(req.method==='GET'){res.writeHead(200,{'Content-Type':'application/json'});res.end(JSON.stringify({data:[{id:'fixture-model'}]}));return;}
      let raw='';for await(const chunk of req)raw+=chunk;const body=JSON.parse(raw);
      const isChild=body.tools?.some(t=>t.function.name==='final_output');
      const all=JSON.stringify(body.messages);
      const tools=body.messages.filter(m=>m.role==='tool').length;
      const call=(name,args,id)=>({index:0,id,type:'function',function:{name,arguments:JSON.stringify(args)}});
      let delta,finish='stop';
      if(isChild){
        if(all.includes('goose-child-hang'))return; // Hold until the parent is stopped.
        if(!tools){delta={role:'assistant',tool_calls:[call('shell',{command:'printf CHILD_BG_TOOL'},'child-shell')]};finish='tool_calls';}
        else{delta={role:'assistant',tool_calls:[call('final_output',{summary:'CHILD_BG_RESULT'},'child-final')]};finish='tool_calls';}
      }else{
        // The latest user prompt names the scenario.
        const prompts=body.messages.filter(m=>m.role==='user').map(m=>JSON.stringify(m.content)).filter(t=>/bg-[a-z0-9]+/.test(t));
        const scenario=prompts.at(-1)?.match(/bg-[a-z0-9]+/)[0];
        const fresh=!body.messages.slice(body.messages.findLastIndex(m=>m.role==='user'&&/bg-[a-z0-9]+/.test(JSON.stringify(m.content)))).some(m=>m.role==='tool');
        const text=content=>({role:'assistant',content});
        if(scenario==='bg-delegate'||scenario==='bg-cancel'){
          if(fresh){
            assert(body.tools.some(t=>t.function.name==='delegate'&&JSON.stringify(t.function.parameters).includes('background')));
            const instructions=scenario==='bg-cancel'?'goose-child-hang':'goose-child-bg';
            delta={role:'assistant',tool_calls:[call('delegate',{instructions,background:true,max_turns:4},'delegate-'+scenario)]};finish='tool_calls';
          }else if(all.includes('Background subagent'))delta=text(all.includes('CHILD_BG_RESULT')?'PARENT_SAW_CHILD':'PARENT_MISSING_CHILD');
          else delta=text('PARENT_WORKING');
        }else if(scenario==='bg-job'||scenario==='bg-server'||scenario==='bg-orphan'){
          if(fresh){
            assert(body.tools.some(t=>t.function.name==='shell'&&JSON.stringify(t.function.parameters).includes('background')));
            const command=scenario==='bg-job'?'sleep 2; echo JOB_OUTPUT_LINE; exit 3':`echo $$ > ${join(dir,scenario+'.pid')}; sleep 120`;
            delta={role:'assistant',tool_calls:[call('shell',{command,background:true},'shell-'+scenario)]};finish='tool_calls';
          }else delta=text('PARENT_JOB_STARTED');
        }else if(scenario==='bg-check'){
          delta=text(/Background job job-[0-9a-f]+ \(`sleep 2; echo JOB_OUTPUT_LINE; exit 3`\) exited with code 3/.test(all)&&all.includes('JOB_OUTPUT_LINE')?'PARENT_SAW_JOB':'PARENT_NO_JOB');
        }else delta=text('PARENT_UNKNOWN');
      }
      res.writeHead(200,{'Content-Type':'text/event-stream'});
      const chunk={id:randomUUID(),object:'chat.completion.chunk',created:1,model:'fixture-model'};
      res.write('data: '+JSON.stringify({...chunk,choices:[{index:0,delta,finish_reason:null}]})+'\n\n');
      res.write('data: '+JSON.stringify({...chunk,choices:[{index:0,delta:{},finish_reason:finish}],usage:{prompt_tokens:20,completion_tokens:5,total_tokens:25}})+'\n\n');res.end('data: [DONE]\n\n');
    }catch(error){fixtureError=error;res.writeHead(500);res.end('fixture error');}
  });
  await new Promise(r=>fixture.listen(0,'127.0.0.1',r));
  env={...process.env,AGENTWORKS_RUNTIME_DIR:dir,AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:port,AGENTWORKS_ROOTS:join(dir,'project'),AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3'),GOOSE_PATH_ROOT:join(dir,'goose'),GOOSE_PROVIDER:'openai',GOOSE_MODEL:'fixture-model',GOOSE_MODE:'approve',GOOSE_DISABLE_SESSION_NAMING:'true',GOOSE_DISABLE_KEYRING:'1',OPENAI_API_KEY:'fixture',OPENAI_BASE_URL:`http://127.0.0.1:${fixture.address().port}/v1`,OPENAI_CUSTOM_HEADERS:''};
  delete env.AGENTWORKS_ACP_COMMAND;delete env.OPENAI_HOST;delete env.OPENAI_BASE_PATH;
  await start();
});
test.afterAll(async()=>{await stopChild(server,{signal:'SIGINT'});fixture?.closeAllConnections();if(fixture)await new Promise(r=>fixture.close(r));await removeFixture(dir);});

test('a background subagent runs while the parent works and its result continues the turn',async({page})=>{
  test.setTimeout(90000);
  const session=await newSession(page,'bg-delegate');
  await allow(page); // The parent's delegate call.
  // The parent replies before its child finishes; the turn stays open for the child.
  await expect(page.locator('#messages')).toContainText('PARENT_WORKING',{timeout:20000});
  expect((await api('/api/sessions/'+session.id)).session.status).not.toBe('idle');
  const tabs=page.locator('.subagent-tab');await expect(tabs).toHaveCount(1,{timeout:20000});
  await allow(page); // The child's shell call, forwarded while the parent waits.
  await expect(page.locator('#messages')).toContainText('PARENT_SAW_CHILD',{timeout:20000});
  await state(session.id,'idle');
  const evs=await events(session.id),text=agentText(evs);
  expect(text.indexOf('PARENT_WORKING')).toBeGreaterThanOrEqual(0);
  expect(text.indexOf('PARENT_WORKING')).toBeLessThan(text.indexOf('PARENT_SAW_CHILD'));
  expect(text).not.toContain('PARENT_MISSING_CHILD');
  // The delivered result is for the model only.
  expect(evs.some(e=>e.data?.sessionUpdate==='user_message_chunk'&&JSON.stringify(e.data).includes('Background subagent'))).toBe(false);
  const announcements=evs.filter(e=>e.data?.sessionUpdate==='subagent_update');
  expect(announcements.at(-1).data.state.stopReason).toBe('end_turn');
  await tabs.first().click();await expect(page.locator('.subagent-state')).toHaveText('Completed');
  await expect(page.locator('#subagent-view')).toContainText('CHILD_BG_RESULT');
  expect(fixtureError).toBeUndefined();
});

test('Stop cancels background subagents with the turn',async({page})=>{
  test.setTimeout(60000);
  const session=await newSession(page,'bg-cancel');
  await allow(page);
  await expect(page.locator('#messages')).toContainText('PARENT_WORKING',{timeout:20000});
  const tab=page.locator('.subagent-tab');await expect(tab).toHaveCount(1,{timeout:20000});
  expect((await api('/api/sessions/'+session.id)).session.status).not.toBe('idle');
  await api('/api/sessions/'+session.id+'/cancel',{});
  await state(session.id,'idle');
  await tab.click();await expect(page.locator('.subagent-state')).toHaveText('Cancelled');
  expect(fixtureError).toBeUndefined();
});

test('a background job outlives the turn and its exit reaches the next turn',async({page})=>{
  test.setTimeout(60000);
  const session=await newSession(page,'bg-job');
  await allow(page);
  // Jobs do not hold the turn open.
  await state(session.id,'idle');
  await expect(page.locator('#messages')).toContainText('PARENT_JOB_STARTED');
  let evs=await events(session.id);
  const spawned=evs.find(e=>e.data?.sessionUpdate==='async_task_spawned');
  expect(spawned.data).toMatchObject({taskType:'shell',toolCallId:'shell-bg-job',canStop:true});
  expect(spawned.data.outputFilePath).toMatch(/job-[0-9a-f]+\.log$/);
  // The job ends while the session is idle.
  await expect.poll(async()=>(await events(session.id)).some(e=>e.data?.sessionUpdate==='async_task_state_update'&&e.data.state==='failed'),{timeout:15000}).toBe(true);
  evs=await events(session.id);
  const ended=evs.find(e=>e.data?.sessionUpdate==='async_task_state_update');
  expect(ended.data.summary).toMatch(/exited with code 3$/);
  expect(await readFile(spawned.data.outputFilePath,'utf8')).toContain('JOB_OUTPUT_LINE');
  await api('/api/sessions/'+session.id+'/prompt',{text:'bg-check',requestId:randomUUID()});
  await expect(page.locator('#messages')).toContainText('PARENT_SAW_JOB',{timeout:20000});
  await state(session.id,'idle');
  expect(agentText(await events(session.id))).not.toContain('PARENT_NO_JOB');
  expect(fixtureError).toBeUndefined();
});

test('a running job can be stopped from the Background jobs panel',async({page})=>{
  test.setTimeout(60000);
  const session=await newSession(page,'bg-server');
  await allow(page);await state(session.id,'idle');
  const pid=await pidFrom(join(dir,'bg-server.pid'));expect(alive(pid)).toBe(true);
  const panel=page.locator('#background-jobs');await expect(panel).toBeVisible();await panel.locator('summary').click();
  await panel.getByRole('button',{name:/^Stop /}).click();
  await expect.poll(async()=>(await events(session.id)).some(e=>e.data?.sessionUpdate==='async_task_state_update'&&e.data.state==='stopped'),{timeout:15000}).toBe(true);
  await expect.poll(()=>alive(pid),{timeout:10000}).toBe(false);
  expect(fixtureError).toBeUndefined();
});

test('stopping the service ends running jobs',async({page})=>{
  test.setTimeout(60000);
  const session=await newSession(page,'bg-orphan');
  await allow(page);await state(session.id,'idle');
  const pid=await pidFrom(join(dir,'bg-orphan.pid'));expect(alive(pid)).toBe(true);
  await stopChild(server,{signal:'SIGINT'});
  await expect.poll(()=>alive(pid),{timeout:10000}).toBe(false);
  await start();
  expect(fixtureError).toBeUndefined();
});
