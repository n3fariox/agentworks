import {test,expect} from '@playwright/test';
import {readFile} from 'node:fs/promises';

const base='http://127.0.0.1:4399';
const html=(await readFile(new URL('../web/index.html',import.meta.url),'utf8'))
  .replace('<script type="module" src="./pwa.js"></script>','');
const script=await readFile(new URL('../web/browser-diagnostics.js',import.meta.url),'utf8');
const css=await readFile(new URL('../web/style.css',import.meta.url),'utf8');

// Use the actual page and collector without starting any agent or calling a provider.
async function fixture(page,{mount='/',startup='',offline=false,blockedStorage=false}={}){
  const received=[];let unavailable=offline;
  if(blockedStorage)await page.addInitScript(()=>Object.defineProperty(window,'sessionStorage',{get(){throw new Error('Storage disabled');}}));
  await page.setViewportSize({width:390,height:844});
  await page.route(base+'/**',async route=>{
    const path=new URL(route.request().url()).pathname.slice(mount.length);
    if(path==='api/browser-errors'){
      received.push(route.request().postDataJSON());
      return route.fulfill({status:unavailable?503:204,body:''});
    }
    if(path==='browser-diagnostics.js')return route.fulfill({contentType:'text/javascript',body:script});
    if(path==='app.js')return route.fulfill({contentType:'text/javascript',body:startup});
    if(path.endsWith('.css'))return route.fulfill({contentType:'text/css',body:path==='style.css'?css:''});
    if(path==='')return route.fulfill({contentType:'text/html',body:html});
    return route.fulfill({status:404,body:''});
  });
  await page.goto(base+mount);
  return {received,online(){unavailable=false;}};
}
const fail=(page,message='Cannot set properties of null (setting hidden)')=>page.evaluate(message=>{
  setTimeout(()=>{throw new Error(message);},0);
},message);
const reports=page=>page.evaluate(()=>JSON.parse(sessionStorage.getItem('agentworks-browser-errors@'+location.pathname))||[]);

test('captures a startup crash before app initialization and exposes diagnostics on mobile',async({page})=>{
  const f=await fixture(page,{startup:'throw new Error("startup failure");'});
  await expect.poll(()=>f.received.length).toBe(1);
  const r=f.received[0];expect(r.message).toBe('startup failure');expect(r.stack).toContain('/app.js:1:');
  expect(r.context.width).toBe(390);expect(r.context.userAgent).toBeTruthy();
  await page.locator('#browser-error-open').click();
  await expect(page.locator('#browser-diagnostics-dialog')).toBeVisible();
  await expect(page.locator('#browser-diagnostics-text')).toHaveValue(new RegExp('startup failure'));
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
  // Plain HTTP / clipboard rejection still leaves selectable text on the phone.
  await page.evaluate(()=>Object.defineProperty(navigator,'clipboard',{value:{writeText:()=>Promise.reject(new Error('Unavailable'))},configurable:true}));
  await page.locator('#browser-diagnostics-copy').click();
  await expect(page.locator('#browser-diagnostics-copy-status')).toHaveText('Select and copy the diagnostics below.');
  expect(await page.locator('#browser-diagnostics-text').evaluate(n=>n.selectionEnd-n.selectionStart)).toBeGreaterThan(0);
});

test('records safe context and control IDs, redacts credentials, and excludes inputs',async({page})=>{
  const f=await fixture(page);
  await page.evaluate(()=>{
    browserDiagnostics.context({session:'12345678-1234-1234-1234-123456789abc',provider:'codex-rust',build:'test-build',status:'idle',view:'session',connection:'connected',prompt:'private input'});
    document.getElementById('prompt').value='private input';
    document.getElementById('new-session').click();
    setTimeout(()=>{throw new Error('Bearer secret-bearer apiKey=sk-private password=secret-password https://host.test/app.js?token=secret-query#secret-fragment');},0);
  });
  await expect.poll(()=>f.received.length).toBe(1);
  const r=f.received[0],serialized=JSON.stringify(r);
  expect(r.context.status).toBe('idle');expect(r.actions.map(a=>a.control)).toContain('new-session');
  for(const secret of ['private input','secret-bearer','sk-private','secret-password','secret-query','secret-fragment'])expect(serialized).not.toContain(secret);
  expect(r.message).toContain('[redacted]');
  expect(r.stack).toBeTruthy();expect(r).not.toHaveProperty('delivered');
});

