import {test,expect} from '@playwright/test';
import {spawn,execFileSync} from 'node:child_process';
import {mkdtemp,mkdir,writeFile,rm,readFile,symlink} from 'node:fs/promises';
import {resolve,join} from 'node:path';
import {tmpdir} from 'node:os';

const base='http://127.0.0.1:4421';
const gitBin=execFileSync('which',['git'],{encoding:'utf8'}).trim();
const git=(cwd,...args)=>execFileSync(gitBin,['--no-optional-locks','-c','user.name=Diff Fixture','-c','user.email=diff@localhost',...args],{cwd,encoding:'utf8',env:{...process.env,GIT_CONFIG_NOSYSTEM:'1',GIT_CONFIG_GLOBAL:'/dev/null'}}).trim();
let fixture,remoteFixture,repo,linked,nested,initial,head,session,server,exited=false,log='';
async function api(path,body,method){
  const r=await fetch(base+path,{method:method||(body?'POST':'GET'),headers:{Origin:base,'Content-Type':'application/json'},body:body?JSON.stringify(body):undefined});
  expect(r.ok,await r.clone().text()).toBe(true);return r.json();
}
const create=cwd=>api('/api/sessions',{provider:'demo',cwd,title:'Diff fixture'});
const diff=(params={},id=session.id)=>api(`/api/sessions/${id}/diff?${new URLSearchParams(params)}`);

test.beforeAll(async()=>{
  fixture=await mkdtemp(join(tmpdir(),'agentworks-diff-'));remoteFixture=await mkdtemp(join(tmpdir(),'agentworks-remote-diff-'));repo=join(fixture,'main');linked=join(fixture,'linked');nested=join(linked,'nested');
  await mkdir(repo);git(repo,'init','-b','main');
  for(const [name,content] of [['sample.js','const old = 1;\n// keep\n'],['both.txt','initial\n'],['staged.txt','initial\n'],['large.txt','small\n'],['binary.dat',Buffer.from([0,1,2])],['literal[1].txt','old\n'],['literal1.txt','old\n'],['with space.txt','old\n'],['line\nbreak.txt','old\n'],[':(glob)*','old\n']])await writeFile(join(repo,name),content);
  git(repo,'add','.');git(repo,'commit','-m','Initial');initial=git(repo,'rev-parse','HEAD');
  git(repo,'worktree','add','-b','feature',linked);await mkdir(nested);
  await writeFile(join(linked,'branch.txt'),'feature only\n');git(linked,'add','.');git(linked,'commit','-m','Feature');head=git(linked,'rev-parse','HEAD');
  await writeFile(join(repo,'base-only.txt'),'base only\n');git(repo,'add','.');git(repo,'commit','-m','Base advanced');git(repo,'branch','selectable');
  await writeFile(join(linked,'both.txt'),'staged version\n');await writeFile(join(linked,'staged.txt'),'staged only\n');git(linked,'add','both.txt','staged.txt');
  await writeFile(join(linked,'both.txt'),'working version\n');await writeFile(join(linked,'untracked.txt'),'untracked secret\n');
  await writeFile(join(linked,'binary.dat'),Buffer.from([0,3,4]));await writeFile(join(linked,'large.txt'),'long line '.repeat(40000)+'\n');
  await writeFile(join(linked,'literal[1].txt'),'literal change\n');await writeFile(join(linked,'literal1.txt'),'other change\n');
  for(const name of ['with space.txt','line\nbreak.txt',':(glob)*'])await writeFile(join(linked,name),'special '+name+'\n');
  await writeFile(join(linked,'sample.js'),'const next = 42;  \t\n// keep\n');
  // Repo-configured helper scripts must never run, even when attributes request them.
  const helper=join(fixture,'helper');
  await writeFile(helper,`#!/bin/sh\ntouch '${join(fixture,'HELPER_RAN')}'\nexit 1\n`,{mode:0o755});
  git(linked,'config','diff.external',helper);git(linked,'config','diff.unsafe.command',helper);git(linked,'config','diff.unsafe.textconv',helper);
  await writeFile(join(git(linked,'rev-parse','--git-common-dir'),'info/attributes'),'*.txt diff=unsafe\n');
  await mkdir(join(fixture,'bin'));
  const quote=s=>"'"+s.replaceAll("'","'\\''")+"'";
  await writeFile(join(fixture,'bin/git'),`#!/bin/sh\ncase "$PWD" in */slow) for arg in "$@"; do if [ "$arg" = diff ]; then exec sleep 20; fi; done;; esac\nexec ${quote(gitBin)} "$@"\n`,{mode:0o755});
  await mkdir(join(remoteFixture,'home'));
  server=spawn(resolve('target/debug/agentworks'),[],{env:{...process.env,PATH:join(fixture,'bin')+':'+process.env.PATH,
    HOME:join(remoteFixture,'home'),AGENTWORKS_SSH:resolve('scripts/fake-ssh.sh'),
    AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4421',AGENTWORKS_ROOTS:fixture,
    AGENTWORKS_CATALOG_PATH:join(fixture,'catalog.json'),AGENTWORKS_DB_PATH:join(fixture,'sessions.sqlite3'),AGENTWORKS_DEMO_STATE_DIR:join(fixture,'demo'),
    GIT_DIR:join(repo,'.git'),GIT_WORK_TREE:repo},stdio:['ignore','pipe','pipe']});
  server.on('error',e=>{log+=e.message;exited=true;});server.on('exit',()=>exited=true);
  for(const s of [server.stdout,server.stderr])s.on('data',s=>log+=s.toString());
  for(let i=0;i<100;i++){if(exited)throw Error(log);try{if((await fetch(base+'/api/status')).ok)break;}catch{}await new Promise(r=>setTimeout(r,100));}
  session=await create(nested);
});
test.afterAll(async()=>{
  if(server&&!exited){const stopped=new Promise(r=>server.once('exit',r));server.kill('SIGTERM');await stopped;}
  if(remoteFixture)await rm(remoteFixture,{recursive:true,force:true});
  if(fixture)await rm(fixture,{recursive:true,force:true});
});

