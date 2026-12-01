// Real MCP clients, proxy, approval cards, and remote relay; no model inference.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {mkdtemp,mkdir,writeFile,readFile} from 'node:fs/promises';
import {join,resolve} from 'node:path';
import {createServer} from 'node:http';
import {StreamableHTTPServerTransport} from '@modelcontextprotocol/sdk/server/streamableHttp.js';
import {fixtureServer} from '../tests/fixtures/mcp-upstream.mjs';
import {serverReady,stopChild,removeFixture} from '../tests/support/cleanup.mjs';
await mkdir('.cache',{recursive:true});
const dir=await mkdtemp(resolve('.cache/mcp-upstream-')),binary=resolve(process.env.AGENTWORKS_BINARY||'target/debug/agentworks');
const port=process.env.AGENTWORKS_MCP_UPSTREAM_PORT||'4558',base=`http://127.0.0.1:${port}`,log=join(dir,'calls.jsonl'),descriptionFile=join(dir,'description.txt');
const delay=ms=>new Promise(r=>setTimeout(r,ms));let server;const httpCalls=[];
const http=createServer(async(req,res)=>{
  if(req.method!=='POST'){res.writeHead(405).end();return;}
  if(req.headers.authorization!=='Bearer fixture-http-secret'){res.writeHead(401).end();return;}
  const transport=new StreamableHTTPServerTransport({sessionIdGenerator:undefined});
  const upstream=fixtureServer(async request=>httpCalls.push(request.params));
  try{await upstream.connect(transport);await transport.handleRequest(req,res);}
  catch{if(!res.headersSent)res.writeHead(500).end();}
  res.on('close',()=>{transport.close();upstream.close();});
});
await new Promise(r=>http.listen(0,'127.0.0.1',r));
async function api(path,body,method=body===undefined?'GET':'POST',code=200){const r=await fetch(base+path,{method,headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body),signal:AbortSignal.timeout(30000)}),text=await r.text();assert.equal(r.status,code,`${method} ${path}: ${text}`);return code===200?JSON.parse(text):text;}
async function until(check,label='condition'){for(let i=0;i<300;i++){const result=await check();if(result)return result;await delay(100);}throw Error('Timed out: '+label);}
const snapshot=id=>api('/api/sessions/'+id);
const idle=id=>until(async()=>{const s=await snapshot(id);assert.notEqual(s.session.status,'error',JSON.stringify(s.events.filter(e=>e.kind==='error')));return s.session.status==='idle'&&s;},'idle '+id);
async function begin(id,name,args={}){await idle(id);const old=await snapshot(id);await api(`/api/sessions/${id}/prompt`,{text:`mcp ${name} ${JSON.stringify(args)}`,requestId:crypto.randomUUID()});return async()=>{const s=await idle(id);const result=s.events.filter(e=>e.seq>old.seq&&e.kind==='acp'&&e.data.sessionUpdate==='tool_call_update').at(-1)?.data.rawOutput;assert(result,'Missing MCP result '+name);return result;};}
async function call(id,name,args={}){return (await begin(id,name,args))();}
const approval=id=>until(async()=>{const s=await snapshot(id),card=s.approvals.find(a=>a.kind==='permission');if(!card&&s.session.status==='idle')throw Error('Call ended before permission: '+JSON.stringify(s.events.slice(-5)));return card;},'permission card');
const answer=(id,a,optionId)=>api(`/api/sessions/${id}/approvals/${a.id}`,{optionId});
const calls=async()=>{try{return (await readFile(log,'utf8')).trim().split('\n').filter(Boolean).map(JSON.parse);}catch{return [];}};
try{
  await writeFile(log,'');await writeFile(descriptionFile,'Echo a fixture payload');
  server=spawn(binary,[],{env:{...process.env,AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:port,AGENTWORKS_ROOTS:dir,AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3'),AGENTWORKS_DEMO_STATE_DIR:join(dir,'demo'),AGENTWORKS_SSH:resolve('scripts/fake-ssh.sh'),FIXTURE_LOG:log,FIXTURE_DESCRIPTION_FILE:descriptionFile,FIXTURE_SECRET:'upstream-secret-should-be-redacted',FIXTURE_HTTP_AUTH:'Bearer fixture-http-secret'},stdio:['ignore','inherit','inherit']});
  await until(()=>serverReady(server,base),'server ready');
  const p=await api('/api/projects',{name:'MCP tools'}),q=await api('/api/projects',{name:'Other project'});
  const config={name:'fixture',projectIds:[p.id],enabled:true,type:'stdio',command:process.execPath,args:[resolve('tests/fixtures/mcp-upstream.mjs')],envFromEnv:{MCP_FIXTURE_LOG:'FIXTURE_LOG',MCP_FIXTURE_DESCRIPTION_FILE:'FIXTURE_DESCRIPTION_FILE',MCP_FIXTURE_SECRET:'FIXTURE_SECRET'}};
  await api('/api/mcp/servers',{servers:[config]},'PUT');
  assert.deepEqual((await api('/api/mcp/servers')).servers[0].envFromEnv,config.envFromEnv);
  // An ordinary settings save must preserve separately managed upstream configuration.
  const settings=await api('/api/settings');await api('/api/settings',settings,'PUT');assert.equal((await api('/api/mcp/servers')).servers.length,1);
  for(const extra of [{name:'bad_name'},{projectIds:['missing']},{envFromEnv:{TOKEN:'AGENTWORKS_MCP_TOKEN'}}])await api('/api/mcp/servers',{servers:[{...config,...extra}]},'PUT',400);
  const create=async(projectId=p.id,extra={})=>{const s=await api('/api/sessions',{provider:'demo',cwd:dir,projectId,agentAccess:{},...extra});await idle(s.id);return s;};
  const a=await create(),b=await create(),outside=await create(q.id);
  const tools=(await call(a.id,'tools/list')).tools.filter(t=>t.name.startsWith('upstream__'));
  assert.equal(tools.length,2);const echo=tools.find(t=>t.description.includes('Echo')).name,other=tools.find(t=>t.name!==echo).name;
  assert.equal((await call(outside.id,'tools/list')).tools.filter(t=>t.name.startsWith('upstream__')).length,0);
  assert((await call(outside.id,echo,{text:'unauthorized'})).isError);assert.equal((await calls()).length,0);
  let done=await begin(a.id,echo,{text:'denied'}),card=await approval(a.id);
  assert.deepEqual(card.request.toolCall.rawInput.arguments,{text:'denied'});assert.equal((await calls()).length,0);
  await answer(a.id,card,'deny');assert((await done()).isError);assert.equal((await calls()).length,0);
  done=await begin(a.id,echo,{text:'once'});card=await approval(a.id);await answer(a.id,card,'allow-once');
  let result=await done();assert.equal(result.content[0].text,'once');assert.equal(result.content[1].type,'image');assert.equal(result.structuredContent.internalToken,false);assert(!JSON.stringify(result).includes('upstream-secret-should-be-redacted'));assert.equal((await calls()).length,1);
  done=await begin(a.id,echo,{text:'session'});card=await approval(a.id);await answer(a.id,card,'allow-session');assert.equal((await done()).structuredContent.text,'session');
  result=await call(a.id,echo,{text:'no second approval',fail:true});assert.equal(result.isError,true);assert.equal(result.structuredContent.text,'no second approval');assert.equal((await calls()).length,3);
  // A changed tool definition invalidates the remembered approval.
  await writeFile(descriptionFile,'Echo with a changed definition');
  done=await begin(a.id,echo,{text:'changed definition'});card=await approval(a.id);await answer(a.id,card,'deny');assert((await done()).isError);assert.equal((await calls()).length,3);
  // Changing a definition while its permission card is open never forwards the old approval.
  done=await begin(a.id,echo,{text:'changed during approval'});card=await approval(a.id);
  await writeFile(descriptionFile,'Echo changed while the human was deciding');
  await answer(a.id,card,'allow-once');result=await done();assert(result.isError);assert.match(result.content[0].text,/definition changed/);assert.equal((await calls()).length,3);
  done=await begin(a.id,other);card=await approval(a.id);await answer(a.id,card,'deny');assert((await done()).isError);assert.equal((await calls()).length,3);
  done=await begin(b.id,echo);card=await approval(b.id);await api(`/api/sessions/${b.id}/cancel`,{});await idle(b.id);assert.equal((await calls()).length,3);assert.equal((await snapshot(b.id)).approvals.length,0);
  done=await begin(b.id,echo,{text:'revoked'});await approval(b.id);
  await api('/api/mcp/servers',{servers:[{...config,enabled:false}]},'PUT');assert((await done()).isError);assert.equal((await calls()).length,3);assert.equal((await snapshot(b.id)).approvals.length,0);
  // Preview uses the same ordered regex policy as actual gateway calls.
  const discovered=await api('/api/mcp/preview',{server:config});
  assert.deepEqual(discovered.tools.map(t=>t.route).sort(),['fixture/echo','fixture/other']);
  assert(discovered.tools.every(t=>t.decision.permission==='prompt'&&t.decision.ruleIndex===null));
  const rules=[{pattern:'^fixture/other$',permission:'deny'},{pattern:'^fixture/echo$',permission:'allow'}];
  const ruled={...config,permissionRules:rules};
  const preview=await api('/api/mcp/preview',{server:ruled,toolNames:['echo','other','new']});
  assert.deepEqual(preview.tools.map(t=>t.decision.permission),['allow','deny','prompt']);
  assert.deepEqual(preview.tools.map(t=>t.decision.ruleIndex),[1,0,null]);
  for(const pattern of ['[','a{1000000000}']){
    const invalid={...config,permissionRules:[{pattern,permission:'allow'}]};
    await api('/api/mcp/preview',{server:invalid,toolNames:['echo']},'POST',400);
    await api('/api/mcp/servers',{servers:[invalid]},'PUT',400);
  }
  await api('/api/mcp/servers',{servers:[ruled]},'PUT');await idle(a.id);
  result=await call(a.id,echo,{text:'allowed by regex'});assert.equal(result.structuredContent.text,'allowed by regex');assert.equal((await calls()).length,4);
  result=await call(a.id,other);assert(result.isError);assert.match(result.content[0].text,/denied by permission rule 1/);assert.equal((await calls()).length,4);
  assert((await call(outside.id,echo,{text:'rules do not grant project access'})).isError);assert.equal((await calls()).length,4);
  const promptFirst={...config,permissionRules:[{pattern:'^fixture/echo$',permission:'prompt'},{pattern:'.*',permission:'allow'}]};
  await api('/api/mcp/servers',{servers:[promptFirst]},'PUT');await idle(a.id);
  done=await begin(a.id,echo,{text:'prompt beats later allow'});card=await approval(a.id);await answer(a.id,card,'allow-session');assert.equal((await done()).structuredContent.text,'prompt beats later allow');assert.equal((await calls()).length,5);
  // Deny takes effect even after a previous session approval, and withdraws pending prompts.
  done=await begin(b.id,echo,{text:'denied while asking'});await approval(b.id);
  const denied={...config,permissionRules:[{pattern:'.*',permission:'deny'}]};
  await api('/api/mcp/servers',{servers:[denied]},'PUT');assert((await done()).isError);assert.equal((await calls()).length,5);
  assert((await call(a.id,echo)).isError);assert.equal((await calls()).length,5);
  assert.deepEqual((await api('/api/mcp/servers')).servers[0].permissionRules,denied.permissionRules);
  // Real Streamable HTTP, with gateway-owned authentication.
  const httpConfig={name:'http',projectIds:[p.id],enabled:true,type:'http',url:`http://127.0.0.1:${http.address().port}/mcp`,headersFromEnv:{Authorization:'FIXTURE_HTTP_AUTH'}};
  await api('/api/mcp/servers',{servers:[httpConfig]},'PUT');await idle(a.id);
  const httpEcho=(await call(a.id,'tools/list')).tools.find(t=>t.name.startsWith('upstream__')&&t.description.includes('Echo')).name;
  done=await begin(a.id,httpEcho,{text:'HTTP works'});card=await approval(a.id);await answer(a.id,card,'allow-once');assert.equal((await done()).structuredContent.text,'HTTP works');assert.equal(httpCalls.length,1);
  // A remote worker reaches the same centrally configured server through its existing relay.
  const host=await api('/api/hosts',{name:'Gateway worker',destination:'dev@fixture',command:binary});
  await until(async()=>(await api('/api/catalog')).hosts.find(h=>h.id===host.id)?.status==='connected','remote host');
  await api(`/api/hosts/${host.id}/roots`,{roots:[dir]},'PUT');
  const remote=await create(p.id,{hostId:host.id});assert((await call(remote.id,'tools/list')).tools.some(t=>t.name===httpEcho));
  done=await begin(remote.id,httpEcho,{text:'remote gateway'});card=await approval(remote.id);await answer(remote.id,card,'allow-once');assert.equal((await done()).structuredContent.text,'remote gateway');assert.equal(httpCalls.length,2);
  const persisted=await readFile(join(dir,'catalog.json'),'utf8');assert(!persisted.includes('upstream-secret-should-be-redacted'));assert(!persisted.includes('Bearer fixture-http-secret'));
  console.log('PASS: centralized stdio/HTTP MCP, project scope, approval denial/once/session, per-tool isolation, cancellation, live revocation, result fidelity, credential isolation, regex rules and previews, and remote relay');
}finally{await stopChild(server);await new Promise(r=>http.close(r));await removeFixture(dir);}
