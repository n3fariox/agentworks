import {test,expect} from '@playwright/test';
import {spawn} from 'node:child_process';
import {mkdtemp,mkdir,writeFile,readFile,rm,symlink} from 'node:fs/promises';
import {resolve,join} from 'node:path';
const base='http://127.0.0.1:4503';
test.use({baseURL:base,launchOptions:{args:['--disable-features=LocalNetworkAccessChecks,LocalNetworkAccessChecksWebSockets']}});
let fixture,server,log='',exited=false,session;
async function api(path,body,method='POST'){
 const response=await fetch(base+path,{method,headers:{'Content-Type':'application/json',Origin:base},body:body?JSON.stringify(body):undefined});
 expect(response.ok,await response.clone().text()).toBe(true);return response.json();
}
async function send(page,text){
 await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);
 await page.goto('/');await expect(page.locator('#session-state')).toHaveText('Ready');
 await page.locator('#prompt-editor .cm-content').fill(text);await page.locator('#send').click();
 await expect(page.locator('.message.assistant .markdown')).toBeVisible();
}
test.beforeAll(async()=>{
  await mkdir('.cache',{recursive:true});fixture=await mkdtemp(resolve('.cache/chat-references-'));
  await writeFile(join(fixture,'sample.rs'),'pub fn sample() -> u8 {\n    42 // answer\n}\n');
  await writeFile(join(fixture,'notes.md'),'# Notes\n\n```python\ndef f():\n    return "x"\n```\n');
  await mkdir(join(fixture,'docs/deep'),{recursive:true});
  await writeFile(join(fixture,'docs/deep/file with spaces.md'),'# Nested preview\n');
  await writeFile(join(fixture,'file with spaces.rs'),Array.from({length:90},(_,i)=>`// line ${i+1}`).join('\n'));
  await symlink('/etc/passwd',join(fixture,'escape.txt'));
  server=spawn(process.env.AGENTWORKS_TEST_BINARY||resolve('target/debug/agentworks'),[],{env:{...process.env,
    AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4503',AGENTWORKS_ROOTS:fixture,
    AGENTWORKS_CATALOG_PATH:join(fixture,'catalog.json'),AGENTWORKS_DB_PATH:join(fixture,'sessions.sqlite3'),AGENTWORKS_DEMO_STATE_DIR:join(fixture,'demo')},stdio:['ignore','pipe','pipe']});
  server.on('error',e=>{log+=e.message;exited=true;});server.on('exit',()=>exited=true);
  for(const stream of [server.stdout,server.stderr])stream.on('data',s=>{log+=s.toString();});
  for(let i=0;i<100;i++){
    if(exited)throw new Error(log);
    try{if((await fetch(base+'/api/status')).ok)break;}catch{}
    await new Promise(r=>setTimeout(r,100));
    if(i===99)throw new Error('Isolated server readiness timed out: '+log);
  }
});
test.beforeEach(async({page})=>{
 // Exercise this checkout's frontend against the reusable test server binary.
 await page.route(base+'/**',async route=>{
  const path=new URL(route.request().url()).pathname;
  if(path.startsWith('/api/')||path.includes('..'))return route.continue();
  const name=path==='/'?'index.html':path.slice(1);
  try{
   const body=await readFile(resolve('web',name));
   await route.fulfill({body,contentType:name.endsWith('.css')?'text/css':name.endsWith('.js')?'text/javascript':name.endsWith('.html')?'text/html':'application/octet-stream'});
  }catch{await route.continue();}
 });
 session=await api('/api/sessions',{provider:'demo',cwd:fixture,title:'Display preferences test'});});
test.afterEach(async()=>{if(session)await api(`/api/sessions/${session.id}`,undefined,'DELETE');});
test.afterAll(async()=>{
  if(server&&!exited){const stopped=new Promise(r=>server.once('exit',r));server.kill('SIGTERM');await stopped;}
  if(fixture)await rm(fixture,{recursive:true,force:true});
});

