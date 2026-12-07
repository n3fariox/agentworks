// Real OpenCode + a loopback OpenAI-compatible streaming fixture: no paid inference.
// Skipped unless `opencode` is installed (or AGENTWORKS_OPENCODE_PATH is set).
// Build first (`scripts/mise-cargo.sh build --locked -p agentworks`), then
// npx playwright test tests/opencode-model-providers.spec.mjs --workers=1
import assert from 'node:assert/strict';
import {test,expect} from '@playwright/test';
import {spawn,execFileSync} from 'node:child_process';
import {createServer} from 'node:http';
import {mkdtemp,mkdir,readdir,readFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {randomUUID} from 'node:crypto';
import {serverReady,stopChild,removeFixture} from './support/cleanup.mjs';

const installed=(()=>{
  if(process.env.AGENTWORKS_OPENCODE_PATH)return true;
  try{execFileSync('sh',['-c','command -v opencode'],{stdio:'ignore'});return true;}catch{return false;}
})();
test.skip(!installed,'OpenCode is not installed');

const base='http://127.0.0.1:4507';
const models=['oc-fixture-model','oc-fixture-other'];
// A malicious endpoint could name a model as an OpenCode config reference.
const hostile='{file:'+'/etc/hostname}';
let dir,project,server,fixture,env,output='',fixtureError;
const requests=[];

async function api(path,body,expected=200){
  const response=await fetch(base+path,{method:body===undefined?'GET':'POST',headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body),signal:AbortSignal.timeout(60000)});
  const text=await response.text();
  expect(response.status,`${path}: ${text}`).toBe(expected);
  return response.headers.get('content-type')?.includes('application/json')?JSON.parse(text):text;
}
async function until(fn,timeout=90000){
  let value;
  await expect.poll(async()=>{
    if(fixtureError)throw fixtureError;
    value=await fn();return Boolean(value);
  },{timeout,message:'Server output: '+output.slice(-4000)}).toBe(true);
  return value;
}
async function idle(path,turns=0){
  return until(async()=>{
    const s=await api(path);
    expect(s.events.filter(e=>e.kind==='error'),JSON.stringify(s.events.slice(-5))).toEqual([]);
    expect(s.session.status).not.toBe('error');
    return s.session.status==='idle'&&s.events.filter(e=>e.kind==='turn_end').length>=turns&&s;
  });
}
const reply=s=>s.events.filter(e=>e.kind==='acp').map(e=>e.data.update??e.data).filter(u=>u.sessionUpdate==='agent_message_chunk').map(u=>u.content?.text||'').join('');
// OpenCode also asks the endpoint for a title; only the turn itself carries the marker.
async function prompt(path,marker,turns,model){
  const before=requests.length;
  await api(path+'/prompt',{text:marker,requestId:randomUUID()});
  const state=await idle(path,turns);
  const added=requests.slice(before);
  expect(added.length).toBeGreaterThan(0);
  // Every request uses the profile's key and models; titles use its default (`small_model`).
  for(const r of added){expect(models).toContain(r.body.model);expect(r.authorization).toBe('Bearer oc-fixture-key');}
  const turn=added.filter(r=>JSON.stringify(r.body.messages).includes(marker)&&!JSON.stringify(r.body.messages).includes('You name conversations'));
  expect(turn.length).toBeGreaterThan(0);
  for(const r of turn)expect(r.body.model).toBe(model);
  expect(reply(state)).toContain('OPENCODE_PROFILE_OK');
  return state;
}

