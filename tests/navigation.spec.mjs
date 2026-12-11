import {test,expect} from '@playwright/test';
import {createServer} from 'node:http';
import {readFile} from 'node:fs/promises';
import {resolve,extname,relative,sep} from 'node:path';

let server,base;
test.beforeAll(async()=>{
  const webRoot=resolve('web');
  server=createServer(async(req,res)=>{
    const urlPath=new URL(req.url,'http://127.0.0.1').pathname;
    const rel=urlPath==='/'?'index.html':urlPath.slice(1);
    const full=resolve(webRoot,rel);
    const inside=relative(webRoot,full);
    if(!inside||inside.startsWith('..')||inside.split(sep).includes('..')){res.writeHead(404);res.end();return;}
    try{
      const mime={'.js':'text/javascript','.mjs':'text/javascript','.css':'text/css','.html':'text/html','.svg':'image/svg+xml','.json':'application/json'}[extname(full)]||'text/plain';
      res.setHeader('Content-Type',mime);
      res.end(await readFile(full));
    }catch{res.writeHead(404);res.end();}
  });
  await new Promise(ok=>server.listen(0,'127.0.0.1',ok));
  base=`http://127.0.0.1:${server.address().port}`;
});
test.afterAll(async()=>{await new Promise(ok=>server.close(ok));});

const diagnostics=new WeakMap();
test.beforeEach(async({page})=>{
  const errors=[];diagnostics.set(page,errors);
  page.on('pageerror',error=>errors.push(error.message));
});
test.afterEach(async({page})=>{
  expect(diagnostics.get(page),'Unexpected browser runtime errors').toEqual([]);
});

async function setupFixture(page){
  const locations=[{id:'loc-1',hostId:'local',path:'/repo'}];
  const sessions=[
    {id:'one',title:'Session One',provider:'demo',cwd:'/repo',locationId:'loc-1',status:'idle',hostId:'local'},
    {id:'two',title:'Session Two',provider:'demo',cwd:'/repo',locationId:'loc-1',status:'idle',hostId:'local'},
  ];
  const automations=[
    {id:'auto-a',name:'Automation Alpha',provider:'demo',cwd:'/repo',locationId:'loc-1',hostId:'local',enabled:true,workflow:{version:1,trigger:{kind:'manual'},steps:[{kind:'agent',text:'First'}]}},
    {id:'auto-b',name:'Automation Beta',provider:'demo',cwd:'/repo',locationId:'loc-1',hostId:'local',enabled:true,workflow:{version:1,trigger:{kind:'manual'},steps:[{kind:'agent',text:'Second'}]}},
  ];
  sessions.push({id:'three',title:'Automated Run',provider:'demo',cwd:'/repo',locationId:'loc-1',status:'idle',hostId:'local',automation:{automationId:'auto-b',name:'Automation Beta'}});
  const files={
    'README.md':'# Root Readme\n\nOpen [note](docs/note.md).',
    'docs/note.md':'# Nested Note\n\nInside docs folder.',
  };
  const snapshot=session=>({
    kind:'snapshot',seq:2,session,providerCapabilities:{},
    events:[
      {seq:1,kind:'user',data:{text:'Hello '+session.title}},
      {seq:2,kind:'acp',data:{sessionUpdate:'agent_message_chunk',content:{type:'text',text:'Reply from '+session.title}}},
      {seq:3,kind:'turn_end',data:{stopReason:'end_turn'}},
    ],
    approvals:[],commands:[],
  });
  await page.routeWebSocket('**/api/sessions/*/events',ws=>{
    const id=new URL(ws.url()).pathname.split('/')[3];
    const session=sessions.find(s=>s.id===id);
    if(session)ws.send(JSON.stringify(snapshot(session)));
  });
  await page.route('**/api/**',async route=>{
    const req=route.request(),url=new URL(req.url()),path=url.pathname;
    const json=data=>route.fulfill({json:data});
    if(path==='/api/status')return json({roots:['/repo'],providers:[{id:'demo',name:'Demo agent',installed:true}],defaultModels:{}});
    if(path==='/api/catalog')return json({projects:[],hosts:[{id:'local',name:'Local',status:'connected',roots:['/repo']}],locations});
    if(path==='/api/sessions')return json(sessions);
    if(path==='/api/automations')return json(automations);
    const runs=path.match(/^\/api\/automations\/([^/]+)\/runs$/);
    if(runs)return json([]);
    if(path==='/api/locations/loc-1/files'){
      const dir=url.searchParams.get('path')||'';
      if(dir==='docs')return json({path:'docs',entries:[{name:'note.md',path:'docs/note.md',kind:'file'}]});
      return json({path:'',entries:[{name:'docs',path:'docs',kind:'directory'},{name:'README.md',path:'README.md',kind:'file'}]});
    }
    if(path==='/api/locations/loc-1/file'){
      const filePath=url.searchParams.get('path')||'';
      return route.fulfill({status:200,contentType:'text/plain; charset=utf-8',body:files[filePath]||'unknown'});
    }
    if(path==='/api/github/pulls')return json({hosts:[],octobot:[]});
    if(path==='/api/markdown/batch')return json({results:req.postDataJSON().items.map(item=>({html:`<p>${item.text}</p>`}))});
    if(path==='/api/markdown')return json({html:`<p>${req.postDataJSON().text.replace(/\[note\]\(docs\/note\.md\)/,'<a href="docs/note.md">note</a>')}</p>`});
    const session=sessions.find(s=>path===`/api/sessions/${s.id}`);
    if(session)return json(snapshot(session));
    return json({});
  });
}