for(const mobile of [false,true])test(`Files fills the conversation area and preview breadcrumbs navigate folders (${mobile?'phone':'desktop'})`,async({page})=>{
 await page.setViewportSize(mobile?{width:390,height:844}:{width:1440,height:1000});
 await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);await page.goto('/');
 await expect(page.locator('#session-state')).toHaveText('Ready');await page.locator('#prompt-editor .cm-content').fill('Keep my draft');
 if(mobile)await page.locator('#session-more').click();await page.locator('#session-files').click();
 const panel=page.locator('#side-panel'),preview=page.locator('#workspace-preview');
 await expect(panel).toBeVisible();await expect(page.locator('#workspace-chat-column')).toBeHidden();
 expect(await panel.evaluate(n=>n.clientWidth/n.parentElement.clientWidth)).toBeGreaterThan(.95);
 await expect(page.locator('#side-panel-resize')).toBeHidden();
 const entry=name=>page.locator('#side-file-entries .file-entry').filter({hasText:name});
 await entry('docs').click();await entry('deep').click();await entry('file with spaces.md').click();
 await expect(preview).toContainText('Nested preview');
 const crumbs=preview.getByRole('navigation',{name:'File path'});
 await expect(crumbs.locator('[aria-current="page"]')).toHaveText('file with spaces.md');
 await expect(crumbs.getByRole('button')).toHaveText(['Root','docs','deep']);
 await page.locator('#side-tab-diff').click();await page.locator('#side-tab-files').click();
 await crumbs.getByRole('button',{name:'deep',exact:true}).click();await expect(preview).toBeHidden();await expect(entry('file with spaces.md')).toBeVisible();
 await entry('file with spaces.md').click();await crumbs.getByRole('button',{name:'docs',exact:true}).click();
 await expect(preview).toBeHidden();await expect(entry('deep')).toBeVisible();
 await entry('deep').click();await entry('file with spaces.md').click();await crumbs.getByRole('button',{name:'Root',exact:true}).click();
 await expect(preview).toBeHidden();await expect(entry('docs')).toBeVisible();
 expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
 await page.locator('#side-close').click();await expect(page.locator('#prompt-editor .cm-content')).toBeVisible();await expect(page.locator('#prompt')).toHaveValue('Keep my draft');
});

test('file references: absolute, encoded and spaced paths, line navigation, external links and root enforcement',async({page,context})=>{
 const spaced=join(fixture,'file with spaces.rs');
 await send(page,`[absolute](<${spaced}:42>) [encoded](${encodeURI(spaced)}:70) [relative](sample.rs:2) [file](file://${encodeURI(spaced)}:12) [outside](/etc/passwd:2) [escape](escape.txt:1) [external](https://example.com/a:42?q=x#part)`);
 const chat=page.locator('.message.assistant');
 for(const [label,line,path] of [['absolute',42,spaced],['encoded',70,spaced],['relative',2,'sample.rs'],['file',12,spaced]]){
  await chat.getByRole('link',{name:label,exact:true}).click();
  await expect(page.locator('#workspace-preview .workspace-preview-header strong')).toHaveText(path.split('/').at(-1));
  const target=page.locator('#workspace-preview .referenced-line');
  await expect(target).toHaveAttribute('data-line',String(line));await expect(target).toBeInViewport();
  await expect(target).toContainText(line===2?'42 // answer':`// line ${line}`);
  if(line===2){
   await expect(page.locator('#workspace-preview .tok-keyword').first()).toHaveText('pub');
   expect(await page.locator('#workspace-preview pre code').textContent()).toBe('pub fn sample() -> u8 {\n    42 // answer\n}\n');
   expect(await page.locator('#workspace-preview .code-block').evaluate(n=>n.codeState.raw)).toBe('pub fn sample() -> u8 {\n    42 // answer\n}\n');
  }
  await page.locator('#side-close').click();
 }
 for(const label of ['outside','escape']){
  await chat.getByRole('link',{name:label,exact:true}).click();
  await expect(page.locator('#workspace-preview')).toContainText('outside allowed workspace roots');
  await expect(page.locator('#workspace-preview')).not.toContainText('root:x:');
  await page.locator('#side-close').click();
 }
 const external=chat.getByRole('link',{name:'external',exact:true});
 await expect(external).toHaveAttribute('href','https://example.com/a:42?q=x#part');await expect(external).toHaveAttribute('target','_blank');
 await context.route('https://example.com/**',route=>route.fulfill({body:'External destination'}));
 const opened=page.waitForEvent('popup');await external.click();const popup=await opened;await popup.waitForLoadState();expect(popup.url()).toBe('https://example.com/a:42?q=x#part');await popup.close();
 const response=await page.request.get(`/api/sessions/${session.id}/file?path=${encodeURIComponent('../'.repeat(15)+'etc/passwd')}`);expect(response.status()).toBe(403);
});

