import {test,expect} from '@playwright/test';
import {spawn,execFileSync} from 'node:child_process';
import {once} from 'node:events';
import {mkdir,mkdtemp,writeFile,readFile,rm} from 'node:fs/promises';
import {resolve,join} from 'node:path';

const base='http://127.0.0.1:4533';
test.use({baseURL:base});
let dir,repo,server;
async function api(path,method='GET',body){const response=await fetch(base+path,{method,headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body)});expect(response.ok,await response.clone().text()).toBe(true);return response.json();}
test.beforeAll(async()=>{
  await mkdir('.cache',{recursive:true});dir=await mkdtemp(resolve('.cache/git-settings-ui-'));repo=join(dir,'repo');await mkdir(repo);
  const env=Object.fromEntries(Object.entries(process.env).filter(([key])=>!key.startsWith('GIT_')));
  execFileSync('git',['init','-b','main'],{cwd:repo,env});
  await writeFile(join(repo,'tracked.txt'),'committed\n');execFileSync('git',['add','.'],{cwd:repo,env});
  execFileSync('git',['-c','core.hooksPath=/dev/null','-c','user.name=Test','-c','user.email=test@localhost','commit','-m','fixture'],{cwd:repo,env});
  server=spawn(resolve('target/debug/agentworks'),[],{env:{...process.env,AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4533',AGENTWORKS_ROOTS:dir,AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3')},stdio:['ignore','pipe','pipe']});
  let log='';for(const stream of [server.stdout,server.stderr])stream.on('data',data=>{log+=data;});
  for(let i=0;i<150;i++){if(server.exitCode!==null)throw new Error(log);try{if((await fetch(base+'/api/status')).ok)return;}catch{}await new Promise(ok=>setTimeout(ok,50));}
  throw new Error('Isolated server did not start: '+log);
});
test.afterAll(async()=>{if(server&&server.exitCode===null){const exited=once(server,'exit');server.kill('SIGINT');await exited;}if(dir)await rm(dir,{recursive:true,force:true});});

for(const mobile of [false,true])test(`Git defaults and explicit repository save ${mobile?'mobile':'desktop'}`,async({page})=>{
  const initial=await api('/api/settings');await api('/api/settings','PUT',{...initial,git:{copy:'plain',share:[],runHooks:false}});
  await rm(join(repo,'.agentworks'),{recursive:true,force:true});
  const s=await api('/api/sessions','POST',{provider:'demo',cwd:repo,title:'Git settings test'});
  try{
    const errors=[];page.on('pageerror',error=>errors.push(error.message));
    if(mobile)await page.setViewportSize({width:390,height:844});
    await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),s.id);
    await page.goto('/');await expect(page.locator('#session-state')).toHaveText('Ready');
    if(mobile)await page.locator('#session-more').click();
    await page.locator('#session-workspace').click();
    await expect(page.locator('#workspace-info-dialog')).toBeVisible();
    await expect(page.locator('#workspace-info-fields')).toContainText('no .agentworks/config.toml');
    await expect(page.locator('#workspace-info-actions')).toBeVisible();
    await page.locator('#workspace-repo-config').click();
    await expect(page.locator('#workspace-info-dialog')).toBeHidden();
    await expect(page.locator('#repo-config-dialog')).toBeVisible();
    await expect(page.locator('#repo-config-editor')).toBeVisible();
    await expect(page.locator('#repo-config-status')).toContainText('No .agentworks/config.toml exists yet');
    const text=`version = 1\n[future]\nlabel = "${mobile?'mobile':'desktop'}"\n[git.worktrees]\ncopy = "require-cow"\nlocal_submodules = true\n`;
    await page.locator('#repo-config-text').fill(text);await page.locator('#save-repo-config').click();
    await expect(page.locator('#repo-config-status')).toContainText('Saved');
    await expect(page.locator('#repo-config-effective')).toContainText('require-cow');
    await expect(page.locator('#repo-config-effective')).toContainText('From main checkout');
    expect(await readFile(join(repo,'.agentworks/config.toml'),'utf8')).toBe(text);
    expect((await api('/api/settings')).git.runHooks).toBe(false,'Repository save must not also save global defaults');
    const external=text+'\n# concurrent edit\n';await writeFile(join(repo,'.agentworks/config.toml'),external);
    await page.locator('#repo-config-text').fill(text+'\n# stale edit\n');await page.locator('#save-repo-config').click();
    await expect(page.locator('#repo-config-error')).toContainText('changed');
    expect(await readFile(join(repo,'.agentworks/config.toml'),'utf8')).toBe(external);
    await page.locator('#cancel-repo-config').click();await expect(page.locator('#repo-config-dialog')).toBeHidden();

    if(mobile)await page.locator('#session-home').click();
    await page.locator('#nav-settings').click();await page.locator('#settings-tab-git').click();
    await expect(page.locator('#settings-panel-git')).toBeVisible();
    await expect(page.locator('#git-repo-cwd')).toHaveCount(0);
    await page.locator('#git-copy').selectOption('prefer-cow');await page.locator('#git-run-hooks').check();
    await expect(page.locator('#git-local-submodules')).toBeChecked();await page.locator('#git-local-submodules').uncheck();
    await page.locator('#save-settings').click();await expect(page.locator('#settings-dialog')).toBeHidden();
    expect((await api('/api/settings')).git).toMatchObject({copy:'prefer-cow',runHooks:true,localSubmodules:false});

    await page.locator('#nav-settings').click();await page.locator('#settings-tab-git').click();
    await expect(page.locator('#git-copy')).toHaveValue('prefer-cow');
    await expect(page.locator('#git-local-submodules')).not.toBeChecked();
    await page.locator('#dismiss-settings').click();

    if(mobile){await page.locator('#sessions .session-item').first().click();await page.locator('#session-more').click();}
    await page.locator('#session-workspace').click();
    await expect(page.locator('#workspace-info-fields')).toContainText('.agentworks/config.toml (require-cow');
    await page.locator('#workspace-repo-config').click();
    await expect(page.locator('#repo-config-text')).toHaveValue(external);
    await expect(page.locator('#repo-config-effective')).toContainText('require-cow');
    await expect(page.locator('#repo-config-effective')).toContainText('From main checkout');
    await page.locator('#dismiss-repo-config').click();
    expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);expect(errors).toEqual([]);
  }finally{await api(`/api/sessions/${s.id}`,'DELETE');}
});