test.beforeAll(async()=>{
  test.setTimeout(90000);
  dir=await mkdtemp(join(tmpdir(),'agentworks-opencode-providers-'));
  project=join(dir,'project');await mkdir(project);
  fixture=createServer(async(req,res)=>{
    try{
      let raw='';for await(const chunk of req)raw+=chunk;
      assert(req.url.startsWith('/oc/v1/'),req.url);
      if(req.method==='GET'){
        assert.equal(req.url,'/oc/v1/models');
        res.writeHead(200,{'Content-Type':'application/json'});
        res.end(JSON.stringify({object:'list',data:[...models,hostile].map(id=>({id,object:'model'}))}));return;
      }
      assert.equal(req.url,'/oc/v1/chat/completions');
      const body=JSON.parse(raw);requests.push({body,authorization:req.headers.authorization});
      res.writeHead(200,{'Content-Type':'text/event-stream'});
      const chunk={id:'fixture-'+randomUUID(),object:'chat.completion.chunk',created:1,model:body.model};
      res.write('data: '+JSON.stringify({...chunk,choices:[{index:0,delta:{role:'assistant',content:'OPENCODE_PROFILE_OK'},finish_reason:null}]})+'\n\n');
      res.write('data: '+JSON.stringify({...chunk,choices:[{index:0,delta:{},finish_reason:'stop'}],usage:{prompt_tokens:20,completion_tokens:5,total_tokens:25}})+'\n\n');
      res.end('data: [DONE]\n\n');
    }catch(error){fixtureError=error;res.writeHead(500);res.end('fixture failed');}
  });
  await new Promise(r=>fixture.listen(0,'127.0.0.1',r));
  env={...process.env,AGENTWORKS_SSH:resolve('scripts/fake-ssh.sh'),AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4507',AGENTWORKS_ROOTS:project,
    AGENTWORKS_RUNTIME_DIR:join(dir,'runtime'),AGENTWORKS_MODEL_PROVIDERS_DIR:join(dir,'providers'),
    AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3')};
  delete env.AGENTWORKS_ACP_COMMAND;
  server=spawn(resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks'),[],{env,stdio:['ignore','pipe','pipe']});
  let error;server.on('error',e=>error=e);
  server.stdout.on('data',b=>output+=b);server.stderr.on('data',b=>output+=b);
  await until(async()=>{if(error)throw error;if(server.exitCode!==null)throw Error(output);return serverReady(server,base);});
});
test.afterAll(async()=>{
  await stopChild(server,{signal:'SIGINT'});
  fixture?.closeAllConnections();if(fixture)await new Promise(r=>fixture.close(r));
  await removeFixture(dir);
});

const fixtureUrl=()=>`http://127.0.0.1:${fixture.address().port}/oc/v1`;

test('OpenCode uses a managed OpenAI-compatible provider through the UI, without its free models or the key in config',async({page})=>{
  test.setTimeout(240000);
  const profile=await api('/api/model-providers',{operation:'save',profile:{name:'OpenCode fixture',baseUrl:fixtureUrl(),apiKey:'oc-fixture-key',defaultModel:models[0]}});
  const subscription=await api('/api/model-providers',{operation:'save',profile:{name:'Subscription',kind:'claude-code',baseUrl:'',defaultModel:'default'}});

  // Discovery names the endpoint's models as OpenCode does and drops config references.
  const discovered=await api('/api/models',{provider:'opencode',cwd:project,modelProvider:profile.id});
  expect(discovered.options.map(o=>o.value)).toEqual(models.map(m=>'agentworks/'+m));
  expect(discovered.currentValue).toBe('agentworks/'+models[0]);
  expect(await api('/api/sessions',{provider:'opencode',cwd:project,modelProvider:subscription.id},400)).toMatch(/OpenAI-compatible/);

  await page.goto(base);
  await page.locator('#new-session').click();
  await page.locator('#provider').selectOption('opencode');
  const select=page.locator('#create-model-provider');
  const section=page.locator('#create-section-model');
  if(!await section.evaluate(d=>d.open))await section.locator('summary').click();
  await expect(select).toBeVisible();
  // OpenCode starts on its free models; only OpenAI-compatible profiles are offered.
  await expect(select).toHaveValue('');
  await expect(select.locator('option')).toHaveText(['OpenCode free models','OpenCode fixture']);
  await select.selectOption(profile.id);
  await expect(page.locator('#create-model')).toHaveValue('agentworks/'+models[0]);
  await page.locator('#directory').fill(project);await page.locator('#load-models').click();
  await expect(page.locator('#create-model option')).toHaveText(['Harness default',...models.map(m=>`${m} · agentworks/${m}`)]);
  await page.locator('#create-model').selectOption('agentworks/'+models[1]);
  await page.locator('#create-submit').click();
  await expect(page.locator('#create-dialog')).toBeHidden();
  const session=await until(async()=>(await api('/api/sessions')).find(s=>s.provider==='opencode'&&s.status==='idle'));
  expect(session.modelProvider).toBe(profile.id);
  const path='/api/sessions/'+session.id;
  let state=await idle(path);
  // Only the profile's models are advertised: OpenCode's built-in providers are off.
  expect(state.models.options.map(o=>o.value).sort()).toEqual(models.map(m=>'agentworks/'+m));
  expect(state.models.currentValue).toBe('agentworks/'+models[1]);
  await prompt(path,'OPENCODE_MARKER_'+randomUUID(),1,models[1]);

  // Model change within the profile, then a harness restart restores it.
  await api(path+'/model',{model:'agentworks/'+models[0]});await idle(path,1);
  await prompt(path,'OPENCODE_SECOND_'+randomUUID(),2,models[0]);
  await api(path+'/restart',{});state=await idle(path,2);
  expect(state.models.currentValue).toBe('agentworks/'+models[0]);
  await prompt(path,'OPENCODE_AFTER_RESTART_'+randomUUID(),3,models[0]);

  // The isolated OpenCode store holds no copy of the key.
  const files=await readdir(join(dir,'runtime','.agentworks','opencode'),{recursive:true});
  for(const file of files.filter(f=>/\.(json|jsonc|log)$/.test(f))){
    expect(await readFile(join(dir,'runtime','.agentworks','opencode',file),'utf8')).not.toContain('oc-fixture-key');
  }
  await fetch(base+path,{method:'DELETE',headers:{Origin:base}});
});

test('remote worker runs OpenCode against a managed provider',async()=>{
  test.setTimeout(240000);
  const binary=resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks');
  const host=await api('/api/hosts',{name:'OpenCode provider worker',destination:'dev@opencode-provider',command:binary});
  let path;
  try{
    const worker=await until(async()=>{
      const h=(await api('/api/catalog')).hosts.find(h=>h.id===host.id);
      return h?.status==='connected'&&h.worker;
    });
    expect(worker.opencodeModelProviders).toBe(true);
    const roots=await fetch(base+'/api/hosts/'+host.id+'/roots',{method:'PUT',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify({roots:[project]})});
    expect(roots.status,await roots.text()).toBe(200);
    const profile=await api('/api/model-providers',{operation:'save',profile:{name:'Remote OpenCode fixture',baseUrl:fixtureUrl(),apiKey:'oc-fixture-key',defaultModel:models[0],hostIds:[host.id]}});
    // Not enabled locally: the host assignment is enforced.
    expect(await api('/api/sessions',{provider:'opencode',cwd:project,modelProvider:profile.id},400)).toMatch(/not available on this host/);
    // API callers may name the endpoint's own model ID.
    const session=await api('/api/sessions',{provider:'opencode',hostId:host.id,cwd:project,modelProvider:profile.id,model:models[1]});
    path='/api/sessions/'+session.id;
    const state=await idle(path);
    expect(state.models.currentValue).toBe('agentworks/'+models[1]);
    await prompt(path,'OPENCODE_REMOTE_'+randomUUID(),1,models[1]);
  }finally{
    if(path)await fetch(base+path,{method:'DELETE',headers:{Origin:base}});
    const res=await fetch(base+'/api/hosts/'+host.id,{method:'DELETE',headers:{Origin:base}});
    expect(res.status,await res.text()).toBe(200);
  }
});