for(const format of ['png','svg'])for(const view of ['files','side','phone-side'])test(`file browser ${format} images open the shared zoom viewer (${view})`,async({page})=>{
 const mobile=view==='phone-side';
 await page.setViewportSize(mobile?{width:390,height:844}:{width:1100,height:800});
 const png=await page.evaluate(()=>{const c=document.createElement('canvas');c.width=2000;c.height=1400;return c.toDataURL('image/png').split(',')[1];});
 const name=`browser image.${format}`;
 await writeFile(join(fixture,name),format==='svg'?'<svg xmlns="http://www.w3.org/2000/svg" width="2000" height="1400"><rect width="2000" height="1400" fill="white"/><text x="20" y="50">Vector diagram</text></svg>':Buffer.from(png,'base64'));
 await page.addInitScript(id=>localStorage.setItem('agentworks-session',id),session.id);await page.goto('/');
 await expect(page.locator('#session-state')).toHaveText('Ready');
 if(view==='files')await page.locator('#nav-files').click();
 else{if(mobile)await page.locator('#session-more').click();await page.locator('#session-files').click();}
 const entries=page.locator(view==='files'?'#file-entries':'#side-file-entries');
 await entries.locator(`button[data-path="${name}"]`).click();
 const preview=page.locator(view==='files'?'#workspace-file-detail':'#workspace-preview');
 const inline=preview.getByRole('button',{name:`Enlarge image: ${name}`,exact:true});
 await expect(inline).toBeVisible();
 await preview.getByRole('button',{name:'Enlarge image',exact:true}).click();
 const viewer=page.getByRole('dialog',{name:'Image viewer'}),output=viewer.locator('output');
 await expect(viewer).toBeVisible();
 await expect(viewer.locator('img')).toHaveJSProperty('naturalWidth',2000);
 await expect(viewer.locator('img')).toHaveAttribute('src',await inline.getAttribute('src'));
 const fit=await output.textContent();expect(parseInt(fit)).toBeLessThan(100);
 await viewer.getByRole('button',{name:'Actual size'}).click();await expect(output).toHaveText('100%');
 await viewer.getByRole('button',{name:'Zoom in'}).click();await expect(output).toHaveText('125%');
 await viewer.getByRole('button',{name:'Fit image'}).click();await expect(output).toHaveText(fit);
 await viewer.getByRole('button',{name:'Close image viewer'}).click();await expect(viewer).not.toBeVisible();
 await expect(inline).toBeFocused();await expect(preview).toBeVisible();
 await inline.press('Enter');await expect(viewer).toBeVisible();
 await page.keyboard.press('Escape');await expect(inline).toBeFocused();
 await inline.click();await expect(viewer).toBeVisible();await page.keyboard.press('Escape');
 await expect(preview.getByRole('link',{name:'Download'})).toBeVisible();
});

