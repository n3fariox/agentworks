import {serverReady} from './support/cleanup.mjs';
import {test,expect} from '@playwright/test';
import {spawn} from 'node:child_process';
import {mkdtemp,mkdir,rm} from 'node:fs/promises';
import {resolve,join} from 'node:path';

const base='http://127.0.0.1:4496';
test.use({baseURL:base});
let fixture,server,exited,log='';

async function api(path,body,method,status=200){
  const r=await fetch(base+path,{method:method||(body?'POST':'GET'),headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body)});
  expect(r.status,await r.clone().text()).toBe(status);
  return r.json().catch(()=>null);
}

test.beforeAll(async()=>{
  await mkdir('.cache',{recursive:true});
  fixture=await mkdtemp(resolve('.cache/routing-ui-'));
  server=spawn(resolve('target/debug/agentworks'),[],{
    env:{...process.env,AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4496',AGENTWORKS_ROOTS:fixture,AGENTWORKS_CATALOG_PATH:join(fixture,'catalog.json'),AGENTWORKS_DB_PATH:join(fixture,'sessions.sqlite3'),AGENTWORKS_DEMO_STATE_DIR:join(fixture,'demo')},
    stdio:['ignore','pipe','pipe'],
  });
  server.on('error',e=>{log+=e.message;exited=true;});
  server.on('exit',()=>exited=true);
  for(const stream of [server.stdout,server.stderr])stream.on('data',s=>log+=s);
  for(let i=0;i<100;i++){if(exited)throw Error(log);if(await serverReady(server,base))return;await new Promise(r=>setTimeout(r,100));}
  throw Error('Server readiness timed out: '+log);
});

test.afterAll(async()=>{
  if(server&&!exited){const stopped=new Promise(r=>server.once('exit',r));server.kill('SIGTERM');await stopped;}
  if(fixture)await rm(fixture,{recursive:true,force:true});
});

test('global and project session router settings drive new session dialog',async({page})=>{
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  await page.goto('/');

  // Configure global session router via Settings -> Session router.
  await page.locator('#nav-settings').click();
  await page.locator('#settings-tab-routing').click();
  await page.locator('#routing-mode').selectOption('default');
  await page.locator('#routing-approach').selectOption('decision_model');
  await expect(page.locator('#routing-round-robin-settings')).toBeVisible();
  await expect(page.locator('#routing-decision-settings')).toBeVisible();
  await page.locator('#routing-approach').selectOption('quota_round_robin');
  await expect(page.locator('#routing-round-robin-settings')).toBeVisible();
  await expect(page.locator('#routing-decision-settings')).toBeHidden();
  await page.locator('#add-routing-candidate').click();
  const row=page.locator('.routing-candidate-row').first();
  await row.locator('select').first().selectOption('demo');
  await row.locator('input[placeholder="Default model"]').fill('demo/quick');
  const tierSelect=row.locator('select[aria-label="Model tier"]');
  await expect(tierSelect.locator('option[value=""]')).toHaveText('Auto (fast)');
  await tierSelect.selectOption('balanced');
  await row.locator('.routing-enabled').click();
  await page.locator('#save-settings').click();
  await expect(page.locator('#settings-dialog')).toBeHidden();
  const savedSettings=await api('/api/settings');
  expect(savedSettings.sessionRouting.candidates[0].tier).toBe('balanced');
  expect(savedSettings.sessionRouting.candidates[0].enabled).toBe(false);
  // Re-enable it so the routed session below can still use it.
  await api('/api/settings',{...savedSettings,sessionRouting:{...savedSettings.sessionRouting,candidates:[{...savedSettings.sessionRouting.candidates[0],enabled:true}]}},'PUT');

  // New session defaults to Auto · routed and submits initial prompt.
  await page.locator('#welcome-new').click();
  await expect(page.locator('#provider')).toHaveValue('auto');
  await expect(page.locator('#provider')).toBeEnabled();
  await expect(page.locator('#create-model')).toBeDisabled();
  // Without project folders the working directory is chosen explicitly.
  await page.locator('#directory').fill(fixture);
  await page.locator('#session-title').fill('UI Routed Session');
  await page.locator('#create-initial-prompt').fill('Hello routed UI');
  await page.locator('#create-submit').click();
  await expect(page.locator('#create-dialog')).toBeHidden();

  await expect(page.locator('#messages')).toContainText('Hello routed UI');
  const [created]=await api('/api/sessions');
  expect(created.routing.mode).toBe('default');
  expect(created.routing.provider).toBe('demo');
  expect(created.routing.model).toBe('demo/quick');

  // Create a project with Always routed and verify provider picker locks to Auto.
  await page.locator('#new-project').click();
  await page.locator('#project-name').fill('Always Project');
  await page.locator('#project-routing-mode').selectOption('always');
  await page.locator('#save-project').click();
  await expect(page.locator('#project-dialog')).toBeHidden();

  await page.locator('#new-session').click();
  await page.locator('#create-place').click();
  await page.locator('#create-place').fill('Always Project');
  await page.locator('#create-place').press('Enter');
  await expect(page.locator('#provider')).toHaveValue('auto');
  await expect(page.locator('#provider')).toBeDisabled();
  await page.locator('#dismiss-create').click();

  expect(errors).toEqual([]);
});

test('router candidates fit a phone and suggest the cached model list',async({page})=>{
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  // Discovery fills the per-harness cache that every model picker reads.
  const discovered=await api('/api/models',{provider:'demo',cwd:fixture});
  const ids=discovered.options.map(o=>o.value);
  expect(ids).toContain('demo/quick');
  const cached=(await api('/api/models')).entries.find(e=>e.provider==='demo'&&e.hostId==='local');
  expect(cached.options.map(o=>o.value)).toEqual(ids);

  await page.setViewportSize({width:390,height:844});
  await page.goto('/');
  await page.locator('#nav-settings').click();
  await page.locator('#settings-tab-routing').click();
  await page.locator('#add-routing-candidate').click();
  const row=page.locator('.routing-candidate-row').last();
  await row.locator('.routing-provider').selectOption('demo');
  const model=row.locator('.routing-model');
  const list=await model.getAttribute('list');
  await expect(page.locator(`#${list} option`)).toHaveCount(ids.length);
  await model.fill('demo/typo');
  await expect(model).toHaveClass(/is-unknown/);
  await model.fill('demo/quick');
  await expect(model).not.toHaveClass(/is-unknown/);
  // Every control stays inside the settings pane at phone width.
  const pane=await page.locator('#settings-panel-routing').boundingBox();
  for(const control of await row.locator('select:visible,input:visible,button:visible').all()){
    const box=await control.boundingBox();
    expect(box.x).toBeGreaterThanOrEqual(pane.x-1);
    expect(box.x+box.width).toBeLessThanOrEqual(pane.x+pane.width+1);
  }
  expect(await page.locator('#settings-panel-routing').evaluate(e=>e.scrollWidth<=e.clientWidth)).toBe(true);
  // The power switch disables the candidate without removing it; the trash button removes it.
  const enabled=row.getByRole('switch',{name:'Route to Demo agent'});
  await expect(enabled).toHaveAttribute('aria-checked','true');
  await enabled.click();await expect(enabled).toHaveAttribute('aria-checked','false');
  const rows=await page.locator('.routing-candidate-row').count();
  await page.getByRole('button',{name:'Remove Demo agent candidate'}).last().click();
  await expect(page.locator('.routing-candidate-row')).toHaveCount(rows-1);
  await page.locator('#dismiss-settings').click();

  // The new-session picker offers the cached list without loading models.
  await page.setViewportSize({width:1280,height:900});
  await page.locator('#welcome-new').click();
  await page.locator('#provider').selectOption('demo');
  await expect(page.locator('#create-model option[value="demo/quick"]')).toHaveCount(1);
  await expect(page.locator('#model-note')).toContainText('Load models to refresh');
  await page.locator('#dismiss-create').click();
  expect(errors).toEqual([]);
});

test('router candidates offer only harnesses shown in new sessions',async({page})=>{
  const errors=[];page.on('pageerror',e=>errors.push(e.message));
  await page.goto('/');
  await page.locator('#nav-settings').click();
  await page.locator('#settings-tab-models').click();
  await page.locator('[data-visible="demo"]').click();
  await page.locator('#settings-tab-routing').click();
  await page.locator('#add-routing-candidate').click();
  const added=page.locator('.routing-candidate-row').last().locator('.routing-provider');
  await expect(added.locator('option[value="demo"]')).toHaveCount(0);
  // Switching it back on offers it again without reopening settings.
  await page.locator('#settings-tab-models').click();
  await page.locator('[data-visible="demo"]').click();
  await page.locator('#settings-tab-routing').click();
  await expect(added.locator('option[value="demo"]')).toHaveCount(1);
  await page.locator('#dismiss-settings').click();
  expect(errors).toEqual([]);
});
