import {test,expect} from '@playwright/test';
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createServer} from 'node:http';
import {mkdtemp,mkdir} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {randomUUID} from 'node:crypto';
import {createInterface} from 'node:readline';
import {serverReady,stopChild,removeFixture} from './support/cleanup.mjs';

const base='http://127.0.0.1:4498';
let dir,server,fixture,env,fixtureError,output='';
async function api(path,body){
  const response=await fetch(base+path,{method:body===undefined?'GET':'POST',headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body)});
  expect(response.ok,await response.clone().text()).toBeTruthy();return response.json();
}
async function start(){
  server=spawn(resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks'),[],{env,stdio:['ignore','pipe','pipe']});
  let error;server.on('error',e=>error=e);server.stdout.on('data',b=>output+=b);server.stderr.on('data',b=>output+=b);
  await expect.poll(async()=>{if(error)throw error;if(server.exitCode!==null)throw Error(output);return serverReady(server,base);},{timeout:15000}).toBe(true);
}
async function state(id,status){
  await expect.poll(async()=>{if(fixtureError)throw fixtureError;return (await api('/api/sessions/'+id)).session.status;},{timeout:20000}).toBe(status);
}
async function open(page,id){await page.goto(base);await page.evaluate(id=>localStorage.setItem('agentworks-session',id),id);await page.reload();}

async function nativeReplay(root,enabled){
  const child=spawn(resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks'),['goose-acp'],{env,stdio:['pipe','pipe','pipe']});
  let next=0,stderr='';const pending=new Map(),updates=[];child.stderr.on('data',b=>stderr+=b);
  const lines=createInterface({input:child.stdout});lines.on('line',line=>{
    const value=JSON.parse(line),waiter=pending.get(value.id);
    if(waiter&&!value.method){pending.delete(value.id);value.error?waiter.reject(Error(JSON.stringify(value.error))):waiter.resolve(value.result);}
    else if(value.method==='session/update')updates.push(value.params);
  });
  const rpc=(method,params)=>new Promise((resolve,reject)=>{
    const id=++next,timer=setTimeout(()=>reject(Error(`Goose replay timeout: ${method} ${stderr}`)),15000);
    pending.set(id,{resolve:value=>{clearTimeout(timer);resolve(value);},reject:error=>{clearTimeout(timer);reject(error);}});
    child.stdin.write(JSON.stringify({jsonrpc:'2.0',id,method,params})+'\n');
  });
  try{
    await rpc('initialize',{protocolVersion:1,clientCapabilities:enabled?{subagents:{}}:{}});
    await rpc('session/load',{sessionId:root,cwd:join(dir,'project'),mcpServers:[]});
    return updates;
  }finally{lines.close();await stopChild(child);}
}

test.beforeAll(async()=>{
  dir=await mkdtemp(join(tmpdir(),'agentworks-goose-subagents-'));await mkdir(join(dir,'project'));
  fixture=createServer(async(req,res)=>{
    try{
      if(req.method==='GET'){res.writeHead(200,{'Content-Type':'application/json'});res.end(JSON.stringify({data:[{id:'fixture-model'}]}));return;}
      let raw='';for await(const chunk of req)raw+=chunk;const body=JSON.parse(raw);
      const isChild=body.tools?.some(t=>t.function.name==='final_output');
      const all=JSON.stringify(body.messages),last=body.messages.at(-1);
      const call=(name,args,id)=>({index:0,id,type:'function',function:{name,arguments:JSON.stringify(args)}});
      let delta,finish='stop';
      if(isChild){
        const label=all.includes('goose-child-alpha')?'alpha':'beta';
        if(all.includes('child-cancel'))return; // Hold until the root is cancelled.
        if(all.includes('child-failure')){
          res.writeHead(400,{'Content-Type':'application/json'});res.end(JSON.stringify({error:{message:'Child fixture failure',type:'invalid_request_error'}}));return;
        }
        if(!all.includes(`CHILD_${label}_PROGRESS`)){
          delta={role:'assistant',content:`CHILD_${label}_PROGRESS`};
        }else if(!body.messages.some(m=>m.role==='tool')){
          assert(body.tools.some(t=>t.function.name==='shell'));
          delta={role:'assistant',tool_calls:[call('shell',{command:`printf CHILD_${label}_TOOL`},'shared-shell')]};finish='tool_calls';
        }else{
          delta={role:'assistant',tool_calls:[call('final_output',{summary:`CHILD_${label}_RESULT`},'shared-final')]};finish='tool_calls';
        }
      }else if(last.role==='user'&&/delegate (success|failure|cancel)/.test(JSON.stringify(last.content))){
        assert(body.tools.some(t=>t.function.name==='delegate'));
        const mode=JSON.stringify(last.content).includes('failure')?'failure':JSON.stringify(last.content).includes('cancel')?'cancel':'success';
        const labels=mode==='success'?['alpha','beta']:['alpha'];
        delta={role:'assistant',tool_calls:labels.map((label,index)=>({...call('delegate',{instructions:`goose-child-${label} child-${mode}`,max_turns:4},`delegate-${label}`),index}))};finish='tool_calls';
      }else delta={role:'assistant',content:'PARENT_RESULT'};
      res.writeHead(200,{'Content-Type':'text/event-stream'});
      const chunk={id:randomUUID(),object:'chat.completion.chunk',created:1,model:'fixture-model'};
      res.write('data: '+JSON.stringify({...chunk,choices:[{index:0,delta,finish_reason:null}]})+'\n\n');
      res.write('data: '+JSON.stringify({...chunk,choices:[{index:0,delta:{},finish_reason:finish}],usage:{prompt_tokens:20,completion_tokens:5,total_tokens:25}})+'\n\n');res.end('data: [DONE]\n\n');
    }catch(error){fixtureError=error;res.writeHead(500);res.end('fixture error');}
  });
  await new Promise(r=>fixture.listen(0,'127.0.0.1',r));
  env={...process.env,AGENTWORKS_RUNTIME_DIR:dir,AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4498',AGENTWORKS_ROOTS:join(dir,'project'),AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3'),GOOSE_PATH_ROOT:join(dir,'goose'),GOOSE_PROVIDER:'openai',GOOSE_MODEL:'fixture-model',GOOSE_MODE:'approve',GOOSE_DISABLE_SESSION_NAMING:'true',GOOSE_DISABLE_KEYRING:'1',OPENAI_API_KEY:'fixture',OPENAI_BASE_URL:`http://127.0.0.1:${fixture.address().port}/v1`,OPENAI_CUSTOM_HEADERS:''};
  delete env.AGENTWORKS_ACP_COMMAND;delete env.OPENAI_HOST;delete env.OPENAI_BASE_PATH;
  await start();
});
test.afterAll(async()=>{await stopChild(server,{signal:'SIGINT'});fixture?.closeAllConnections();if(fixture)await new Promise(r=>fixture.close(r));await removeFixture(dir);});

test('Goose foreground children stream separate tools, keep approvals, and survive restart',async({page})=>{
  test.setTimeout(90000);
  const session=await api('/api/sessions',{provider:'goose',cwd:join(dir,'project')});await state(session.id,'idle');await open(page,session.id);
  await api('/api/sessions/'+session.id+'/prompt',{text:'delegate success',requestId:randomUUID()});
  const tabs=page.locator('.subagent-tab'),panel=page.locator('#subagent-view');
  // Goose's approve mode also asks before executing the parent delegate tools.
  for(let i=0;i<2;i++){
    await expect(page.getByRole('button',{name:/^allow[ _]once$/i}).first()).toBeVisible();
    await page.getByRole('button',{name:/^allow[ _]once$/i}).first().click();
  }
  await expect(tabs).toHaveCount(2,{timeout:20000});
  // Both children deliberately use the same tool ID; their namespaces stay separate.
  for(let i=0;i<2;i++){
    await expect(page.getByRole('button',{name:/^allow[ _]once$/i}).first()).toBeVisible();
    await page.getByRole('button',{name:/^allow[ _]once$/i}).first().click();
  }
  await state(session.id,'idle');
  const snapshot=await api('/api/sessions/'+session.id);
  const announcements=snapshot.events.filter(e=>e.data?.sessionUpdate==='subagent_update');
  const childIds=[...new Set(announcements.map(e=>e.data.sessionId))];expect(childIds).toHaveLength(2);
  for(const id of childIds){
    const events=snapshot.events.filter(e=>e.data?.acpSessionId===id);
    expect(events.some(e=>e.data.sessionUpdate==='tool_call'&&e.data.toolCallId==='shared-shell')).toBe(true);
    expect(events.some(e=>e.data.sessionUpdate==='tool_call_update'&&e.data.status==='completed')).toBe(true);
    expect(announcements.filter(e=>e.data.sessionId===id).at(-1).data.state.stopReason).toBe('end_turn');
    expect(events.every(e=>typeof e.data.parentSessionId==='string')).toBe(true);
  }
  await tabs.nth(0).click();await expect(panel).toContainText('PROGRESS');await expect(panel).toContainText('RESULT');
  const first=await panel.textContent();expect(first.includes('CHILD_alpha_PROGRESS')&&first.includes('CHILD_beta_PROGRESS')).toBe(false);
  await page.reload();await expect(tabs).toHaveCount(2);
  await stopChild(server,{signal:'SIGINT'});
  const root=snapshot.events.filter(e=>e.kind==='provider_session').at(-1).data.id;
  const replay=await nativeReplay(root,true);
  const replayChildren=replay.filter(n=>n.update.sessionUpdate==='subagent_update');
  expect(replayChildren.map(n=>n.update.sessionId).sort()).toEqual([...childIds].sort());
  expect(replayChildren.every(n=>n.sessionId===root&&n.update.state.stopReason==='end_turn')).toBe(true);
  expect(replay.some(n=>childIds.includes(n.sessionId)&&n.update.toolCallId==='shared-shell')).toBe(true);
  const legacy=await nativeReplay(root,false);
  expect(legacy.some(n=>n.update.sessionUpdate==='subagent_update'||childIds.includes(n.sessionId))).toBe(false);
  await start();await api('/api/sessions/'+session.id+'/resume',{});await state(session.id,'idle');
  await open(page,session.id);await expect(tabs).toHaveCount(2);await tabs.nth(0).click();await expect(panel).toContainText('Completed');await expect(panel).toContainText('RESULT');
  expect(fixtureError).toBeUndefined();
});

for(const [mode,label]of [['failure','Failed'],['cancel','Cancelled']])test(`Goose child ${mode} reaches a terminal tab state`,async({page})=>{
  const session=await api('/api/sessions',{provider:'goose',cwd:join(dir,'project')});await state(session.id,'idle');await open(page,session.id);
  await api('/api/sessions/'+session.id+'/prompt',{text:`delegate ${mode}`,requestId:randomUUID()});
  await expect(page.getByRole('button',{name:/^allow[ _]once$/i}).first()).toBeVisible();
  await page.getByRole('button',{name:/^allow[ _]once$/i}).first().click();
  const tab=page.locator('.subagent-tab');await expect(tab).toHaveCount(1,{timeout:20000});
  if(mode==='cancel')await api('/api/sessions/'+session.id+'/cancel',{});
  await state(session.id,'idle');await tab.click();await expect(page.locator('.subagent-state')).toHaveText(label);
  await page.reload();await expect(tab).toHaveCount(1);await tab.click();await expect(page.locator('.subagent-state')).toHaveText(label);
});