test('desktop back/forward across overview, sessions, files, automations, and github',async({page})=>{
  await page.setViewportSize({width:1280,height:900});
  await setupFixture(page);
  await page.goto(base+'/');
  await expect(page.locator('#welcome')).toBeVisible();

  // Navigate: Overview -> Session One -> Session Two -> Files -> docs -> docs/note.md -> Automations -> Beta -> GitHub
  await page.locator('[data-session-id="one"] .session-select').click();
  await expect(page.locator('#session-heading-title')).toHaveText('Session One');
  await expect(page).toHaveURL(/\?session=one$/);

  await page.locator('[data-session-id="two"] .session-select').click();
  await expect(page.locator('#session-heading-title')).toHaveText('Session Two');
  await expect(page).toHaveURL(/\?session=two$/);

  // Clicking the already-selected session should not push a duplicate entry.
  await page.locator('[data-session-id="two"] .session-select').click();

  await page.locator('#nav-files').click();
  await expect(page.locator('#workspace-files')).toBeVisible();
  await expect(page.locator('#file-entries')).toContainText('README.md');
  await expect(page).toHaveURL(/\?view=files/);

  await page.locator('#file-entries .file-entry').filter({hasText:'docs'}).click();
  await expect(page.locator('#file-entries')).toContainText('note.md');
  await expect(page).toHaveURL(/path=docs/);

  await page.locator('#file-entries .file-entry').filter({hasText:'note.md'}).click();
  await expect(page.locator('#workspace-file-detail')).toContainText('Inside docs folder.');
  await expect(page).toHaveURL(/file=docs%2Fnote\.md/);

  await page.locator('#nav-automations').click();
  await expect(page.locator('#workspace-automations')).toBeVisible();
  await expect(page.locator('#automation-detail h1')).toHaveText('Automation Alpha');

  await page.locator('#automation-list .automation-item').filter({hasText:'Automation Beta'}).click();
  await expect(page.locator('#automation-detail h1')).toHaveText('Automation Beta');
  await expect(page).toHaveURL(/automation=auto-b/);

  await page.locator('#nav-github').click();
  await expect(page.locator('#workspace-github')).toBeVisible();
  await expect(page).toHaveURL(/\?view=github$/);

  // Clicking the already-active nav button should not create a duplicate history entry.
  await page.locator('#nav-github').click();

  // Walk Back through the full stack.
  await page.goBack();
  await expect(page.locator('#workspace-automations')).toBeVisible();
  await expect(page.locator('#automation-detail h1')).toHaveText('Automation Beta');

  await page.goBack();
  await expect(page.locator('#automation-detail h1')).toHaveText('Automation Alpha');

  await page.goBack();
  await expect(page.locator('#workspace-files')).toBeVisible();
  await expect(page.locator('#workspace-file-detail')).toContainText('Inside docs folder.');

  await page.goBack();
  await expect(page.locator('#workspace-file-detail')).toContainText('Choose a file to preview.');
  await expect(page.locator('#file-entries')).toContainText('note.md');

  await page.goBack();
  await expect(page.locator('#file-entries')).toContainText('README.md');

  await page.goBack();
  await expect(page.locator('#workspace-session-area')).toBeVisible();
  await expect(page.locator('#session-heading-title')).toHaveText('Session Two');
  await expect(page.locator('#messages')).toContainText('Reply from Session Two');

  await page.goBack();
  await expect(page.locator('#session-heading-title')).toHaveText('Session One');
  await expect(page.locator('#messages')).toContainText('Reply from Session One');

  await page.goBack();
  await expect(page.locator('#welcome')).toBeVisible();
  await expect(page.locator('#conversation')).toBeHidden();

  // Walk Forward back to Files with file preview and verify reload keeps state.
  await page.goForward();
  await expect(page.locator('#session-heading-title')).toHaveText('Session One');
  await page.goForward();
  await expect(page.locator('#session-heading-title')).toHaveText('Session Two');
  await page.goForward();
  await expect(page.locator('#workspace-files')).toBeVisible();
  await page.goForward();
  await expect(page.locator('#file-entries')).toContainText('note.md');
  await page.goForward();
  await expect(page.locator('#workspace-file-detail')).toContainText('Inside docs folder.');

  await page.reload();
  await expect(page.locator('#workspace-files')).toBeVisible();
  await expect(page.locator('#workspace-file-detail')).toContainText('Inside docs folder.');
});