test('unstaged is index-to-worktree, staged/untracked separate; literal selection and no writes',async()=>{
  const index=join(linked,'.git');const indexPath=git(linked,'rev-parse','--absolute-git-dir')+'/index';
  const before=await readFile(indexPath);const gitFile=await readFile(index);const status=git(linked,'status','--porcelain');
  const d=await diff({file:'both.txt'});
  expect(d.context).toMatchObject({cwd:nested,worktreeRoot:linked,branch:'feature'});
  expect(d.files).toContain('both.txt');expect(d.files).not.toContain('staged.txt');expect(d.files).not.toContain('untracked.txt');
  expect(d.staged.files).toEqual(['both.txt','staged.txt']);expect(d.staged.stats.files['both.txt']).toEqual({added:1,removed:1,binary:false});expect(d.unstaged.stats.files['both.txt']).toEqual({added:1,removed:1,binary:false});expect(d.untracked.files).toEqual(['untracked.txt']);
  expect(d.unstaged.files).toContain('both.txt');
  expect(d.stats).toMatchObject({added:9,removed:8});
  expect(d.stats.files['both.txt']).toEqual({added:1,removed:1,binary:false});
  expect(d.stats.files['binary.dat']).toEqual({added:0,removed:0,binary:true});
  expect(d.stats.files['line\nbreak.txt']).toEqual({added:2,removed:1,binary:false});
  const expected=execFileSync(gitBin,['--no-optional-locks','--literal-pathspecs','diff','--no-color','--no-ext-diff','--no-textconv','--no-renames','--ignore-submodules=all','--patch','--unified=3','--','both.txt'],{cwd:linked,encoding:'utf8'});
  expect(d.patch).toBe(expected);
  expect(d.patch).toContain('-staged version');expect(d.patch).toContain('+working version');expect(d.patch).not.toContain('-initial');
  const staged=await diff({mode:'staged',file:'both.txt'});
  expect(staged.files).toEqual(['both.txt','staged.txt']);
  expect(staged.unstaged.files).toContain('both.txt');expect(staged.unstaged.files).toContain('sample.js');
  expect(staged.patch).toContain('-initial');expect(staged.patch).toContain('+staged version');expect(staged.patch).not.toContain('+working version');
  expect((await diff({mode:'staged',file:'staged.txt'})).patch).toContain('+staged only');
  const combined=await diff({mode:'combined',file:'both.txt'});
  expect(combined.files).toContain('both.txt');expect(combined.files).toContain('staged.txt');expect(combined.files).toContain('sample.js');expect(combined.files).not.toContain('untracked.txt');
  expect(combined.patch).toContain('-initial');expect(combined.patch).toContain('+working version');expect(combined.patch).not.toContain('staged version');
  expect((await diff({mode:'combined',file:'staged.txt'})).patch).toContain('+staged only');
  const literal=await diff({file:'literal[1].txt'});expect(literal.patch).toContain('+literal change');expect(literal.patch).not.toContain('+other change');
  for(const file of ['with space.txt','line\nbreak.txt',':(glob)*']){const special=await diff({file});expect(special.files).toContain(file);expect(special.patch).toContain('+special ');expect(special.patch).not.toContain('+working version');}
  expect((await diff({file:'binary.dat'})).patch).toContain('Binary files');
  const large=await diff({file:'large.txt'});expect(large.patch).toBeNull();expect(large.patchUnavailable).toContain('limit');
  expect(await readFile(join(fixture,'HELPER_RAN')).catch(()=>null)).toBeNull();
  expect(await readFile(indexPath)).toEqual(before);expect(await readFile(index)).toEqual(gitFile);expect(git(linked,'status','--porcelain')).toBe(status);
});