test('linked and embedded large SVG diagrams render and zoom smoothly from fit',async({page})=>{
 await page.setViewportSize({width:1100,height:800});
 await writeFile(join(fixture,'huge diagram.svg'),'<svg xmlns="http://www.w3.org/2000/svg" width="100000" height="80000"><rect width="100000" height="80000" fill="white"/><text x="200" y="500" font-size="200">Large vector diagram</text></svg>');
 await writeFile(join(fixture,'diagram.md'),'![Nested diagram](<huge diagram.svg>)');
 const response=await page.request.get(`/api/sessions/${session.id}/file?path=${encodeURIComponent('huge diagram.svg')}`);
 expect(response.headers()['content-type']).toBe('image/svg+xml');
 expect(response.headers()['content-security-policy']).toContain("sandbox; default-src 'none'");
 await send(page,'[Diagram](<huge diagram.svg>) [Notes](diagram.md)\n\n![Inline diagram](<huge diagram.svg>)');
 const chat=page.locator('.message.assistant');
 await chat.getByRole('link',{name:'Diagram',exact:true}).click();
 const preview=page.locator('#workspace-preview');
 await expect(page.locator('#side-panel')).toBeHidden();
 const viewer=page.getByRole('dialog',{name:'Image viewer'}),image=viewer.locator('img');
 await expect(image).toHaveJSProperty('naturalWidth',100000);
 const initialWidth=await image.evaluate(n=>parseFloat(n.style.width));
 await viewer.getByRole('button',{name:'Zoom in'}).click();
 expect(await image.evaluate(n=>parseFloat(n.style.width))).toBeCloseTo(initialWidth*1.25,1);
 await viewer.getByRole('button',{name:'Actual size'}).click();
 for(let i=0;i<20;i++)await viewer.getByRole('button',{name:'Zoom in'}).click();
 await expect(viewer.locator('output')).toHaveText('6400%');
 await viewer.getByRole('button',{name:'Fit image'}).click();
 expect(await image.evaluate(n=>parseFloat(n.style.width))).toBeCloseTo(initialWidth);
 await page.keyboard.press('Escape');await expect(chat.getByRole('link',{name:'Diagram',exact:true})).toBeFocused();
 await chat.getByRole('button',{name:'Enlarge image: Inline diagram',exact:true}).click();
 await expect(viewer).toBeVisible();await page.keyboard.press('Escape');
 await chat.getByRole('link',{name:'Notes',exact:true}).click();
 await preview.getByRole('button',{name:'Enlarge image: Nested diagram',exact:true}).click();
 await expect(viewer).toBeVisible();await expect(image).toHaveJSProperty('naturalWidth',100000);
});

test('inline image viewer: fit, actual size, keyboard/wheel zoom, pan, focus and chat restoration',async({page})=>{
 // Serve a large raster without introducing a binary fixture into the repository.
 const png=await page.evaluate(()=>{const c=document.createElement('canvas');c.width=2000;c.height=1400;return c.toDataURL('image/png').split(',')[1];});
 await writeFile(join(fixture,'large image.png'),Buffer.from(png,'base64'));
 await page.setViewportSize({width:1100,height:800});
 await send(page,Array.from({length:30},(_,i)=>`Paragraph ${i}\n`).join('\n')+'\n![Inspection chart](<large image.png>)\n\nLast paragraph');
 const inline=page.getByRole('button',{name:'Enlarge image: Inspection chart'});
 await inline.scrollIntoViewIfNeeded();await expect(inline).toHaveJSProperty('complete',true);
 const before=await inline.boundingBox();const scroll=await page.locator('#messages').evaluate(n=>n.scrollTop);
 expect(before.height).toBeLessThanOrEqual(420);
 await inline.focus();await page.keyboard.press('Enter');
 const viewer=page.getByRole('dialog',{name:'Image viewer'}),output=viewer.locator('output');
 await expect(viewer).toBeVisible();await expect(viewer.getByRole('button',{name:'Close image viewer'})).toBeFocused();
 await page.keyboard.press('Tab');await expect(viewer.locator('.image-viewport')).toBeFocused();
 await page.keyboard.press('Tab');await expect(viewer.getByRole('button',{name:'Zoom out'})).toBeFocused();
 const fit=parseInt(await output.textContent());expect(fit).toBeLessThan(100);
 await viewer.getByRole('button',{name:'Actual size'}).click();await expect(output).toHaveText('100%');
 await page.keyboard.press('+');await expect(output).toHaveText('125%');
 await viewer.getByRole('button',{name:'Zoom out'}).click();await expect(output).toHaveText('100%');
 const viewport=viewer.locator('.image-viewport');await viewport.hover();await page.mouse.wheel(0,-200);await expect(output).not.toHaveText('100%');
 const image=viewport.locator('img'),initial=await image.evaluate(n=>n.style.transform);
 await page.keyboard.press('ArrowRight');expect(await image.evaluate(n=>n.style.transform)).not.toBe(initial);
 const beforeDrag=await image.evaluate(n=>n.style.transform);
 const box=await viewport.boundingBox();await page.mouse.move(box.x+150,box.y+150);await page.mouse.down();await page.mouse.move(box.x+220,box.y+200);await page.mouse.up();
 expect(await image.evaluate(n=>n.style.transform)).not.toBe(beforeDrag);
 await page.keyboard.press('0');expect(parseInt(await output.textContent())).toBe(fit);
 await page.keyboard.press('Escape');await expect(viewer).not.toBeVisible();await expect(inline).toBeFocused();
 expect(await page.locator('#messages').evaluate(n=>n.scrollTop)).toBeCloseTo(scroll,0);
 expect(await inline.boundingBox()).toEqual(before);
 await inline.click();await viewer.getByRole('button',{name:'Close image viewer'}).click();await expect(viewer).not.toBeVisible();
 // Native agent image content shares the accessible viewer with Markdown images.
 const native=page.getByRole('button',{name:'Enlarge image: Image from agent'});await expect(native).toBeVisible();await native.click();await expect(viewer).toBeVisible();await expect(viewer.locator('img')).toHaveAttribute('alt','Image from agent');await page.keyboard.press('Escape');await expect(native).toBeFocused();
});

