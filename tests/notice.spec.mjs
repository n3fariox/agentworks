import {test,expect} from '@playwright/test';
import {createServer} from 'node:http';
import {readFile} from 'node:fs/promises';
import {resolve,extname} from 'node:path';

let server,base;
test.beforeAll(async()=>{
  server=createServer(async(req,res)=>{
    const name=req.url==='/'?'index.html':req.url.slice(1);
    if(!/^[\w.-]+$/.test(name)){res.writeHead(404);res.end();return;}
    try{const data=await readFile(resolve('web',name));res.setHeader('Content-Type',({'.js':'text/javascript','.css':'text/css','.html':'text/html'})[extname(name)]||'text/plain');res.end(data);}
    catch{res.writeHead(404);res.end();}
  });
  await new Promise((ok,fail)=>{server.once('error',fail);server.listen(0,'127.0.0.1',ok);});
  base=`http://127.0.0.1:${server.address().port}`;
});
test.afterAll(async()=>{await new Promise(ok=>server.close(ok));});

const acp=(seq,data)=>({kind:'acp',seq,data});

test('ACP multi-server MCP notices collapse, deliver across snapshot/live, and stay dismissed until restart',async({page})=>{
  const session={id:'notice-fixture',title:'Notice fixture',provider:'claude-rust',cwd:'/fixture',status:'running',hostId:'local'};
  const twenty=Array.from({length:20},(_,i)=>i<14?`• corp-svc-${i+1} (needs-auth)`:`• tool-${i+1} (failed: spawn ENOENT)`).join('\n');
  let liveNotices=[{sessionUpdate:'notice',_noticeId:'run-1',severity:'warning',title:'20 MCP servers unavailable (14 need authentication, 6 failed)',description:twenty}];
  const history=[
    {kind:'user',seq:1,data:{text:'Hello'}},
    acp(2,{sessionUpdate:'tool_call',toolCallId:'t1',title:'Read file',kind:'read',status:'completed'}),
    acp(3,{sessionUpdate:'agent_message_chunk',messageId:'m1',content:{type:'text',text:'Done.'}}),
    {kind:'status',seq:4,data:{status:'idle'}},
  ];
  session.status='idle';
  let socket;
  const snapshot=()=>({kind:'snapshot',seq:100,session,events:history,liveNotices,approvals:[],commands:[],permissionModes:{options:[]},toolProgress:{}});
  await page.addInitScript(()=>localStorage.setItem('agentworks-session','notice-fixture'));
  await page.routeWebSocket('**/api/sessions/*/events',ws=>{socket=ws;ws.send(JSON.stringify(snapshot()));});
  await page.route('**/api/**',async route=>{
    const path=new URL(route.request().url()).pathname,json=data=>route.fulfill({json:data});
    if(path==='/api/status')return json({roots:['/fixture'],defaultModels:{},providers:[{id:'claude-rust',name:'Claude',installed:true}]});
    if(path==='/api/catalog')return json({projects:[],hosts:[{id:'local',name:'Local',status:'connected'}],locations:[]});
    if(path==='/api/sessions')return json([session]);
    if(path==='/api/automations')return json([]);
    if(path==='/api/markdown/batch')return json({results:route.request().postDataJSON().items.map(i=>({html:`<p>${i.text}</p>`}))});
    if(path===`/api/sessions/${session.id}`)return json(snapshot());
    return json({});
  });
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  await page.goto(base);await expect(page.locator('#header-title')).toHaveText('Notice fixture');

  const card=page.locator('details.notice-card.notice-warning');
  await expect(card).toHaveCount(1);
  await expect(card).not.toHaveAttribute('open','');
  await expect(card.locator('.notice-title')).toHaveText('20 MCP servers unavailable (14 need authentication, 6 failed)');
  // Duplicate live delivery of the same _noticeId does not render a second banner.
  socket.send(JSON.stringify({kind:'acp',data:liveNotices[0]}));
  await expect(card).toHaveCount(1);

  await card.locator('summary').click();
  await expect(card).toHaveAttribute('open','');
  await expect(card.locator('.notice-description')).toContainText('corp-svc-1 (needs-auth)');
  await expect(card.locator('.notice-description')).toContainText('tool-20 (failed: spawn ENOENT)');
  await card.locator('.notice-dismiss').click();
  await expect(card).toHaveCount(0);

  // Reloading while the same harness run is active keeps the dismissed notice hidden.
  await page.reload();
  await expect(page.locator('.message.assistant')).toHaveText(/Done\./);
  await expect(card).toHaveCount(0);

  // A restarted harness run assigns a new _noticeId and shows the notice again.
  liveNotices=[{sessionUpdate:'notice',_noticeId:'run-2',severity:'warning',title:'20 MCP servers unavailable (14 need authentication, 6 failed)',description:twenty}];
  await page.reload();
  await expect(card).toHaveCount(1);
  await expect(page.locator('.work-log .notice-card')).toHaveCount(0);

  // Suspending hides live notices immediately.
  session.status='suspended';session.explicitlySuspended=true;
  socket.send(JSON.stringify({kind:'status',seq:5,data:{status:'suspended',explicitlySuspended:true}}));
  await expect(card).toHaveCount(0);
  // Late notices while suspended are also ignored.
  socket.send(JSON.stringify({kind:'acp',data:{sessionUpdate:'notice',_noticeId:'run-3',severity:'warning',title:'Late notice'}}));
  await expect(page.locator('#messages .notice-card')).toHaveCount(0);
  expect(errors).toEqual([]);
});