test('branch uses merge base of selectable base; commit/root/merge/detached comparisons',async()=>{
  const d=await diff({mode:'branch',base:'selectable',file:'branch.txt'});
  expect(d.mergeBase).toBe(initial);expect(d.to).toBe(head);expect(d.files).toEqual(['branch.txt']);expect(d.stats).toMatchObject({added:1,removed:0});expect(d.stats.files['branch.txt']).toEqual({added:1,removed:0,binary:false});expect(d.patch).toContain('+feature only');expect(d.bases).toContain('selectable');
  const commit=await diff({mode:'commit',commit:head,file:'branch.txt'});expect(commit.commitTitle).toBe('Feature');expect(commit.commits).toEqual([{id:head,title:'Feature'},{id:initial,title:'Initial'}]);expect(commit.from).toBe(initial);expect(commit.files).toEqual(['branch.txt']);
  const root=await diff({mode:'commit',commit:initial,file:'both.txt'});expect(root.rootCommit).toBe(true);expect(root.stats.added).toBeGreaterThan(0);expect(root.stats.files['binary.dat']).toEqual({added:0,removed:0,binary:true});expect(root.patch).toContain('+initial');
  git(repo,'merge','--no-ff','feature','-m','Merge feature');const merge=git(repo,'rev-parse','HEAD');
  expect((await diff({mode:'commit',commit:merge})).files).toEqual(['branch.txt']);
  git(linked,'checkout','--detach');expect((await diff({mode:'branch',base:'main'})).context.head).toBe('detached');
});

test('recent commit suggestions are capped at ten; manual older revisions keep their title',async()=>{
  const history=join(fixture,'history');await mkdir(history);git(history,'init','-b','main');
  for(let i=0;i<12;i++)git(history,'commit','--allow-empty','-m',`Commit ${i}`);
  const s=await create(history);
  const d=await diff({mode:'commit',commit:'HEAD~11'},s.id);
  expect(d.commits).toHaveLength(10);expect(d.commits[0].title).toBe('Commit 11');expect(d.commits[9].title).toBe('Commit 2');
  expect(d.commitTitle).toBe('Commit 0');expect(d.rootCommit).toBe(true);
});

test('fresh patch identity follows moved refs, and oversized file lists fail explicitly',async()=>{
  const s=await create(repo);const originalBase=git(repo,'rev-parse','selectable');
  const before=await diff({mode:'branch',base:initial},s.id);
  await writeFile(join(repo,'fresh.txt'),'new committed content\n');git(repo,'add','fresh.txt');git(repo,'commit','-m','Move HEAD');
  const current=git(repo,'rev-parse','HEAD');
  const after=await diff({mode:'branch',base:initial,file:'fresh.txt'},s.id);
  expect(after.to).toBe(current);expect(after.to).not.toBe(before.to);expect(after.resolvedBase).toBe(initial);expect(after.patch).toContain('+new committed content');
  git(repo,'branch','-f','selectable',current);
  const moved=await diff({mode:'branch',base:'selectable'},s.id);expect(moved.resolvedBase).toBe(current);expect(moved.mergeBase).toBe(current);expect(moved.files).toEqual([]);git(repo,'branch','-f','selectable',originalBase);
  const many=join(fixture,'many');await mkdir(many);git(many,'init','-b','many');
  await Promise.all(Array.from({length:2001},(_,i)=>writeFile(join(many,`file-${i}`),'file\n')));git(many,'add','.');git(many,'commit','-m','Many files');
  const m=await create(many);const r=await fetch(base+`/api/sessions/${m.id}/diff?mode=commit`);expect(r.status).toBe(400);expect(await r.text()).toContain('2000-file');
  expect(await readFile(join(fixture,'HELPER_RAN')).catch(()=>null)).toBeNull();
});

