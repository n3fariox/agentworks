import {test,expect} from '@playwright/test';
import {spawn} from 'node:child_process';
import {createServer} from 'node:http';
import {mkdtemp,mkdir,readFile,readdir,writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {serverReady,stopChild,removeFixture} from './support/cleanup.mjs';

// Provider API keys are service credentials: encrypted with the secrets, readable only
// while they are unlocked, and moved out of the old plaintext file at startup.
const base='http://127.0.0.1:4547';
const id='3f8a2c1e-5b6d-4e7f-8a9b-0c1d2e3f4a5b';
let dir,server,fixture,output='',accepted='legacy-plaintext-key';
async function call(path,body,method){
  const res=await fetch(base+path,{method:method||(body===undefined?'GET':'POST'),headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body)});
  return {ok:res.ok,status:res.status,body:res.headers.get('content-type')?.includes('json')?await res.json():await res.text()};
}
async function api(path,body,method){const r=await call(path,body,method);expect(r.ok,JSON.stringify(r.body)).toBe(true);return r.body;}
// Every file the server keeps provider keys or secrets in, as text.
async function stored(){
  const files=[...(await readdir(join(dir,'providers'))).map(f=>join(dir,'providers',f)),...(await readdir(dir)).filter(f=>f.startsWith('sessions.sqlite3')).map(f=>join(dir,f))];
  return (await Promise.all(files.map(f=>readFile(f).then(b=>b.toString('latin1')).catch(()=>'')))).join('\n');
}
const testConnection=()=>call('/api/model-providers',{operation:'test',id});

test.beforeAll(async()=>{
  dir=await mkdtemp(join(tmpdir(),'agentworks-provider-keys-'));
  fixture=createServer((req,res)=>{
    if(req.headers.authorization!==`Bearer ${accepted}`){res.writeHead(401);res.end();return;}
    res.writeHead(200,{'Content-Type':'application/json'});res.end(JSON.stringify({data:[{id:'fixture-model'}]}));
  });
  await new Promise(r=>fixture.listen(0,'127.0.0.1',r));
  // A provider saved by an older version, with its key in plaintext.
  await mkdir(join(dir,'providers'),{recursive:true,mode:0o700});
  await writeFile(join(dir,'providers','profiles.json'),JSON.stringify([{id,name:'Legacy provider',baseUrl:`http://127.0.0.1:${fixture.address().port}/v1`,kind:'openai-compatible',defaultModel:'fixture-model',hostIds:['local']}]),{mode:0o600});
  await writeFile(join(dir,'providers','credentials.json'),JSON.stringify({[id]:accepted}),{mode:0o600});
  server=spawn(resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks'),[],{env:{...process.env,
    AGENTWORKS_SSH:resolve('scripts/fake-ssh.sh'),AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4547',AGENTWORKS_ROOTS:dir,AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),
    AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3'),AGENTWORKS_MODEL_PROVIDERS_DIR:join(dir,'providers'),AGENTWORKS_DEMO_STATE_DIR:join(dir,'demo')},stdio:['ignore','pipe','pipe']});
  server.stdout.on('data',b=>output+=b);server.stderr.on('data',b=>output+=b);
  let error;server.on('error',e=>error=e);
  await expect.poll(async()=>{if(error)throw error;if(server.exitCode!==null)throw Error(output);return serverReady(server,base);},{timeout:10000}).toBe(true);
});
test.afterAll(async()=>{await stopChild(server);fixture?.closeAllConnections();if(fixture)await new Promise(r=>fixture.close(r));await removeFixture(dir);});

test('provider keys move into the secrets, stay encrypted at rest, and follow the lock',async()=>{
  // Moved at startup: gone from the plaintext file, still configured and accepted.
  expect(JSON.parse(await readFile(join(dir,'providers','credentials.json'),'utf8'))).toEqual({});
  expect((await api('/api/model-providers')).profiles[0].keyConfigured).toBe(true);
  expect((await api('/api/model-providers',{operation:'test',id})).connected).toBe(true);
  expect((await api('/api/secrets')).secrets??[]).toEqual([]);

  // A new key is stored encrypted: nowhere on disk in plain text.
  accepted='replacement-provider-key';
  const profile={id,name:'Legacy provider',baseUrl:(await api('/api/model-providers')).profiles[0].baseUrl,kind:'openai-compatible',defaultModel:'fixture-model',hostIds:['local']};
  await api('/api/model-providers',{operation:'save',profile:{...profile,apiKey:accepted}});
  expect((await testConnection()).body.connected).toBe(true);
  const disk=await stored();expect(disk).not.toContain('replacement-provider-key');expect(disk).not.toContain('legacy-plaintext-key');

  // The first password replaces the secrets key and re-encrypts provider keys with it.
  await api('/api/secrets/password',{current:'',password:'correct horse battery'},'PUT');
  expect((await testConnection()).body.connected).toBe(true);

  // Locked: the key cannot be read or replaced, and says why.
  await api('/api/secrets/lock',{});
  const locked=await testConnection();expect(locked.ok).toBe(false);expect(locked.body).toContain('Secrets are locked');
  const save=await call('/api/model-providers',{operation:'save',profile:{...profile,apiKey:'another-key'}});
  expect(save.ok).toBe(false);expect(save.body).toContain('Secrets are locked');
  expect((await api('/api/model-providers')).profiles[0].keyConfigured).toBe(true);
  // Hosts connect regardless: a key is read only when a session that needs it starts.
  const host=await api('/api/hosts',{name:'Locked-secrets host',destination:'dev@locked-secrets',command:resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks')});
  await expect.poll(async()=>(await api('/api/catalog')).hosts.find(h=>h.id===host.id)?.status,{timeout:15000}).toBe('connected');
  // A session using the provider cannot start without its key, and says why.
  const session=await api('/api/sessions',{provider:'goose',cwd:dir,title:'Locked provider key',modelProvider:id,model:'fixture-model'});
  const status=async()=>(await api('/api/sessions')).find(s=>s.id===session.id)?.status;
  await expect.poll(status,{timeout:15000}).toBe('error');
  const events=JSON.stringify(await api(`/api/sessions/${session.id}`));expect(events).toContain('Secrets are locked');

  // Unlocked: back as before, and the session that could not start starts by itself.
  await api('/api/secrets/unlock',{password:'correct horse battery'});
  expect((await testConnection()).body.connected).toBe(true);
  await expect.poll(status,{timeout:20000}).toBe('idle');
  // Removing the key removes the stored credential.
  await api('/api/model-providers',{operation:'save',profile:{...profile,removeKey:true}});
  expect((await api('/api/model-providers')).profiles[0].keyConfigured).toBe(false);
});
