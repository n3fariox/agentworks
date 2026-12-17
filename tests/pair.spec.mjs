import {test,expect} from '@playwright/test';
import {openCreateSections} from './support/create-sections.mjs';
import {createServer} from 'node:http';
import {readFile} from 'node:fs/promises';
import {resolve,extname} from 'node:path';

openCreateSections(test);
const port=Number(process.env.AGENTWORKS_PAIR_UI_PORT||4367),base=`http://127.0.0.1:${port}`;let server;
test.beforeAll(async()=>{
  server=createServer(async(req,res)=>{
    const name=req.url==='/'?'index.html':req.url.slice(1);
    if(!/^[\w.-]+$/.test(name)){res.writeHead(404);res.end();return;}
    try{const data=await readFile(resolve('web',name));res.setHeader('Content-Type',({'.js':'text/javascript','.css':'text/css','.html':'text/html'})[extname(name)]||'text/plain');res.end(data);}
    catch{res.writeHead(404);res.end();}
  });
  await new Promise((ok,fail)=>{server.once('error',fail);server.listen(port,'127.0.0.1',ok);});
});
test.afterAll(async()=>{await new Promise(ok=>server.close(ok));});

const isolated={defaultMode:'newWorktree',requireWorktree:true};
const parentTemplate={id:'parent-1',title:'Auth refactor',provider:'demo',cwd:'/repo/wt-auth',projectId:'a',status:'idle',created:10,hostId:'local',locationId:'root:/repo',worktree:{owned:true,path:'/repo/wt-auth',branch:'agentworks/auth',removed:false}};
const newer={id:'other-1',title:'Newer unrelated session',provider:'demo',cwd:'/repo/other',projectId:'a',status:'idle',created:20,hostId:'local',locationId:'root:/repo'};

async function fixture(page){
  const parent={...parentTemplate};
  const state={pairs:[],sessions:[newer,parent]};
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),parent.id);
  await page.routeWebSocket('**/api/sessions/*/events',()=>{});
  await page.route('**/api/**',async route=>{
    const request=route.request(),path=new URL(request.url()).pathname,method=request.method();
    const body=request.postData()?request.postDataJSON():null;
    const json=data=>route.fulfill({json:data});
    if(path==='/api/status')return json({roots:['/repo'],defaultModels:{demo:'saved-model','codex-rust':'codex-default'},providers:[
      {id:'demo',name:'Demo agent',installed:true},{id:'codex-rust',name:'Codex',installed:true}].map(p=>({...p,authMode:'existing',keyPresent:true}))});
    if(path==='/api/catalog')return json({projects:[{id:'a',name:'Alpha',locationIds:[]}],hosts:[{id:'local',name:'Local',status:'connected'}],locations:[]});
    if(path==='/api/settings')return json({roots:['/repo'],defaultModels:{}});
    if(path==='/api/sessions'&&method==='GET')return json(state.sessions);
    if(path==='/api/automations')return json([]);
    const matchMeta=path.match(/^\/api\/sessions\/([^/]+)$/);
    if(matchMeta&&method==='GET'){
      const found=state.sessions.find(s=>s.id===matchMeta[1])||parent;
      return json({kind:'snapshot',seq:1,session:found,events:[],permissionModes:{options:[]},models:{options:[]},commands:[],approvals:[]});
    }
    if(path.match(/^\/api\/sessions\/[^/]+\/agent-access$/))return json({communicate:true});
    if(path.match(/^\/api\/projects\/[^/]+\/workspace-policy$/))return json(isolated);
    const pairMatch=path.match(/^\/api\/sessions\/([^/]+)\/pair$/);
    if(pairMatch&&method==='POST'){
      state.pairs.push({sessionId:pairMatch[1],body});
      const child={
        id:'pair-child-1',
        title:body.title||'Auth refactor (pair)',
        provider:body.provider,
        cwd:body.cwd||parent.cwd,
        projectId:parent.projectId,
        status:'idle',
        created:30,
        hostId:parent.hostId,
        locationId:parent.locationId,
        pair:{partnerId:pairMatch[1],role:'child'},
      };
      parent.pair={partnerId:child.id,role:'parent'};
      state.sessions=[child,newer,parent];
      return json(child);
    }
    return json({});
  });
  await page.goto(base);
  await expect(page.locator('#header-title')).toHaveText(parent.title);
  return state;
}

for(const mobile of [false,true]){
  test(`pair pre-fills different harness and same directory, pins next to parent, and enables quick switch ${mobile?'mobile':'desktop'}`,async({page})=>{
    if(mobile)await page.setViewportSize({width:390,height:844});
    const errors=[];page.on('pageerror',e=>errors.push(e.message));
    const state=await fixture(page);
    if(mobile)await page.locator('#session-more').click();
    await page.locator('#lifecycle-menu > summary').click();
    await page.locator('#pair-session').click();
    await expect(page.locator('#create-dialog')).toBeVisible();
    await expect(page.locator('#create-heading')).toHaveText('Pair session');
    await expect(page.locator('#create-pair-note')).toBeVisible();
    await expect(page.locator('#session-title')).toHaveValue('Auth refactor (pair)');
    await expect(page.locator('#provider')).toHaveValue('codex-rust');
    await expect(page.locator('#directory')).toHaveValue('/repo/wt-auth');
    await expect(page.locator('#directory')).toBeDisabled();
    await expect(page.locator('#workspace-mode')).toHaveValue('directory');
    await expect(page.locator('#workspace-mode')).toBeDisabled();
    await expect(page.locator('#create-agent-access')).toBeDisabled();
    await expect(page.locator('#create-initial-prompt-label')).toContainText('First message to pair session');
    await expect(page.locator('#create-send-initial-prompt-row')).toBeHidden();
    await page.locator('#pair-reason').fill('Second opinion on auth changes');
    await page.locator('#create-initial-prompt').fill('Inspect token rotation');
    await page.locator('#create-submit').click();
    await expect.poll(()=>state.pairs.length).toBe(1);
    expect(state.pairs[0].body).toMatchObject({provider:'codex-rust',cwd:'/repo/wt-auth',reason:'Second opinion on auth changes',prompt:'Inspect token rotation'});

    // Switched to child; composer stays enabled for human prompts, and quick-switch pill points to parent.
    await expect(page.locator('#header-title')).toHaveText('Auth refactor (pair)');
    await expect(page.locator('#prompt')).toBeEnabled();
    await expect(page.locator('#pair-partner')).toHaveText('⇄ Auth refactor');

    // Sidebar pins pair-child-1 immediately after parent-1 even though other-1 has a newer created timestamp.
    const orderedIds=await page.locator('#sessions .session-item[data-session-id]').evaluateAll(nodes=>nodes.map(n=>n.dataset.sessionId));
    expect(orderedIds).toEqual(['other-1','parent-1','pair-child-1']);
    await expect(page.locator('.session-item[data-session-id="pair-child-1"]')).toHaveClass(/is-pair-child/);

    // Clicking quick-switch switches back to parent, where Pair session… is now disabled.
    await page.locator('#pair-partner').click();
    await expect(page.locator('#header-title')).toHaveText('Auth refactor');
    await expect(page.locator('#pair-partner')).toHaveText('⇄ Auth refactor (pair)');
    if(mobile)await page.locator('#session-more').click();
    await page.locator('#lifecycle-menu > summary').click();
    await expect(page.locator('#pair-session')).toBeDisabled();
    expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
    expect(errors).toEqual([]);
  });
}
