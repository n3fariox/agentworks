import {test,expect} from '@playwright/test';
import {spawn,execFileSync} from 'node:child_process';
import {mkdtemp,mkdir,rm} from 'node:fs/promises';
import {resolve,join} from 'node:path';
import {serverReady,stopChild} from './support/cleanup.mjs';
import {ACTION_TEMPLATE} from '../web/parser-scripts.js';
const base='http://127.0.0.1:4477';
let fixture,server,project,hash,log='';
const requestIds=new Map();
const requestId=name=>{if(!requestIds.has(name))requestIds.set(name,Date.now()+':'+name);return requestIds.get(name);};
async function api(path,body,method=body?'POST':'GET'){
  const response=await fetch(base+path,{method,headers:{Origin:base,'Content-Type':'application/json'},body:body?JSON.stringify(body):undefined});
  expect(response.ok,await response.clone().text()).toBe(true);return response.json();
}
const invoke=(name,settings={},extra={})=>api('/api/scripts/workflows.star/actions/draft/run',{requestId:requestId(name),hash,settings,projectId:project.id,...extra});
test.beforeAll(async()=>{
  await mkdir('.cache',{recursive:true});fixture=await mkdtemp(resolve('.cache/custom-actions-'));
  execFileSync('git',['init','-q',fixture]);
  execFileSync('git',['-C',fixture,'-c','user.name=Fixture','-c','user.email=fixture@localhost','commit','--allow-empty','-qm','Initial']);
  execFileSync('git',['-C',fixture,'remote','add','origin','https://github.com/team/repo.git']);
  server=spawn(resolve(process.env.AGENTWORKS_TEST_BIN||'target/debug/agentworks'),[],{env:{...process.env,
    AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4477',AGENTWORKS_ROOTS:fixture,
    AGENTWORKS_CATALOG_PATH:join(fixture,'catalog.json'),AGENTWORKS_DB_PATH:join(fixture,'sessions.sqlite3'),AGENTWORKS_DEMO_STATE_DIR:join(fixture,'demo')},stdio:['ignore','pipe','pipe']});
  server.on('error',e=>log+=e.message);for(const stream of [server.stdout,server.stderr])stream.on('data',s=>log+=s.toString());
  await expect.poll(()=>serverReady(server,base),{timeout:20000}).toBe(true);
  project=await api('/api/projects',{name:'Workflow project'});
  // The shipped editor starter must install with a typed handler and form.
  await api('/api/scripts/starter.star',{source:ACTION_TEMPLATE},'PUT');
  await api('/api/scripts/starter.star/enabled',{enabled:false},'PUT');
  const source=`load("@agentworks//action.star", "ActionContext")
def draft(ctx: ActionContext) -> None:
    session = ctx.create_session({"cwd": ${JSON.stringify(fixture)}, "provider": "demo", "projectId": ctx.settings["project"], "title": ctx.settings["title"]})
    if ctx.settings["start"]:
        ctx.queue_input(session, "Inspect the changes")
def review(ctx: ActionContext) -> None:
    if ctx.pr == None:
        return
    session = ctx.create_session({"cwd": ${JSON.stringify(fixture)}, "provider": "demo", "projectId": ctx.settings["project"], "title": "Review #" + str(ctx.pr["number"])})
    ctx.attach_pr(session, ctx.pr)
def fail_after_create(ctx: ActionContext) -> None:
    session = ctx.create_session({"cwd": ${JSON.stringify(fixture)}, "provider": "demo", "title": "Partial"})
    ctx.attach_pr(session, {"host": "github.com", "owner": "other", "repo": "wrong", "number": 17})
agent.register_action(draft, name = "draft", label = "Draft work", hotkey = "Mod+Shift+Y", settings = {"project": {"type": "project", "label": "Project", "default": "${project.id}", "required": True}, "title": {"type": "text", "label": "Title", "default": "Workflow draft", "required": True}, "start": {"type": "boolean", "label": "Start now", "default": False}})
agent.register_action(review, name = "review", label = "Review selected PR", context = "pr", hotkey = "Mod+Shift+R", settings = {"project": {"type": "project", "label": "Project", "default": "${project.id}", "required": True}})
agent.register_action(fail_after_create, name = "partial", label = "Partial failure")`;
  const saved=await api('/api/scripts/workflows.star',{source},'PUT');hash=saved.scripts.find(s=>s.name==='workflows.star').hash;
});
test.afterAll(async()=>{await stopChild(server);if(fixture)await rm(fixture,{recursive:true,force:true});});

test('palette and hotkey open an action form whose values reach its function',async({page})=>{
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  await page.goto(base);await page.locator('#palette-open').click();await page.locator('#palette-input').fill('Draft work');await page.locator('#palette-input').press('Enter');
  await expect(page.locator('#action-dialog')).toBeVisible();await expect(page.locator('#create-dialog')).toBeHidden();
  await expect(page.getByRole('combobox',{name:'Project',exact:true})).toHaveValue(project.id);
  await page.keyboard.press('Escape');await page.locator('#new-session').focus();await page.keyboard.press('Control+Shift+Y');
  await expect(page.locator('#action-dialog')).toBeVisible();await page.locator('#action-field-title').fill('Custom form title');
  const ids=[];
  await page.route('**/api/scripts/workflows.star/actions/draft/run',route=>{
    const body=route.request().postDataJSON();ids.push(body.requestId);
    if(ids.length===1)body.requestId=(Date.now()-8*24*60*60*1000)+':expired-browser';
    return route.continue({postData:JSON.stringify(body)});
  });
  await page.getByRole('button',{name:'Run action',exact:true}).click();
  await expect(page.locator('#action-dialog')).toContainText('recovery window expired');
  expect((await api('/api/sessions')).some(s=>s.title==='Custom form title')).toBe(false);
  await page.getByRole('button',{name:'Run again',exact:true}).click();await expect(page.locator('#action-dialog')).toBeHidden();
  expect(ids).toHaveLength(2);expect(ids[1]).not.toBe(ids[0]);
  const created=(await api('/api/sessions')).find(s=>s.title==='Custom form title');expect(created.projectId).toBe(project.id);
  expect(errors).toEqual([]);
});