test('rejects refs/options, unknown selections; non-Git, unborn, current roots and timeout',async()=>{
  for(const params of [{mode:'branch',base:'--output=bad'},{mode:'commit',commit:'HEAD\nmain'},{mode:'commit',commit:'missing'},{mode:'invalid'},{file:'../main/both.txt'}]){
    const r=await fetch(base+`/api/sessions/${session.id}/diff?${new URLSearchParams(params)}`);expect(r.status).toBe(400);
  }
  const plain=join(fixture,'plain');await mkdir(plain);const p=await create(plain);expect((await diff({},p.id)).unavailable).toContain('Git worktree');
  const unborn=join(fixture,'unborn');await mkdir(unborn);git(unborn,'init','-b','new');const u=await create(unborn);expect((await diff({},u.id)).files).toEqual([]);
  await writeFile(join(unborn,'unborn.txt'),'staged\n');git(unborn,'add','unborn.txt');
  await writeFile(join(unborn,'unborn.txt'),'working\n');await writeFile(join(unborn,'extra.txt'),'untracked\n');
  const unbornStaged=await diff({mode:'staged',file:'unborn.txt'},u.id);
  expect(unbornStaged.rootCommit).toBe(true);expect(unbornStaged.files).toEqual(['unborn.txt']);expect(unbornStaged.patch).toContain('+staged');expect(unbornStaged.patch).not.toContain('+working');
  const unbornCombined=await diff({mode:'combined',file:'unborn.txt'},u.id);
  expect(unbornCombined.rootCommit).toBe(true);expect(unbornCombined.files).toEqual(['unborn.txt']);expect(unbornCombined.patch).toContain('+working');expect(unbornCombined.patch).not.toContain('+staged');
  const moved=join(fixture,'moved');await mkdir(moved);const m=await create(moved);await rm(moved,{recursive:true});await symlink('/tmp',moved);
  expect((await fetch(base+`/api/sessions/${m.id}/diff`)).status).toBe(403);
  await api('/api/settings',{roots:[nested],defaultModels:{}},'PUT');expect((await diff()).unavailable).toBeTruthy();await api('/api/settings',{roots:[fixture],defaultModels:{}},'PUT');
  const slow=join(fixture,'slow');await mkdir(slow);git(slow,'init','-b','slow');const s=await create(slow);const started=Date.now();
  const r=await fetch(base+`/api/sessions/${s.id}/diff`);expect(r.status).toBe(408);expect(Date.now()-started).toBeLessThan(12000);
  expect((await fetch(base+'/api/status')).ok).toBe(true);
});