test('phone: image pinch gesture zooms without changing inline layout',async({page})=>{
 await page.setViewportSize({width:390,height:844});
 const png=await page.evaluate(()=>{const c=document.createElement('canvas');c.width=1000;c.height=900;return c.toDataURL('image/png').split(',')[1];});
 await writeFile(join(fixture,'touch.png'),Buffer.from(png,'base64'));
 await send(page,'![Touch chart](touch.png)');
 const inline=page.locator('.message.assistant').getByRole('button',{name:'Enlarge image: Touch chart'});await inline.click();
 const viewer=page.getByRole('dialog',{name:'Image viewer'}),viewport=viewer.locator('.image-viewport');
 await expect(viewer).toBeVisible();const before=parseInt(await viewer.locator('output').textContent());
 // Browser-generated touch events exercise the same pointer capture path as a real pinch.
 const cdp=await page.context().newCDPSession(page),box=await viewport.boundingBox();
 const points=[{x:box.x+100,y:box.y+150},{x:box.x+200,y:box.y+150}];
 await cdp.send('Input.dispatchTouchEvent',{type:'touchStart',touchPoints:points});
 await cdp.send('Input.dispatchTouchEvent',{type:'touchMove',touchPoints:[points[0],{x:box.x+290,y:box.y+150}]});
 await cdp.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});
 await expect.poll(async()=>parseInt(await viewer.locator('output').textContent())).toBeGreaterThan(before);
 await viewer.getByRole('button',{name:'Close image viewer'}).click();await expect(inline).toBeVisible();
 expect(await page.evaluate(()=>document.scrollingElement.scrollWidth<=innerWidth)).toBe(true);
});


test('session file access permits allowed sibling paths and rejects roots removed in settings',async({page})=>{
 const nested=join(fixture,'nested');await mkdir(nested,{recursive:true});
 const other=await api('/api/sessions',{provider:'demo',cwd:nested,title:'Nested workspace'});
 try{
  const path=encodeURIComponent(join(fixture,'sample.rs'));
  const response=await page.request.get(`/api/sessions/${other.id}/file?path=${path}`);expect(response.ok()).toBe(true);expect(await response.text()).toContain('pub fn sample');
  const settings=await api('/api/settings',undefined,'GET');
  try{
   await api('/api/settings',{...settings,roots:[nested]},'PUT');
   expect((await page.request.get(`/api/sessions/${other.id}/file?path=${path}`)).status()).toBe(403);
  }finally{await api('/api/settings',settings,'PUT');}
 }finally{await api(`/api/sessions/${other.id}`,undefined,'DELETE');}
});

