// Real embedded Goose + loopback OpenAI streaming fixtures: no paid inference.
// Run after `bazel build //crates/agentworks:agentworks`, with
// AGENTWORKS_TEST_BINARY=$PWD/.bazel/bin/crates/agentworks/agentworks npx playwright test tests/goose-provider-change.spec.mjs --workers=1
import assert from 'node:assert/strict';
import {test,expect} from '@playwright/test';
import {spawn,execFile} from 'node:child_process';
import {promisify} from 'node:util';
import {createServer} from 'node:http';
import {mkdtemp,mkdir,writeFile,readFile,rename,rm} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {randomUUID} from 'node:crypto';
import {serverReady,stopChild,removeFixture} from './support/cleanup.mjs';

const base='http://127.0.0.1:4503';
const marker='PROVIDER_A_HISTORY_'+randomUUID();
const models={a:'fixture-a-model',b:'fixture-b-model',other:'fixture-b-other'};
let dir,project,server,fixture,env,output='',fixtureError,holdNext=false;
const requests=[];
const exec=promisify(execFile);
const storeDb=(profile,remote=false)=>join(dir,remote?'remote-providers':'providers','goose',profile,'data','sessions','sessions.db');
// Inspect native storage read-only: checking only ACP IDs would miss a silent
// creation of a second database under the newly selected endpoint profile.
async function stored(profile,id,remote=false){
  const {stdout}=await exec('python3',['-c',`import json,os,sqlite3,sys
p,id=sys.argv[1:]
if not os.path.exists(p): print('null')
else:
 c=sqlite3.connect('file:'+p+'?mode=ro',uri=True)
 c.row_factory=sqlite3.Row
 r=c.execute('select * from sessions where id=?',(id,)).fetchone()
 print(json.dumps(dict(r) if r else None))`,storeDb(profile,remote),id]);
  return JSON.parse(stdout);
}
async function deleteSession(path,history=false){
  const res=await fetch(base+path+(history?'?providerHistory=true':''),{method:'DELETE',headers:{Origin:base},signal:AbortSignal.timeout(20000)});
  expect(res.status,await res.text()).toBe(200);
}

