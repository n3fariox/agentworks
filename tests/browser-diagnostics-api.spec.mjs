import {test,expect} from '@playwright/test';
import {spawn} from 'node:child_process';
import {mkdtemp,rm} from 'node:fs/promises';
import {resolve,join} from 'node:path';
import {tmpdir} from 'node:os';
import {serverReady,stopChild} from './support/cleanup.mjs';

const base='http://127.0.0.1:4469';
let server,fixture,log='';
test.beforeAll(async()=>{
  fixture=await mkdtemp(join(tmpdir(),'agentworks-browser-errors-'));
  server=spawn(process.env.AGENTWORKS_TEST_BINARY||resolve('target/debug/agentworks'),[],{
    env:{...process.env,AGENTWORKS_PAM_SERVICE:'',AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4469',AGENTWORKS_ROOTS:fixture,
      AGENTWORKS_CATALOG_PATH:join(fixture,'catalog.json'),AGENTWORKS_DB_PATH:join(fixture,'sessions.sqlite3'),
      AGENTWORKS_TEST_TOKEN:'diagnostic-secret-sentinel'},stdio:['ignore','pipe','pipe']});
  server.on('error',e=>{log+=e.message;});
  for(const pipe of [server.stdout,server.stderr])pipe.on('data',chunk=>{log+=chunk;});
  for(let i=0;i<100;i++){
    if(server.exitCode!==null)throw Error(log);
    if(await serverReady(server,base))return;
    await new Promise(r=>setTimeout(r,100));
  }
  throw Error('Server readiness timed out: '+log);
});
test.afterAll(async()=>{await stopChild(server);if(fixture)await rm(fixture,{recursive:true,force:true});});

test('browser reporting uses the guarded API, validates payloads, redacts logs, and limits floods',async()=>{
  const report={id:'browser-test',time:Date.now(),kind:'error',message:'Cannot set hidden diagnostic-secret-sentinel',
    stack:'TypeError\n    at updateControls (http://test/app.js:42:7)',source:'http://test/app.js',line:42,column:7,
    context:{build:'browser-build',userAgent:'Mobile browser',width:390,height:844},actions:[{time:Date.now(),control:'session-more'}]};
  const post=(body,origin=base)=>fetch(base+'/api/browser-errors',{method:'POST',headers:{Origin:origin,'Content-Type':'application/json'},body:JSON.stringify(body)});
  expect((await post(report,'http://untrusted.example')).status).toBe(403);
  expect((await post({...report,prompt:'do not accept arbitrary data'})).status).toBe(422);
  expect((await post({...report,stack:'x'.repeat(24001)})).status).toBe(400);
  expect((await post({...report,stack:'x'.repeat(70000)})).status).toBe(413);
  expect((await post(report)).status).toBe(204);
  await expect.poll(()=>log).toContain('Browser UI error (client reported)');
  expect(log).toContain('browser-test');expect(log).toContain('updateControls');expect(log).toContain('[redacted:AGENTWORKS_TEST_TOKEN]');
  expect(log).not.toContain('diagnostic-secret-sentinel');
  for(let i=1;i<60;i++)expect((await post({...report,id:'browser-test-'+i})).status).toBe(204);
  expect((await post(report)).status).toBe(429);
  const index=await (await fetch(base+'/')).text();expect(index).not.toContain('<!-- BROWSER_BUILD -->');
  expect(index.indexOf('./browser-diagnostics.js')).toBeLessThan(index.indexOf('./app.js'));
  const asset=await fetch(base+'/browser-diagnostics.js');expect(asset.status).toBe(200);
  expect(asset.headers.get('content-type')).toContain('text/javascript');expect(await asset.text()).toContain('unhandledrejection');
});
