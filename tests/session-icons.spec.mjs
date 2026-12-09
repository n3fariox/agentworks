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

const PROVIDERS=['demo','claude-rust','codex-rust','goose','harness','antigravity','opencode','hermes','hermes-managed'];

test('session browser, empty state, and assistant avatar show an icon for the internal harness and all providers',async({page})=>{
  const sessions=PROVIDERS.map(provider=>({id:`s-${provider}`,title:`Session ${provider}`,provider,cwd:'/fixture',status:'idle',hostId:'local'}));
  const history=new Map(sessions.map(s=>[s.id,[]]));
  const sockets=new Map();
  const snapshot=s=>({kind:'snapshot',seq:1,session:s,events:history.get(s.id),approvals:[],commands:[],permissionModes:{options:[]},toolProgress:{}});

  await page.addInitScript(()=>localStorage.setItem('agentworks-session','s-harness'));
  await page.routeWebSocket('**/api/sessions/*/events',ws=>{
    const session=sessions.find(s=>ws.url().includes(`/${s.id}/`));
    if(!session)return;
    sockets.set(session.id,ws);
    ws.send(JSON.stringify(snapshot(session)));
  });
  await page.route('**/api/**',async route=>{
    const path=new URL(route.request().url()).pathname,json=data=>route.fulfill({json:data});
    if(path==='/api/status')return json({roots:['/fixture'],defaultModels:{},providers:PROVIDERS.map(id=>({id,name:id,installed:true}))});
    if(path==='/api/catalog')return json({projects:[],hosts:[{id:'local',name:'Local',status:'connected'}],locations:[]});
    if(path==='/api/sessions')return json(sessions);
    if(path==='/api/automations')return json([]);
    if(path==='/api/markdown/batch')return json({results:route.request().postDataJSON().items.map(i=>({html:`<p>${i.text}</p>`}))});
    const session=sessions.find(s=>path===`/api/sessions/${s.id}`);
    if(session)return json(snapshot(session));
    return json({});
  });

  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  await page.goto(base);
  await expect(page.locator('#header-title')).toHaveText('Session harness');

  for(const provider of PROVIDERS){
    const item=page.locator(`.session-item[data-session-id="s-${provider}"]`);
    await expect(item).toBeVisible();
    const iconText=(await item.locator('.session-icon').textContent())?.trim()||'';
    expect(iconText.length,`${provider} should have a session-icon`).toBeGreaterThan(0);
  }

  const harnessItem=page.locator('.session-item[data-session-id="s-harness"]');
  await expect(harnessItem.locator('.session-icon')).toHaveText('❖');
  await expect(harnessItem.locator('small')).toContainText('Agentworks harness');
  await expect(page.locator('.session-empty .empty-symbol')).toHaveText('❖');

  const ws=sockets.get('s-harness');
  ws.send(JSON.stringify({kind:'acp',seq:2,data:{sessionUpdate:'agent_message_chunk',messageId:'m1',content:{type:'text',text:'Hello from harness'}}}));
  await expect(page.locator('.message.assistant .avatar')).toHaveText('❖');
  await expect(page.locator('.message.assistant .message-label')).toContainText('Agentworks harness');
  expect(errors).toEqual([]);
});