test('mobile back/forward across browser, chat, side panel, and files',async({page})=>{
  await page.setViewportSize({width:390,height:844});
  await setupFixture(page);
  await page.goto(base+'/');
  await expect(page.locator('#welcome')).toBeVisible();

  await page.locator('#menu').click();
  await page.locator('[data-session-id="one"] .session-select').click();
  await expect(page.locator('#session-heading-title')).toHaveText('Session One');
  await expect(page.locator('body')).not.toHaveClass(/menu-open/);

  // Back from chat on mobile returns to session browser; Forward returns to chat.
  await page.goBack();
  await expect(page.locator('body')).toHaveClass(/menu-open/);
  await page.goForward();
  await expect(page.locator('body')).not.toHaveClass(/menu-open/);
  await expect(page.locator('#session-heading-title')).toHaveText('Session One');

  // Side panel opens as a history step and closes on Back without opening browser.
  await page.locator('#session-more').click();
  await page.locator('#session-diff').click();
  await expect(page.locator('#side-panel')).toBeVisible();
  await page.locator('#side-tab-files').click();
  await page.goBack();
  await expect(page.locator('#side-panel')).toBeHidden();
  await expect(page.locator('body')).not.toHaveClass(/menu-open/);

  // Session home opens browser; navigating to Files and into a file supports Back/Forward.
  await page.locator('#session-home').click();
  await expect(page.locator('body')).toHaveClass(/menu-open/);
  await page.locator('#nav-files').click();
  await expect(page.locator('#workspace-files')).toBeVisible();
  await page.locator('#file-entries .file-entry').filter({hasText:'README.md'}).click();
  await expect(page.locator('#workspace-file-detail')).toContainText('Root Readme');

  await page.goBack();
  await expect(page.locator('#workspace-file-detail')).toContainText('Choose a file to preview.');
  await page.goBack();
  await expect(page.locator('body')).toHaveClass(/menu-open/);
  await page.goForward();
  await expect(page.locator('#workspace-files')).toBeVisible();
});

test('desktop back/forward across markdown file links, automation source, and host terminal',async({page})=>{
  await page.setViewportSize({width:1280,height:900});
  await setupFixture(page);
  await page.routeWebSocket('**/api/hosts/*/terminal/events',ws=>{
    ws.send(JSON.stringify({kind:'snapshot',cols:80,rows:24,alternate:false,data:'ready',history:{start:0,epoch:1,reset:true,rows:[]}}));
  });
  await page.goto(base+'/');

  // File link navigation inside Files view
  await page.locator('#nav-files').click();
  await page.locator('#file-entries .file-entry').filter({hasText:'README.md'}).click();
  await expect(page.locator('#workspace-file-detail')).toContainText('Root Readme');
  await page.locator('#workspace-file-detail a').filter({hasText:'note'}).click();
  await expect(page.locator('#workspace-file-detail')).toContainText('Inside docs folder.');

  await page.goBack();
  await expect(page.locator('#workspace-file-detail')).toContainText('Root Readme');
  await page.goForward();
  await expect(page.locator('#workspace-file-detail')).toContainText('Inside docs folder.');

  // Automation source link from a session -> Automations -> Back to session
  await page.locator('#nav-sessions').click();
  await page.locator('[data-session-id="three"] .session-select').click();
  await expect(page.locator('#automation-source')).toBeVisible();
  await page.locator('#automation-source').click();
  await expect(page.locator('#workspace-automations')).toBeVisible();
  await expect(page.locator('#automation-detail h1')).toHaveText('Automation Beta');
  await page.goBack();
  await expect(page.locator('#workspace-session-area')).toBeVisible();
  await expect(page.locator('#session-heading-title')).toHaveText('Automated Run');

  // Host terminal -> Back to sessions -> Back to host terminal
  await page.locator('#view-hosts').click();
  await page.locator('.tree-heading .group-action[title="Open terminal"]').click();
  await expect(page.locator('#host-terminal-view')).toBeVisible();
  await expect(page).toHaveURL(/view=host-terminal/);
  await page.locator('#host-terminal-back').click();
  await expect(page.locator('#workspace-session-area')).toBeVisible();
  await page.goBack();
  await expect(page.locator('#host-terminal-view')).toBeVisible();
});