test('PR handler creates a session and explicitly attaches its selected GitHub PR',async({page})=>{
  const item={repository:{host:'github.com',owner:'team',name:'repo'},pr:{number:17,title:'Fix a bug',headSha:'a'.repeat(40),headBranch:'fix',state:'OPEN',author:'me',url:'https://github.com/team/repo/pull/17'},authored:true,reviewRequested:false,pendingReviews:{complete:true,accounts:[],stale:false},badge:{label:'PR#17',tone:'info',tooltip:'PR'}};
  await page.route('**/api/github/pulls',route=>route.fulfill({json:{hosts:[{host:'github.com',accounts:['me'],intervalMs:300000,nextPollAt:Date.now()+300000,messages:[],rows:[item]}]}}));
  await page.goto(base+'/?view=github');const row=page.locator('.github-browser-row');
  await row.getByRole('combobox',{name:'Workflow for PR #17'}).selectOption({label:'Review selected PR'});
  await expect(page.locator('#action-dialog')).toContainText('PR #17: Fix a bug');
  await page.keyboard.press('Escape');await row.focus();await page.keyboard.press('Control+Shift+R');
  await page.getByRole('button',{name:'Run action',exact:true}).click();await expect(page.locator('#action-dialog')).toBeHidden();
  const created=(await api('/api/sessions')).find(s=>s.title==='Review #17');expect(created.projectId).toBe(project.id);
  const catalog=JSON.parse(await (await import('node:fs/promises')).readFile(join(fixture,'catalog.json'),'utf8'));
  expect(catalog.github.links[created.id]).toEqual([{host:'github.com',owner:'team',repo:'repo',kind:'pullRequest',number:17}]);
});

test('invocations deduplicate completed and partial effects and validate form values server-side',async()=>{
  const concurrent=await Promise.all([invoke('concurrent',{project:project.id,title:'Concurrent',start:false}),invoke('concurrent',{project:project.id,title:'Concurrent',start:false})]);
  expect(concurrent.every(r=>['succeeded','interrupted'].includes(r.status))).toBe(true);
  expect((await api('/api/sessions')).filter(s=>s.title==='Concurrent')).toHaveLength(1);
  const expired=await api('/api/scripts/workflows.star/actions/draft/run',{requestId:(Date.now()-8*24*60*60*1000)+':expired',hash,settings:{project:project.id,title:'Must not run',start:false}});
  expect(expired.status).toBe('expired');expect((await api('/api/sessions')).some(s=>s.title==='Must not run')).toBe(false);
  const settings={project:project.id,title:'Deduplicated',start:true};
  const first=await invoke('dedupe',settings);expect(first.status).toBe('succeeded');expect(JSON.stringify(first)).not.toContain('Inspect the changes');expect(first.operations.map(o=>o.kind)).toEqual(['create_session','queue_input']);
  expect(await invoke('dedupe',settings)).toEqual(first);
  const partialBody={requestId:requestId('partial'),hash,settings:{}};
  const partial=await api('/api/scripts/workflows.star/actions/partial/run',partialBody);expect(partial.status).toBe('failed');expect(partial.operations).toHaveLength(1);
  expect(await api('/api/scripts/workflows.star/actions/partial/run',partialBody)).toEqual(partial);
  expect((await api('/api/sessions')).filter(s=>s.title==='Deduplicated')).toHaveLength(1);
  expect((await api('/api/sessions')).filter(s=>s.title==='Partial')).toHaveLength(1);
  const invalid=await fetch(base+'/api/scripts/workflows.star/actions/draft/run',{method:'POST',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify({requestId:requestId('invalid'),hash,settings:{project:project.id,start:'false'}})});expect(invalid.status).toBe(400);
});

test('disabled scripts contribute no actions and cannot be invoked',async({page})=>{
  await api('/api/scripts/workflows.star/enabled',{enabled:false},'PUT');
  try{
    const disabled=await fetch(base+'/api/scripts/workflows.star/actions/draft/run',{method:'POST',headers:{Origin:base,'Content-Type':'application/json'},body:JSON.stringify({requestId:requestId('disabled'),hash,settings:{}})});expect(disabled.status).toBe(404);
    await page.goto(base);await page.locator('#palette-open').click();await page.locator('#palette-input').fill('Draft work');await expect(page.locator('#palette-list')).not.toContainText('Draft work');
    await page.keyboard.press('Escape');await page.locator('#new-session').focus();await page.keyboard.press('Control+Shift+Y');await expect(page.locator('#action-dialog')).toBeHidden();
  }finally{await api('/api/scripts/workflows.star/enabled',{enabled:true},'PUT');}
});