for(const mobile of [false,true])test(`diff browser ${mobile?'mobile':'desktop'}: selection, refs, safe text, draft preserved`,async({page})=>{
  if(mobile)await page.setViewportSize({width:390,height:844});
  const errors=[];page.on('pageerror',e=>errors.push(e.message));let sockets=0;page.on('websocket',ws=>{if(ws.url().includes('/api/sessions/'))sockets++;});
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);await page.goto(base);
  await expect(page.locator('#session-state')).toHaveText('Ready');await page.locator('#prompt-editor .cm-content').fill('Keep diff draft');const before=sockets;
  if(mobile)await page.locator('#session-more').click();
  await page.getByRole('button',{name:'Diff',exact:true}).click();await expect(page.locator('#diff-status')).toContainText('changed file');
  await expect(page.locator('#diff-stats')).toContainText('+11');await expect(page.locator('#diff-stats')).toContainText('-10');
  await expect(page.locator('#diff-files li').filter({has:page.locator('button[data-path="both.txt"]')}).locator('.diff-file-stats')).toHaveText('+1-1');
  await expect(page.locator('#diff-files li').filter({has:page.locator('button[data-path="binary.dat"]')}).locator('.diff-file-stats')).toHaveText('bin');
  await expect(page.locator('#diff-context')).toContainText(nested);await page.locator('#diff-files button').filter({hasText:/^both.txt$/}).click();
  await expect(page.locator('#diff-patch')).toContainText('-staged version');await expect(page.locator('#diff-patch')).toContainText('+working version');
  await page.locator('#diff-context-details summary').click();
  const stagedGroup=page.locator('#diff-other-staged');
  await expect(page.locator('.diff-sidebar #diff-other')).toHaveCount(1);
  await expect(stagedGroup).toHaveAttribute('open','');
  await expect(stagedGroup.locator('button')).toHaveText(['both.txt','staged.txt']);
  await page.locator('#diff-files button[data-path="sample.js"]').click();
  await expect(page.locator('#diff-patch')).toContainText('+const next');
  await expect(stagedGroup).toHaveAttribute('open','');
  await page.locator('#diff-other-untracked summary').click();
  await expect(page.locator('#diff-other-untracked li')).toHaveText(['untracked.txt']);
  const details=await page.locator('.diff-details').boundingBox(),patchArea=await page.locator('.diff-patch-area').boundingBox();
  expect(details.y+details.height).toBeLessThanOrEqual(patchArea.y);
  await expect(page.locator('#diff-staged')).toHaveCount(0);
  await expect(page.locator('#diff-include-unstaged')).toHaveCount(0);
  await stagedGroup.locator('button[data-path="both.txt"]').click();
  await expect(page.locator('#diff-comparison')).toContainText('→ index (staged only)');
  await expect(page.locator('#diff-patch')).toContainText('-initial');
  await expect(page.locator('#diff-patch')).toContainText('+staged version');
  await expect(page.locator('#diff-patch')).not.toContainText('+working version');
  await expect(stagedGroup.locator('button[data-path="both.txt"]')).toHaveAttribute('aria-current','true');
  await expect(page.locator('#diff-files button[data-path="both.txt"]')).toHaveAttribute('aria-current','false');
  await expect(page.locator('#diff-files li').filter({has:page.locator('button[data-path="both.txt"]')}).locator('.diff-file-stats')).toHaveText('+1-1');
  await expect(page.locator('#diff-other-unstaged')).toBeHidden();
  await stagedGroup.locator('button[data-path="staged.txt"]').click();
  await expect(page.locator('#diff-patch')).toContainText('+staged only');
  await expect(page.locator('#diff-stats')).toContainText('+11');await expect(page.locator('#diff-stats')).toContainText('-10');
  await page.locator('#diff-files button[data-path="both.txt"]').click();
  await expect(page.locator('#diff-comparison')).toContainText('Index → current worktree (unstaged only)');
  await expect(page.locator('#diff-patch')).toContainText('-staged version');
  await expect(page.locator('#diff-patch')).toContainText('+working version');
  await expect(stagedGroup.locator('button[data-path="both.txt"]')).toHaveAttribute('aria-current','false');
  await expect(page.locator('#diff-files button[data-path="both.txt"]')).toHaveAttribute('aria-current','true');
  await stagedGroup.locator('summary').click();
  await expect(stagedGroup.locator('button[data-path="both.txt"]')).toBeHidden();
  await stagedGroup.locator('summary').click();
  if(!mobile){await expect(page.locator('#workspace-chat-column')).not.toBeVisible();expect(await page.locator('#side-panel').evaluate(n=>n.clientWidth/n.parentElement.clientWidth)).toBeGreaterThan(.95);}
  await page.locator('#diff-mode').selectOption('branch');await expect(page.locator('#diff-working-controls')).toHaveCount(0);await page.locator('#diff-base-select').selectOption('selectable');
  await expect(page.locator('#diff-comparison')).toContainText(initial);
  await expect(page.locator('#diff-other-staged')).toBeVisible();
  await expect(page.locator('#diff-other-unstaged')).toBeVisible();
  await expect(page.locator('#diff-stats')).toContainText('+1');await expect(page.locator('#diff-stats')).toContainText('-0');
  await expect(page.locator('#diff-files li').filter({has:page.locator('button[data-path="branch.txt"]')}).locator('.diff-file-stats')).toHaveText('+1');
  await page.locator('#diff-files li').filter({has:page.locator('button[data-path="branch.txt"]')}).locator('.diff-file-stats').click();await expect(page.locator('#diff-patch')).toContainText('+feature only');
  await page.locator('#diff-mode').selectOption('commit');
  await expect(page.locator('#diff-commit-title')).toHaveText('Feature');
  await expect(page.locator('#diff-commit-select option')).toHaveCount(3);
  await page.locator('#diff-commit-select').selectOption('');
  await page.locator('#diff-commit').fill('HEAD~1');await page.getByRole('button',{name:'Refresh diff',exact:true}).click();
  await expect(page.locator('#diff-commit-title')).toHaveText('Initial');
  await expect(page.locator('#diff-commit')).toBeVisible();
  await page.locator('#diff-commit-select').selectOption(initial);
  await expect(page.locator('#diff-commit')).toBeHidden();
  await expect(page.locator('#diff-comparison')).toContainText('Empty tree');
  expect(await page.locator('#side-panel').evaluate(n=>{const r=n.getBoundingClientRect();return r.left>=0&&Math.round(r.right)<=innerWidth&&r.height<=innerHeight;})).toBe(true);
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
  await page.keyboard.press('Escape');await expect(page.locator('#side-panel')).not.toBeVisible();await expect(page.locator('#prompt')).toHaveValue('Keep diff draft');expect(sockets).toBe(before);
  await page.route('**/api/sessions/*/diff?**',route=>route.fulfill({json:{context:{cwd:'<img src=x onerror=alert(1)>',status:'non_git'},unavailable:'No Git'}}));
  if(mobile)await page.locator('#session-more').click();
  await page.getByRole('button',{name:'Diff',exact:true}).click();await expect(page.locator('#diff-context')).toContainText('<img src=x onerror=alert(1)>');expect(await page.locator('#diff-context img').count()).toBe(0);
  await page.locator('#side-close').click();await expect(page.locator('#side-panel')).not.toBeVisible();expect(errors).toEqual([]);
});


test('staged-only changes can be selected directly without an inclusion toggle',async({page})=>{
  const repo=join(fixture,'staged-only');await mkdir(repo);git(repo,'init','-b','main');
  await writeFile(join(repo,'only.txt'),'initial\n');git(repo,'add','.');git(repo,'commit','-m','Initial');
  await writeFile(join(repo,'only.txt'),'staged change\n');git(repo,'add','.');
  const stagedSession=await create(repo);
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),stagedSession.id);
  await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  await page.getByRole('button',{name:'Diff',exact:true}).click();
  await expect(page.locator('#diff-status')).toContainText('1 changed file');
  await expect(page.locator('#diff-patch-note')).toContainText('Choose a file');
  await expect(page.locator('#diff-unstaged-note')).toHaveText('None');
  await page.locator('#diff-other-staged button[data-path="only.txt"]').click();
  await expect(page.locator('#diff-patch')).toContainText('+staged change');
  await expect(page.locator('#diff-comparison')).toContainText('→ index (staged only)');
  await page.getByRole('button',{name:'Refresh diff',exact:true}).click();
  await page.locator('#diff-other-staged button[data-path="only.txt"]').click();
  await expect(page.locator('#diff-patch')).toContainText('+staged change');
});