for(const mobile of [false,true])test(`log links open images directly and download binary files (${mobile?'phone':'desktop'})`,async({page})=>{
 await page.setViewportSize(mobile?{width:390,height:844}:{width:1100,height:800});
 await writeFile(join(fixture,'linked.svg'),'<svg xmlns="http://www.w3.org/2000/svg" width="600" height="400"><rect width="600" height="400" fill="red"/></svg>');
 await writeFile(join(fixture,'archive.bin'),Buffer.from([0,1,2,3]));
 await send(page,'[Image](linked.svg) [Archive](archive.bin)');
 const chat=page.locator('.message.assistant'),link=chat.getByRole('link',{name:'Image',exact:true});
 await link.click();
 const viewer=page.getByRole('dialog',{name:'Image viewer'});
 await expect(viewer).toBeVisible();await expect(viewer.locator('img')).toHaveJSProperty('naturalWidth',600);
 await expect(page.locator('#side-panel')).toBeHidden();
 const scroll=await page.locator('#messages').evaluate(n=>n.scrollTop);
 const downloaded=page.waitForEvent('download');await viewer.getByRole('link',{name:'Download',exact:true}).click();
 expect((await downloaded).suggestedFilename()).toBe('linked.svg');
 await page.keyboard.press('Escape');await expect(link).toBeFocused();
 expect(await page.locator('#messages').evaluate(n=>n.scrollTop)).toBeCloseTo(scroll,0);
 await link.click();await viewer.getByRole('button',{name:'Open in Files',exact:true}).click();
 await expect(viewer).not.toBeVisible();await expect(page.locator('#workspace-preview .file-image')).toBeVisible();
 await page.locator('#side-close').click();
 const binary=page.waitForEvent('download');await chat.getByRole('link',{name:'Archive',exact:true}).click();
 expect((await binary).suggestedFilename()).toBe('archive.bin');await expect(page.locator('#side-panel')).toBeHidden();
});

for(const mobile of [false,true])test(`log model links use a dialog with Files and download actions (${mobile?'phone':'desktop'})`,async({page})=>{
 await page.setViewportSize(mobile?{width:390,height:844}:{width:1100,height:800});
 await writeFile(join(fixture,'part.obj'),'v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n');
 await page.route('**/api/status',async route=>{
  const response=await route.fetch(),status=await response.json();status.features.modelViewer=true;
  await route.fulfill({response,json:status});
 });
 // Viewer rendering itself is covered by model-viewer.spec.mjs with the optional build.
 await page.route('**/model-viewer-frame.html',route=>route.fulfill({contentType:'text/html',body:'Model viewer fixture'}));
 await send(page,'[Model](part.obj)');
 const link=page.locator('.message.assistant').getByRole('link',{name:'Model',exact:true});await link.click();
 const dialog=page.getByRole('dialog',{name:'3D model viewer'});
 await expect(dialog).toBeVisible();await expect(page.locator('#side-panel')).toBeHidden();
 const payload=JSON.parse(decodeURIComponent((await dialog.locator('iframe').getAttribute('src')).split('#')[1]));
 expect(payload.path).toBe('part.obj');expect(payload.url).toContain(`/api/sessions/${session.id}/file?`);
 const downloaded=page.waitForEvent('download');await dialog.getByRole('link',{name:'Download',exact:true}).click();
 expect((await downloaded).suggestedFilename()).toBe('part.obj');
 await dialog.getByRole('button',{name:'Close model viewer'}).click();await expect(link).toBeFocused();await expect(dialog).toHaveCount(0);
 await link.click();await dialog.getByRole('button',{name:'Open in Files',exact:true}).click();
 await expect(dialog).toHaveCount(0);await expect(page.locator('#workspace-preview iframe.model-viewer')).toBeVisible();
});

test('log model links download when the optional viewer is disabled',async({page})=>{
 await writeFile(join(fixture,'download.obj'),'v 0 0 0\n');
 await page.route('**/api/status',async route=>{
  const response=await route.fetch(),status=await response.json();status.features.modelViewer=false;
  await route.fulfill({response,json:status});
 });
 await send(page,'[Model](download.obj)');
 const downloaded=page.waitForEvent('download');await page.locator('.message.assistant').getByRole('link',{name:'Model',exact:true}).click();
 expect((await downloaded).suggestedFilename()).toBe('download.obj');
 await expect(page.getByRole('dialog',{name:'3D model viewer'})).toHaveCount(0);await expect(page.locator('#side-panel')).toBeHidden();
});