async function api(path,body,expected=200){
  const response=await fetch(base+path,{method:body===undefined?'GET':'POST',headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body),signal:AbortSignal.timeout(15000)});
  const text=await response.text();
  expect(response.status,`${path}: ${text}`).toBe(expected);
  return response.headers.get('content-type')?.includes('application/json')?JSON.parse(text):text;
}
async function until(fn){
  let value;
  await expect.poll(async()=>{
    if(fixtureError)throw fixtureError;
    value=await fn();return Boolean(value);
  },{timeout:45000,message:'Fixture/server output: '+output.slice(-4000)}).toBe(true);
  return value;
}
async function start(){
  server=spawn(resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks'),[],{env,stdio:['ignore','pipe','pipe']});
  let error;server.on('error',e=>error=e);
  server.stdout.on('data',b=>output+=b);server.stderr.on('data',b=>output+=b);
  await until(async()=>{if(error)throw error;if(server.exitCode!==null)throw Error(output);return serverReady(server,base);});
}
const native=s=>s.events.findLast(e=>e.kind==='provider_session')?.data.id;
async function idle(path,turns=0){
  return until(async()=>{
    const s=await api(path);
    expect(s.events.filter(e=>e.kind==='error'),JSON.stringify(s.events)).toEqual([]);
    expect(s.session.status).not.toBe('error');
    return s.session.status==='idle'&&s.events.filter(e=>e.kind==='turn_end').length>=turns&&s;
  });
}
async function prompt(path,text,turns,route,model){
  const before=requests.length;
  await api(path+'/prompt',{text,requestId:randomUUID()});
  const state=await idle(path,turns);
  const added=requests.slice(before);
  expect(added).toHaveLength(1);
  expect(added[0].route).toBe(route);expect(added[0].body.model).toBe(model);
  expect(JSON.stringify(added[0].body.messages)).toContain(marker);
  return state;
}
async function restart(path){
  await stopChild(server,{signal:'SIGINT'});server=null;
  await start();
  // No browser auto-resume is involved: explicitly reload the same durable session.
  await api(path+'/resume',{});
  return idle(path);
}

test.beforeAll(async()=>{
  test.setTimeout(90000);
  dir=await mkdtemp(join(tmpdir(),'agentworks-goose-provider-change-'));
  project=join(dir,'project');await mkdir(project);
  fixture=createServer(async(req,res)=>{
    try{
      const route=req.url.split('/')[1];
      assert(['a','b','host'].includes(route),req.url);
      assert.equal(req.headers.authorization,`Bearer fixture-${route}-key`,'each endpoint requires its own credential');
      if(req.method==='GET'){
        assert.equal(req.url,`/${route}/v1/models`);
        res.writeHead(200,{'Content-Type':'application/json'});
        res.end(JSON.stringify({object:'list',data:(route==='a'?[models.a]:[models.b,models.other]).map(id=>({id,object:'model',owned_by:'fixture'}))}));return;
      }
      assert.equal(req.method,'POST');assert.equal(req.url,`/${route}/v1/chat/completions`);
      let raw='';for await(const chunk of req)raw+=chunk;
      const body=JSON.parse(raw);requests.push({route,body});
      assert.equal(body.stream,true);
      assert((route==='a'?[models.a]:[models.b,models.other]).includes(body.model),body.model);
      if(holdNext){holdNext=false;return;}
      res.writeHead(200,{'Content-Type':'text/event-stream'});
      const chunk={id:'fixture-'+randomUUID(),object:'chat.completion.chunk',created:1,model:body.model};
      res.write('data: '+JSON.stringify({...chunk,choices:[{index:0,delta:{role:'assistant',content:'PROVIDER_'+route.toUpperCase()+'_OK'},finish_reason:null}]})+'\n\n');
      res.write('data: '+JSON.stringify({...chunk,choices:[{index:0,delta:{},finish_reason:'stop'}],usage:{prompt_tokens:20,completion_tokens:5,total_tokens:25}})+'\n\n');
      res.end('data: [DONE]\n\n');
    }catch(error){fixtureError=error;res.writeHead(500);res.end('fixture failed');}
  });
  await new Promise(r=>fixture.listen(0,'127.0.0.1',r));
  const fixtureBase=`http://127.0.0.1:${fixture.address().port}`;
  const quote=value=>"'"+value.replaceAll("'","'\\''")+"'";
  const ssh=join(dir,'fake-ssh');
  await writeFile(ssh,`#!/bin/sh
exec env ${quote('AGENTWORKS_MODEL_PROVIDERS_DIR='+join(dir,'remote-providers'))} ${quote(resolve('scripts/fake-ssh.sh'))} "$@"
`,{mode:0o700});
  env={...process.env,AGENTWORKS_SSH:ssh,AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4503',AGENTWORKS_ROOTS:project,
    AGENTWORKS_MODEL_PROVIDERS_DIR:join(dir,'providers'),AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3'),
    GOOSE_PATH_ROOT:join(dir,'goose'),GOOSE_PROVIDER:'openai',GOOSE_MODEL:models.a,GOOSE_MODE:'approve',GOOSE_DISABLE_SESSION_NAMING:'true',GOOSE_DISABLE_KEYRING:'1',
    OPENAI_API_KEY:'fixture-host-key',OPENAI_BASE_URL:fixtureBase+'/host/v1',OPENAI_CUSTOM_HEADERS:'',
  };
  delete env.OPENAI_HOST;delete env.OPENAI_BASE_PATH;delete env.AGENTWORKS_ACP_COMMAND;
  await start();
});
test.afterAll(async()=>{
  await stopChild(server,{signal:'SIGINT'});
  fixture?.closeAllConnections();if(fixture)await new Promise(r=>fixture.close(r));
  await removeFixture(dir);
});

test('Goose changes managed endpoints in place through UI, retains history, and persists provider and model across real server restarts',async({page})=>{
  test.setTimeout(240000);
  const pageErrors=[];page.on('pageerror',e=>pageErrors.push(e.message));
  const fixtureBase=`http://127.0.0.1:${fixture.address().port}`;
  const save=profile=>api('/api/model-providers',{operation:'save',profile});
  const a=await save({name:'Fixture A',baseUrl:fixtureBase+'/a/v1',apiKey:'fixture-a-key',defaultModel:models.a});
  const b=await save({name:'Fixture B',baseUrl:fixtureBase+'/b/v1',apiKey:'fixture-b-key',defaultModel:models.b});
  const subscription=await save({name:'Subscription is not a rebind target',kind:'chatgpt_codex',baseUrl:'',defaultModel:'account-model'});
  const session=await api('/api/sessions',{provider:'goose',cwd:project,modelProvider:a.id,title:'Goose endpoint regression'});
  const path='/api/sessions/'+session.id;
  await idle(path);
  const original=await prompt(path,marker,1,'a',models.a);
  const nativeId=native(original);expect(nativeId).toBeTruthy();

  // Validation errors must neither replace the harness nor mutate the saved binding.
  for(const [target,error] of [[subscription.id,/subscription|OpenAI-compatible/i],['',/Host-environment/i],['missing-provider',/no longer exists|not found/i]]){
    const rejected=await api(path+'/model-provider',{modelProvider:target},400);
    expect(rejected).toMatch(error);
    const unchanged=await idle(path,1);
    expect(unchanged.session.modelProvider).toBe(a.id);expect(native(unchanged)).toBe(nativeId);
  }

  await page.goto(base);
  await page.evaluate(id=>localStorage.setItem('agentworks-session',id),session.id);await page.reload();
  const change=page.locator('#change-model-provider');
  if(!await change.isVisible())await page.locator('#lifecycle-menu summary').click();
  await expect(change).toBeEnabled();await change.click();
  await expect(page.locator('#session-provider-dialog')).toBeVisible();
  await expect(page.locator('#session-provider-error')).toBeEmpty();
  await page.locator('#session-provider-profile').selectOption(b.id);
  await page.locator('#session-provider-model').fill(models.b);
  const applied=page.waitForResponse(r=>r.url()===base+path+'/model-provider'&&r.request().method()==='POST');
  await page.locator('#apply-session-provider').click();
  expect((await applied).status()).toBe(200);
  await expect(page.locator('#session-provider-dialog')).toBeHidden();
  let rebound=await idle(path,1);
  expect(rebound.session.id).toBe(session.id);expect(native(rebound)).toBe(nativeId);
  expect(rebound.session.modelProvider).toBe(b.id);expect(rebound.models.currentValue).toBe(models.b);
  const aCount=requests.filter(r=>r.route==='a').length;
  await prompt(path,'After endpoint B rebind',2,'b',models.b);
  expect(requests.filter(r=>r.route==='a')).toHaveLength(aCount);

  // Close the UI so its reconnect/resume behavior cannot hide persistence defects.
  await page.goto('about:blank');
  rebound=await restart(path);
  expect(rebound.session.id).toBe(session.id);expect(native(rebound)).toBe(nativeId);
  expect(rebound.session.modelProvider).toBe(b.id);expect(rebound.models.currentValue).toBe(models.b);
  await prompt(path,'Endpoint B after server restart',3,'b',models.b);

  // Existing model-only endpoint must update Goose's persisted selected provider,
  // rather than restoring the provider profile's default on the next load.
  await api(path+'/model',{model:models.other});await idle(path,3);
  await prompt(path,'Model-only change after rebind',4,'b',models.other);
  rebound=await restart(path);
  expect(rebound.session.id).toBe(session.id);expect(native(rebound)).toBe(nativeId);
  expect(rebound.session.modelProvider).toBe(b.id);expect(rebound.models.currentValue).toBe(models.other);
  await prompt(path,'Model-only selection after server restart',5,'b',models.other);

  // A same-profile native fork must carry the original A store and the
  // post-rebind model, not create/load an empty B-store conversation.
  expect(await stored(a.id,nativeId)).not.toBeNull();
  expect(await stored(b.id,nativeId)).toBeNull();
  const fork=await api(path+'/fork',{requestId:randomUUID(),workspace:{mode:'directory'},context:'auto'});
  const forkPath='/api/sessions/'+fork.id;
  let child=await idle(forkPath);
  expect(child.events).toEqual(expect.arrayContaining([expect.objectContaining({kind:'fork_mode',data:expect.objectContaining({mode:'native'})})]));
  const childId=native(child);expect(childId).toBeTruthy();expect(childId).not.toBe(nativeId);
  expect(child.session.modelProvider).toBe(b.id);expect(child.models.currentValue).toBe(models.other);
  expect(await stored(a.id,childId)).not.toBeNull();expect(await stored(b.id,childId)).toBeNull();
  const childOnly='CHILD_ONLY_'+randomUUID();
  await prompt(forkPath,childOnly,1,'b',models.other);
  const parentBefore=await stored(a.id,nativeId);
  await api(forkPath+'/restart',{});child=await idle(forkPath,1);
  expect(native(child)).toBe(childId);expect(child.models.currentValue).toBe(models.other);
  await prompt(forkPath,'Child after harness restart',2,'b',models.other);
  expect(await stored(a.id,nativeId)).toEqual(parentBefore);
  rebound=await idle(path,5);
  expect(native(rebound)).toBe(nativeId);expect(rebound.models.currentValue).toBe(models.other);

  // Goose advertises native deletion. Delete everywhere must remove the fork
  // from original A storage, not merely acknowledge a missing ID in B storage.
  expect(child.providerCapabilities.delete).toEqual({});
  const beforeDelete=requests.length;
  await deleteSession(forkPath,true);
  expect(await stored(a.id,childId)).toBeNull();expect(await stored(b.id,childId)).toBeNull();
  expect(await stored(a.id,nativeId)).toEqual(parentBefore);
  expect(requests).toHaveLength(beforeDelete);

  // Hold a real inference request open to make the busy rejection deterministic.
  holdNext=true;
  await api(path+'/prompt',{text:'Held fixture request',requestId:randomUUID()});
  await until(()=>!holdNext);
  const busy=await api(path+'/model-provider',{modelProvider:a.id,model:models.a},409);
  expect(busy).toMatch(/idle|queued|work/i);
  expect((await api(path)).session.modelProvider).toBe(b.id);
  await api(path+'/cancel',{});await idle(path,6);
  await prompt(path,'Still B after rejected busy rebind',7,'b',models.other);
  expect(JSON.stringify(requests.at(-1).body.messages)).not.toContain(childOnly);
  expect(requests.filter(r=>r.route==='a')).toHaveLength(aCount);
  expect(requests.filter(r=>r.route==='host')).toHaveLength(0);
  expect(fixtureError).toBeUndefined();expect(pageErrors).toEqual([]);
  await deleteSession(path,true);
});

test('remote worker preserves original Goose store through profile rebind, restart, native fork and deletion',async()=>{
  test.setTimeout(180000);
  const binary=resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks');
  const host=await api('/api/hosts',{name:'Goose binding worker',destination:'dev@goose-binding',command:binary});
  const paths=[];
  try{
    const worker=await until(async()=>{
      const h=(await api('/api/catalog')).hosts.find(h=>h.id===host.id);
      return h?.status==='connected'&&h.worker;
    });
    expect(worker.gooseSessionBinding).toBe(true);
    const roots=await fetch(base+'/api/hosts/'+host.id+'/roots',{method:'PUT',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify({roots:[project]})});
    expect(roots.status,await roots.text()).toBe(200);
    const fixtureBase=`http://127.0.0.1:${fixture.address().port}`;
    const save=(route,model)=>api('/api/model-providers',{operation:'save',profile:{name:'Remote '+route,baseUrl:fixtureBase+'/'+route+'/v1',apiKey:`fixture-${route}-key`,defaultModel:model,hostIds:[host.id]}});
    const a=await save('a',models.a),b=await save('b',models.b);
    const session=await api('/api/sessions',{provider:'goose',hostId:host.id,cwd:project,modelProvider:a.id});
    const path='/api/sessions/'+session.id;paths.push(path);
    await idle(path);
    const original=await prompt(path,marker+' remote original',1,'a',models.a);
    const id=native(original);
    await api(path+'/model-provider',{modelProvider:b.id,model:models.other});
    let state=await idle(path,1);
    expect(state.session.id).toBe(session.id);expect(native(state)).toBe(id);
    expect(state.session.modelProvider).toBe(b.id);expect(state.models.currentValue).toBe(models.other);
    expect(await stored(a.id,id,true)).not.toBeNull();expect(await stored(b.id,id,true)).toBeNull();
    await prompt(path,'Remote B after rebind',2,'b',models.other);
    await api(path+'/restart',{});state=await idle(path,2);
    expect(native(state)).toBe(id);expect(state.models.currentValue).toBe(models.other);
    await prompt(path,'Remote B after harness restart',3,'b',models.other);
    const fork=await api(path+'/fork',{requestId:randomUUID(),workspace:{mode:'directory'},context:'auto'});
    const forkPath='/api/sessions/'+fork.id;paths.push(forkPath);
    const child=await idle(forkPath);
    expect(child.events.some(e=>e.kind==='fork_mode'&&e.data.mode==='native')).toBe(true);
    const childId=native(child);expect(childId).not.toBe(id);
    expect(child.models.currentValue).toBe(models.other);
    await prompt(forkPath,'Remote native child after rebind',1,'b',models.other);
    expect(await stored(a.id,childId,true)).not.toBeNull();expect(await stored(b.id,childId,true)).toBeNull();
    expect(child.providerCapabilities.delete).toEqual({});
    await deleteSession(forkPath,true);paths.pop();
    expect(await stored(a.id,childId,true)).toBeNull();expect(await stored(a.id,id,true)).not.toBeNull();
    await deleteSession(path,true);paths.pop();
    expect(await stored(a.id,id,true)).toBeNull();
    expect(await readFile(join(dir,'remote-providers','credentials.json'),'utf8').catch(()=>null)).toBeNull();
    expect(requests.some(r=>r.route==='host')).toBe(false);
  }finally{
    for(const path of paths.reverse())await deleteSession(path);
    const res=await fetch(base+'/api/hosts/'+host.id,{method:'DELETE',headers:{Origin:base}});
    expect(res.status,await res.text()).toBe(200);
  }
});

test('failed replacement startup keeps desired provider durably and never falls back to old endpoint',async()=>{
  test.setTimeout(180000);
  const fixtureBase=`http://127.0.0.1:${fixture.address().port}`;
  const save=(route,model)=>api('/api/model-providers',{operation:'save',profile:{name:'Startup failure '+route,baseUrl:fixtureBase+'/'+route+'/v1',apiKey:`fixture-${route}-key`,defaultModel:model}});
  const a=await save('a',models.a),b=await save('b',models.b);
  const session=await api('/api/sessions',{provider:'goose',cwd:project,modelProvider:a.id});
  const path='/api/sessions/'+session.id;
  await idle(path);
  const initial=await prompt(path,marker+' before startup failure',1,'a',models.a);
  const id=native(initial),root=join(dir,'providers','goose',a.id),backup=root+'-saved';
  let displaced=false;
  try{
    // Keep the genuine history safe, but make opening the native SQLite store
    // fail deterministically for the replacement process (a directory is not a DB).
    await rename(root,backup);displaced=true;
    await mkdir(storeDb(a.id),{recursive:true});
    const before=requests.length;
    await api(path+'/model-provider',{modelProvider:b.id,model:models.other});
    const failed=await until(async()=>{
      const s=await api(path);return s.session.status==='error'&&s;
    });
    expect(failed.events.some(e=>e.kind==='error')).toBe(true);
    expect(failed.session.id).toBe(session.id);expect(native(failed)).toBe(id);
    expect(failed.session.modelProvider).toBe(b.id);expect(failed.models.currentValue).toBe(models.other);
    expect(requests).toHaveLength(before);

    // Restart while the fault still exists: selection must already be durable,
    // and startup recovery must not silently launch A or create new native history.
    await stopChild(server,{signal:'SIGINT'});server=null;await start();
    const saved=await api(path);
    expect(saved.session.modelProvider).toBe(b.id);expect(saved.models.currentValue).toBe(models.other);
    expect(native(saved)).toBe(id);expect(requests).toHaveLength(before);
    await rm(root,{recursive:true,force:true});await rename(backup,root);displaced=false;
    await api(path+'/resume',{});
    const ready=async(turns)=>until(async()=>{
      const s=await api(path);return s.session.status==='idle'&&s.events.filter(e=>e.kind==='turn_end').length>=turns&&s;
    });
    await ready(1);
    const errors=(await api(path)).events.filter(e=>e.kind==='error').length;
    await api(path+'/prompt',{text:'Recovered desired B after failed startup',requestId:randomUUID()});
    const recovered=await ready(2);
    expect(recovered.events.filter(e=>e.kind==='error')).toHaveLength(errors);
    expect(native(recovered)).toBe(id);expect(recovered.session.modelProvider).toBe(b.id);
    expect(requests.slice(before)).toHaveLength(1);
    expect(requests.at(-1).route).toBe('b');expect(requests.at(-1).body.model).toBe(models.other);
    expect(JSON.stringify(requests.at(-1).body.messages)).toContain(marker);
    expect(await stored(a.id,id)).not.toBeNull();expect(await stored(b.id,id)).toBeNull();

    // Repair a saved selection directly from failed startup without first
    // reaching idle or silently falling back to the old endpoint.
    const count=requests.length;
    await rename(root,backup);displaced=true;await mkdir(storeDb(a.id),{recursive:true});
    await api(path+'/model-provider',{modelProvider:b.id,model:models.b});
    await until(async()=>(await api(path)).session.status==='error');
    expect(requests).toHaveLength(count);
    expect((await api(path)).session.modelProvider).toBe(b.id);
    await rm(root,{recursive:true,force:true});await rename(backup,root);displaced=false;
    await api(path+'/model-provider',{modelProvider:a.id,model:models.a});
    await ready(2);
    await api(path+'/prompt',{text:'Repaired failed binding back to A',requestId:randomUUID()});
    const repaired=await ready(3);
    expect(native(repaired)).toBe(id);expect(repaired.session.modelProvider).toBe(a.id);
    expect(requests).toHaveLength(count+1);expect(requests.at(-1).route).toBe('a');
    expect(JSON.stringify(requests.at(-1).body.messages)).toContain('Recovered desired B after failed startup');
  }finally{
    if(displaced){await rm(root,{recursive:true,force:true});await rename(backup,root);}
    await deleteSession(path,true);
  }
});