test('diff syntax, add/remove backgrounds, old/new gutters, raw copy and display preference',async({page})=>{
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);await page.goto(base);
  await page.evaluate(()=>{window.copied=null;Object.defineProperty(navigator,'clipboard',{configurable:true,value:{writeText:async text=>{window.copied=text;}}});});
  await expect(page.locator('#session-state')).toHaveText('Ready');
  await page.getByRole('button',{name:'Diff',exact:true}).click();
  await page.locator('#diff-files button').filter({hasText:/^sample.js$/}).click();
  const patch=page.locator('#diff-patch');
  await expect(patch.locator('.diff-add .tok-keyword')).toHaveText('const');
  await expect(patch.locator('.diff-remove .tok-number')).toHaveText('1');
  await expect(patch.locator('.diff-add')).toHaveAttribute('data-line','        1');
  await expect(patch.locator('.diff-remove')).toHaveAttribute('data-line','   1     ');
  const colors=await patch.evaluate(n=>['add','remove'].map(kind=>getComputedStyle(n.querySelector('.diff-'+kind)).backgroundColor));
  expect(colors[0]).not.toBe(colors[1]);expect(colors).not.toContain('rgba(0, 0, 0, 0)');
  const expected=(await diff({file:'sample.js'})).patch;
  expect(await patch.evaluate(n=>n.textContent)).toBe(expected);
  await page.getByRole('button',{name:'Copy js block',exact:true}).click();
  expect(await page.evaluate(()=>window.copied)).toBe(expected);
  await page.evaluate(()=>{navigator.clipboard.writeText=async()=>{throw Error('Unavailable');};document.execCommand=()=>false;});
  await page.getByRole('button',{name:'Copy js block',exact:true}).click();
  await expect(page.getByLabel('Raw js block for copying')).toHaveValue(expected);

  await page.locator('#nav-settings').evaluate(n=>n.click());await page.locator('#settings-tab-display').click();
  await page.getByLabel('Syntax color theme').selectOption('monokai');
  await expect(page.locator('body')).toHaveAttribute('data-code-theme','monokai');
  expect(await patch.locator('.tok-keyword').first().evaluate(n=>getComputedStyle(n).color)).toBe('rgb(249, 38, 114)');
  expect(await patch.locator('.diff-hunk').first().evaluate(n=>parseFloat(getComputedStyle(n).paddingLeft))).toBeLessThan(20);
  await page.getByLabel('Syntax highlighting').selectOption('off');await page.locator('#dismiss-settings').click();
  await expect(patch.locator('[class^=tok-]')).toHaveCount(0);
  await expect(patch.locator('.diff-add')).toHaveCount(1);
  await page.locator('#diff-files button').filter({hasText:/^binary.dat$/}).click();
  await expect(patch).toContainText('Binary files');await expect(patch.locator('.source-line, [class^=tok-]')).toHaveCount(0);
  await page.locator('#diff-files button').filter({hasText:/^large.txt$/}).click();await expect(page.locator('#diff-patch-note')).toContainText('limit');
});

test('changed files are grouped in collapsible folders with exact path selection',async({page})=>{
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);
  await page.route('**/api/sessions/*/diff?**',route=>{
    const file=new URL(route.request().url()).searchParams.get('file');
    return route.fulfill({json:{context:{cwd:nested},mode:'unstaged',bases:[],files:['src/ui/view.js','src/app.js','README.md'],staged:{files:[]},untracked:{files:[]},patch:file?'selected '+file:null}});
  });
  await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  await page.getByRole('button',{name:'Diff',exact:true}).click();
  const folder=page.locator('#diff-files details').filter({has:page.locator(':scope > summary',{hasText:/^src$/})});
  await expect(folder).toHaveAttribute('open','');
  await page.locator('#diff-files summary').getByText('ui',{exact:true}).click();
  await expect(page.locator('#diff-files button[data-path="src/ui/view.js"]')).not.toBeVisible();
  await page.locator('#diff-files summary').getByText('ui',{exact:true}).click();
  await page.locator('#diff-files button[data-path="src/ui/view.js"]').click();
  await expect(page.locator('#diff-patch')).toHaveText('selected src/ui/view.js');
  await expect(page.locator('#diff-files button[data-path="src/ui/view.js"]')).toHaveAttribute('aria-current','true');
});