test('reports unhandled rejections without including API response bodies',async({page})=>{
  const f=await fixture(page);
  await page.evaluate(()=>{
    const error=new Error('private response body');error.diagnosticMessage='HTTP 500 POST API request failed';
    void Promise.reject(error);
  });
  await expect.poll(()=>f.received.length).toBe(1);
  expect(f.received[0].kind).toBe('rejection');expect(f.received[0].message).toBe('HTTP 500 POST API request failed');
  expect(JSON.stringify(f.received)).not.toContain('private response body');
});

test('collects caught errors logged to console while ignoring arbitrary console data',async({page})=>{
  const f=await fixture(page);
  await page.evaluate(()=>{
    console.error('private response', {prompt:'private input'});
    console.error('Could not apply session event',new TypeError('Cannot set properties of null'));
    browserDiagnostics.report(new ReferenceError('Missing UI variable'));
  });
  await expect.poll(()=>f.received.length).toBe(2);
  expect(f.received.map(r=>r.kind)).toEqual(['console','caught']);
  expect(f.received[0].stack).toContain('TypeError');
  expect(JSON.stringify(f.received)).not.toContain('private');
});

test('unsent errors survive refresh, retry under a mounted path, and can be cleared',async({page})=>{
  const f=await fixture(page,{mount:'/tools/agents/',offline:true});
  await fail(page);
  await expect.poll(()=>f.received.length).toBe(1);
  const id=f.received[0].id;
  await expect.poll(async()=>(await reports(page))[0]?.delivered).toBe(false);
  f.online();await page.reload();
  await expect.poll(async()=>(await reports(page))[0]?.delivered).toBe(true);
  expect(f.received[1].id).toBe(id);
  await page.locator('#browser-error-open').click();
  await expect(page.locator('#browser-diagnostics-status')).toContainText('0 waiting to send');
  await page.locator('#browser-diagnostics-clear').click();
  await expect(page.locator('#browser-error-open')).toBeHidden();expect(await reports(page)).toEqual([]);
});

test('deduplicates repeated errors and bounds retention and network traffic',async({page})=>{
  const f=await fixture(page);
  await page.evaluate(()=>{for(let i=0;i<30;i++)dispatchEvent(new ErrorEvent('error',{message:'same error',filename:'app.js',lineno:7}));});
  await expect.poll(()=>f.received.length).toBe(1);expect((await reports(page)).length).toBe(1);
  await page.evaluate(()=>{for(let i=0;i<30;i++)dispatchEvent(new ErrorEvent('error',{message:'distinct '+i}));});
  await expect.poll(async()=>(await reports(page)).length).toBe(20);
  await expect.poll(()=>f.received.length).toBe(10);
  expect((await reports(page)).at(-1).message).toBe('distinct 29');
});

test('storage restrictions do not break error reporting or diagnostics',async({page})=>{
  const f=await fixture(page,{blockedStorage:true});await fail(page);
  await expect.poll(()=>f.received.length).toBe(1);
  await page.locator('#browser-error-open').click();
  await expect(page.locator('#browser-diagnostics-text')).toHaveValue(new RegExp('Cannot set properties of null'));
  await expect(page.locator('#browser-diagnostics-status')).toContainText('Browser storage is unavailable');
});

test('the send button reports why sending failed, then confirms delivery',async({page})=>{
  const f=await fixture(page,{offline:true});await fail(page);
  await expect.poll(()=>f.received.length).toBe(1);
  await page.locator('#browser-error-open').click();
  const status=page.locator('#browser-diagnostics-status'),send=page.locator('#browser-diagnostics-send'),note=page.locator('#browser-diagnostics-copy-status');
  await expect(status).toContainText('0 sent to the server log, 1 waiting to send (last attempt: server answered HTTP 503)');
  await expect(send).toHaveText('Send 1 now');
  await send.click();await expect(note).toHaveText('Sent 0 of 1; server answered HTTP 503.');
  f.online();await send.click();
  await expect(note).toHaveText('Sent 1 report(s) to the server log.');
  await expect(status).toContainText('1 sent to the server log, 0 waiting to send.');
  await expect(send).toHaveText('All sent');await expect(send).toBeDisabled();
});