test('mobile tree compacts folder chains and scrolls wide paths locally',async({page})=>{
  await page.setViewportSize({width:390,height:844});
  const file='src/features/review/components/deeply-nested-directory/VeryLongFileNameForHorizontalScrolling.js';
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);
  await page.route('**/api/sessions/*/diff?**',route=>route.fulfill({json:{context:{cwd:nested},mode:'unstaged',bases:[],files:[file],staged:{files:[]},untracked:{files:[]},patch:null}}));
  await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  await page.locator('#session-more').click();await page.locator('#session-diff').click();
  const tree=page.locator('#diff-files');
  await expect(tree.locator('summary')).toHaveText('src/features/review/components/deeply-nested-directory');
  expect(await tree.locator('details').evaluate(n=>getComputedStyle(n).marginTop)).toBe('0px');
  expect(await tree.evaluate(n=>n.scrollWidth>n.clientWidth)).toBe(true);
  await tree.evaluate(n=>{n.scrollLeft=100;});
  expect(await tree.evaluate(n=>n.scrollLeft)).toBeGreaterThan(0);
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
  await tree.locator('button').click();
  await expect(tree.locator('button')).toHaveAttribute('aria-current','true');
});

test('staged-only changes contribute to total diff stats when unstaged is empty',async({page})=>{
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);
  await page.route('**/api/sessions/*/diff?**',route=>route.fulfill({json:{
    context:{cwd:nested},mode:'unstaged',bases:[],
    files:[],stats:{added:0,removed:0,files:{}},
    unstaged:{files:[],stats:{added:0,removed:0,files:{}}},
    staged:{files:['only-staged.js'],stats:{added:7,removed:3,files:{'only-staged.js':{added:7,removed:3}}}},
    untracked:{files:[]},patch:null,
  }}));
  await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  await page.getByRole('button',{name:'Diff',exact:true}).click();
  await expect(page.locator('#diff-status')).toHaveText('1 changed file(s)');
  await expect(page.locator('#diff-stats')).toContainText('+7');
  await expect(page.locator('#diff-stats')).toContainText('-3');
});

test('desktop diff file sidebar can be resized, persisted, reset, and hidden on narrow viewports',async({page})=>{
  await page.setViewportSize({width:1400,height:900});
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);
  await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  await page.getByRole('button',{name:'Diff',exact:true}).click();
  const sidebar=page.locator('#diff-file-label'),handle=page.locator('#diff-sidebar-resize');
  await expect(handle).toBeVisible();
  const before=(await sidebar.boundingBox()).width,box=await handle.boundingBox();
  await page.mouse.move(box.x+box.width/2,box.y+120);await page.mouse.down();await page.mouse.move(box.x+box.width/2+150,box.y+120,{steps:5});await page.mouse.up();
  const wider=(await sidebar.boundingBox()).width;expect(wider).toBeGreaterThan(before+120);
  await page.reload();await expect(page.locator('#session-state')).toHaveText('Ready');
  await expect(sidebar).toBeVisible();
  expect(Math.abs((await sidebar.boundingBox()).width-wider)).toBeLessThan(2);
  await handle.focus();await page.keyboard.press('ArrowLeft');expect((await sidebar.boundingBox()).width).toBeLessThan(wider);
  await handle.dblclick();expect(Math.abs((await sidebar.boundingBox()).width-before)).toBeLessThan(2);
  await page.setViewportSize({width:900,height:900});
  await expect(handle).toBeHidden();
});

test('long paths keep per-file diff stats non-overlapping and sticky across horizontal scroll',async({page})=>{
  await page.setViewportSize({width:1400,height:900});
  const longUnstaged='src/features/review/components/deeply-nested-directory/VeryLongFileNameForHorizontalScrollingTesting.js';
  const longStaged='src/features/review/components/deeply-nested-directory/AnotherVeryLongStagedPathForHorizontalScrollingTesting.js';
  await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);
  await page.route('**/api/sessions/*/diff?**',route=>route.fulfill({json:{
    context:{cwd:nested},mode:'unstaged',bases:[],
    files:[longUnstaged,'short.js'],
    stats:{added:16,removed:4,files:{[longUnstaged]:{added:15,removed:4},'short.js':{added:1,removed:0}}},
    unstaged:{files:[longUnstaged,'short.js'],stats:{added:16,removed:4,files:{[longUnstaged]:{added:15,removed:4},'short.js':{added:1,removed:0}}}},
    staged:{files:[longStaged,'short-staged.js'],stats:{added:14,removed:3,files:{[longStaged]:{added:12,removed:3},'short-staged.js':{added:2,removed:0}}}},
    untracked:{files:[]},patch:null,
  }}));
  await page.goto(base);await expect(page.locator('#session-state')).toHaveText('Ready');
  await page.getByRole('button',{name:'Diff',exact:true}).click();

  for(const [scrollerSel,path] of [['#diff-files',longUnstaged],['#diff-other-staged',longStaged]]){
    const scroller=page.locator(scrollerSel);
    const btn=scroller.locator(`button[data-path="${path}"]`);
    const row=scroller.locator('.diff-file-row').filter({has:page.locator(`button[data-path="${path}"]`)});
    const stats=row.locator('.diff-file-stats');
    await expect(stats).toBeVisible();
    // Button never shrinks below its text width, so text never overflows behind the badge.
    expect(await btn.evaluate(n=>n.scrollWidth<=n.clientWidth+1)).toBe(true);
    expect(await stats.evaluate(n=>getComputedStyle(n).backgroundColor)).not.toBe('rgba(0, 0, 0, 0)');
    expect(await scroller.evaluate(n=>n.scrollWidth>n.clientWidth)).toBe(true);
    const initialRight=await stats.evaluate(n=>n.getBoundingClientRect().right);
    const scrollerRight=await scroller.evaluate(n=>n.getBoundingClientRect().right);
    expect(Math.abs(initialRight-scrollerRight)).toBeLessThanOrEqual(2);
    await scroller.evaluate(n=>{n.scrollLeft=120;});
    expect(await scroller.evaluate(n=>n.scrollLeft)).toBeGreaterThan(0);
    const midRight=await stats.evaluate(n=>n.getBoundingClientRect().right);
    expect(Math.abs(midRight-scrollerRight)).toBeLessThanOrEqual(2);
    await scroller.evaluate(n=>{n.scrollLeft=n.scrollWidth;});
    const endBoxes=await row.evaluate(r=>({
      btn:r.querySelector('button').getBoundingClientRect(),
      stats:r.querySelector('.diff-file-stats').getBoundingClientRect(),
    }));
    expect(endBoxes.btn.right).toBeLessThanOrEqual(endBoxes.stats.left);
  }
  await page.setViewportSize({width:390,height:844});
  for(const [scrollerSel,path] of [['#diff-files',longUnstaged],['#diff-other-staged',longStaged]]){
    const scroller=page.locator(scrollerSel);
    const row=scroller.locator('.diff-file-row').filter({has:page.locator(`button[data-path="${path}"]`)});
    const stats=row.locator('.diff-file-stats');
    expect(await stats.evaluate(n=>getComputedStyle(n).backgroundColor)).not.toBe('rgba(0, 0, 0, 0)');
    await scroller.evaluate(n=>{n.scrollLeft=n.scrollWidth;});
    const endBoxes=await row.evaluate(r=>({
      btn:r.querySelector('button').getBoundingClientRect(),
      stats:r.querySelector('.diff-file-stats').getBoundingClientRect(),
    }));
    expect(endBoxes.btn.right).toBeLessThanOrEqual(endBoxes.stats.left);
  }
});

test('remote session diff routes through the worker and renders in the UI',async({page})=>{
  const remoteRepo=join(remoteFixture,'repo');
  await mkdir(remoteRepo);
  git(remoteRepo,'init','-b','main');
  await writeFile(join(remoteRepo,'remote.js'),'const old = 1;\n');
  git(remoteRepo,'add','remote.js');
  git(remoteRepo,'commit','-m','Remote initial');
  await writeFile(join(remoteRepo,'remote.js'),'const next = 2;\n');

  const host=await api('/api/hosts',{name:'Remote box',destination:'dev@remote-diff',command:resolve('target/debug/agentworks')});
  try{
    let connected;
    for(let i=0;i<150;i++){
      const catalog=await api('/api/catalog');
      connected=catalog.hosts.find(h=>h.id===host.id);
      if(connected?.status==='connected')break;
      await new Promise(r=>setTimeout(r,100));
    }
    expect(connected?.status).toBe('connected');
    expect(connected?.worker?.gitDiff).toBe(true);
    await api(`/api/hosts/${host.id}/roots`,{roots:[remoteFixture]},'PUT');
    const remoteSession=await api('/api/sessions',{provider:'demo',cwd:remoteRepo,hostId:host.id,title:'Remote diff'});
    try{
      await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),remoteSession.id);
      await page.goto(base);
      await expect(page.locator('#session-heading-title')).toHaveText('Remote diff');
      await page.getByRole('button',{name:'Diff',exact:true}).click();
      await expect(page.locator('#diff-status')).toContainText('1 changed file');
      await expect(page.locator('#diff-stats')).toContainText('+1');
      await expect(page.locator('#diff-stats')).toContainText('-1');
      await expect(page.locator('#diff-context')).toContainText(remoteRepo);
      await page.locator('#diff-files button[data-path="remote.js"]').click();
      await expect(page.locator('#diff-patch')).toContainText('-const old = 1;');
      await expect(page.locator('#diff-patch')).toContainText('+const next = 2;');
    }finally{
      await fetch(base+`/api/sessions/${remoteSession.id}`,{method:'DELETE',headers:{Origin:base}});
    }
  }finally{
    await fetch(base+`/api/hosts/${host.id}`,{method:'DELETE',headers:{Origin:base}});
  }
});
