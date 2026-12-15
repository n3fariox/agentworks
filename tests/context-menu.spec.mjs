import {test,expect} from '@playwright/test';
import {createServer} from 'node:http';
import {readFile} from 'node:fs/promises';
import {resolve,extname} from 'node:path';
let server,base;
test.beforeAll(async()=>{
  server=createServer(async(req,res)=>{
    const name=req.url==='/'?'index.html':req.url.slice(1);
    if(!/^[\w.-]+$/.test(name)){res.writeHead(404);res.end();return;}
    try{res.setHeader('Content-Type',({'.js':'text/javascript','.css':'text/css','.html':'text/html'})[extname(name)]||'text/plain');res.end(await readFile(resolve('web',name)));}
    catch{res.writeHead(404);res.end();}
  });
  await new Promise(ok=>server.listen(0,'127.0.0.1',ok));base=`http://127.0.0.1:${server.address().port}`;
});
test.afterAll(async()=>{await new Promise(ok=>server.close(ok));});
// Keep runtime failures visible rather than masking them with permissive mocks.
const diagnostics=new WeakMap();
test.beforeEach(async({page})=>{
  const errors={page:[],console:[]};diagnostics.set(page,errors);
  page.on('pageerror',error=>errors.page.push(error.message));
  page.on('console',message=>{if(message.type()==='error')errors.console.push(message.text());});
});
test.afterEach(async({page},testInfo)=>{
  const errors=diagnostics.get(page);
  if(errors.page.length||errors.console.length)await testInfo.attach('browser-errors',{body:JSON.stringify(errors,null,2),contentType:'application/json'});
  expect(errors.page,'Unexpected browser runtime errors').toEqual([]);
});
async function fixture(page,{withProjects=false,targetStatus='idle',targetProvider='demo',targetModelProvider, targetCaps={},markdown}={}){
  const sessions=[{id:'one',title:'Current session',provider:'demo',cwd:'/repo',status:'idle',hostId:'local'},
    {id:'two',title:'Other session',provider:targetProvider,cwd:'/repo',status:targetStatus,hostId:'local',model:'demo/quick',modelProvider:targetModelProvider,providerCapabilities:targetCaps}];
  const projects=withProjects?[{id:"alpha",name:"Alpha"},{id:"beta",name:"Beta"}]:[];
  if(withProjects){sessions[0].projectId="alpha";sessions[1].projectId="beta";}
  const policy={totalSeconds:900,inactivityWarningSeconds:120,inactivityTimeoutSeconds:null,totalIncludesHumanWait:true,cancelGraceSeconds:10};
  const profiles=[{id:'profile-a',name:'Provider A',kind:'openai-compatible',defaultModel:'model-a',hostIds:['local']},{id:'profile-b',name:'Provider B',kind:'openai-compatible',defaultModel:'model-b',hostIds:['local']}];
  for(const session of sessions)Object.assign(session,{timeouts:null,effectiveTimeouts:policy});
  const secretData={secrets:[{id:'fixture-secret',name:'Fixture secret',readable:true}],assignments:[]};
  const writes=[];
  const snapshot=session=>({kind:'snapshot',session,providerCapabilities:session.providerCapabilities||{},events:[{seq:1,kind:'user',data:{text:'Original question'}},{seq:2,kind:'acp',data:{sessionUpdate:'agent_message_chunk',content:{type:'text',text:markdown?.text||'A useful answer'}}},{seq:3,kind:'turn_end',data:{stopReason:'end_turn'}}],approvals:[],commands:[]});
  await page.addInitScript(()=>localStorage.setItem('agentworks-session','one'));
  await page.routeWebSocket('**/api/sessions/*/events',ws=>{
    const id=new URL(ws.url()).pathname.split('/')[3],session=sessions.find(s=>s.id===id);
    if(!session)throw new Error('Unexpected snapshot session '+id);
    ws.send(JSON.stringify(snapshot(session)));
  });
  await page.route('**/api/**',async route=>{
    const req=route.request(),path=new URL(req.url()).pathname,method=req.method();
    const json=data=>route.fulfill({json:data});
    if(path.startsWith('/api/projects/')&&(method==='POST'||method==='DELETE')){
      const id=path.split('/')[3],project=projects.find(p=>p.id===id),body=req.postData()?req.postDataJSON():null;
      writes.push({path,method,body,query:new URL(req.url()).search});
      const mode=body?.sessions||new URL(req.url()).searchParams.get('sessions')||'cascade';
      if(mode==='ungroup'){for(const session of sessions)if(session.projectId===id)session.projectId=null;}
      if(method==='DELETE'){
        projects.splice(projects.indexOf(project),1);
        if(mode==='cascade')for(let i=sessions.length-1;i>=0;i--)if(sessions[i].projectId===id)sessions.splice(i,1);
      }else {
        project.archived=body.archived;
        if(mode==='cascade')for(const session of sessions)if(session.projectId===id)session.archived=body.archived;
      }
      return json(project||{});
    }
    const endpoint=path.match(/^\/api\/sessions\/([^/]+)\/(restart|suspend|resume|model-provider|timeouts|secrets)$/);
    if(endpoint){
      const [,id,action]=endpoint,session=sessions.find(s=>s.id===id);
      if(!session)throw new Error('Unknown target '+id);
      const body=req.postData()?req.postDataJSON():null;
      if(method!=='GET')writes.push({path,method,body});
      if(action==='secrets')return json(method==='GET'?secretData:{...secretData,assignments:body.assignments});
      if(action==='timeouts'){
        if(method!=='GET')Object.assign(session,{timeouts:body.policy,effectiveTimeouts:body.policy||policy});
        return json({timeouts:session.timeouts,effective:session.effectiveTimeouts});
      }
      if(action==='model-provider')Object.assign(session,body);
      session.status=action==='suspend'?'suspended':'idle';
      return json(session);
    }
    if(path==='/api/timeouts')return json({default:policy});
    if(path==='/api/model-providers')return json({profiles});
    if(path==='/api/models')return json({options:[{id:'model-a',name:'Model A'},{id:'model-b',name:'Model B'}]});
    if(method==='PATCH'||method==='DELETE'){
      writes.push({path,method,body:req.postDataJSON()});const id=path.split('/').pop(),session=sessions.find(s=>s.id===id);
      if(method==='PATCH')Object.assign(session,req.postDataJSON());else sessions.splice(sessions.indexOf(session),1);
      return json(session||{});
    }
    if(path==='/api/status')return json({roots:['/repo'],providers:[{id:'demo',name:'Demo agent',installed:true},{id:'goose',name:'Goose',installed:true}],defaultModels:{}});
    if(path==='/api/catalog')return json({projects,hosts:[{id:'local',name:'Local'}],locations:[]});
    if(path==='/api/sessions')return json(sessions);
    if(path==='/api/automations')return json([]);
    if(path==='/api/markdown/batch')return json({results:route.request().postDataJSON().items.map(()=>markdown||({html:'<p>A useful answer</p>'}))});
    const session=sessions.find(s=>path===`/api/sessions/${s.id}`);if(session)return json(snapshot(session));
    return json({});
  });
  await page.goto(base);await expect(page.locator('#messages')).toContainText(markdown?'First paragraph':'A useful answer');
  return writes;
}
const row=page=>page.locator('[data-session-id="two"]');
const menu=page=>page.getByRole('menu');
test('session menu archives and deletes the pressed session without switching chats',async({page})=>{
  const writes=await fixture(page);
  await row(page).click({button:'right'});await menu(page).getByRole('menuitem',{name:'Archive session',exact:true}).click();
  await expect.poll(()=>writes.length).toBe(1);expect(writes[0]).toMatchObject({path:'/api/sessions/two',method:'PATCH',body:{archived:true}});
  await expect(page.locator('#header-title')).toHaveText('Current session');
  await page.locator('#session-filter').selectOption('archived');await row(page).click({button:'right'});
  await expect(menu(page).getByRole('menuitem',{name:'Unarchive session'})).toBeVisible();
  page.once('dialog',dialog=>dialog.dismiss());await menu(page).getByRole('menuitem',{name:'Delete history…'}).click();expect(writes).toHaveLength(1);
  await row(page).click({button:'right'});page.once('dialog',dialog=>dialog.accept());await menu(page).getByRole('menuitem',{name:'Delete history…'}).click();
  await expect(row(page)).toHaveCount(0);expect(writes[1]).toMatchObject({path:'/api/sessions/two',method:'DELETE'});
  await expect(page.locator('#header-title')).toHaveText('Current session');
});
test('keyboard navigation forks the pressed session',async({page})=>{
  await fixture(page);await row(page).locator('.session-select').focus();await page.keyboard.press('Shift+F10');
  await expect(menu(page)).toBeVisible();await page.keyboard.press('End');await expect(menu(page).getByRole('menuitem',{name:'Delete history…'})).toBeFocused();
  await page.keyboard.press('Escape');await expect(row(page).locator('.session-select')).toBeFocused();
  await page.keyboard.press('Shift+F10');await page.keyboard.press('Enter');
  await expect(page.locator('#session-title')).toHaveValue('Other session (fork)');
  await expect(page.locator('#header-title')).toHaveText('Current session');
});
test('right-click menu renames the pressed session without switching chats',async({page})=>{
  const writes=await fixture(page);
  await row(page).click({button:'right'});
  await menu(page).getByRole('menuitem',{name:'Rename session…',exact:true}).click();
  await expect(page.locator('#rename-dialog')).toBeVisible();
  await expect(page.locator('#rename-title')).toHaveValue('Other session');
  await page.locator('#rename-title').fill('Other session (renamed)');
  await page.locator('#rename-form').getByRole('button',{name:'Save name'}).click();
  await expect.poll(()=>writes.length).toBe(1);
  expect(writes[0]).toMatchObject({path:'/api/sessions/two',method:'PATCH',body:{title:'Other session (renamed)'}});
  await expect(row(page)).toContainText('Other session (renamed)');
  await expect(page.locator('#header-title')).toHaveText('Current session');
  await expect(page.locator('#rename-dialog')).toBeHidden();
});
test('keyboard menu navigation renames the pressed session',async({page})=>{
  const writes=await fixture(page);
  await row(page).locator('.session-select').focus();
  await page.keyboard.press('Shift+F10');await page.keyboard.press('ArrowDown');
  await expect(menu(page).getByRole('menuitem',{name:'Rename session…',exact:true})).toBeFocused();
  await page.keyboard.press('Enter');await expect(page.locator('#rename-dialog')).toBeVisible();
  await page.locator('#rename-title').fill('Other session (renamed)');await page.keyboard.press('Enter');
  await expect.poll(()=>writes.length).toBe(1);expect(writes[0]).toMatchObject({path:'/api/sessions/two',method:'PATCH',body:{title:'Other session (renamed)'}});
});
test('long press opens on mobile, suppresses activation, and movement cancels it',async({page})=>{
  await page.setViewportSize({width:390,height:844});await fixture(page);await page.locator('#session-home').click();
  await row(page).dispatchEvent('pointerdown',{pointerType:'touch',isPrimary:true,button:0,pointerId:5,clientX:240,clientY:800});
  await expect(menu(page)).toBeVisible();await row(page).dispatchEvent('pointerup',{pointerType:'touch',pointerId:5});await row(page).dispatchEvent('click');
  await expect(page.locator('#header-title')).toHaveText('Current session');
  const bounds=await menu(page).boundingBox();expect(bounds.x+bounds.width).toBeLessThanOrEqual(390);expect(bounds.y+bounds.height).toBeLessThanOrEqual(844);
  await page.keyboard.press('Escape');
  await row(page).dispatchEvent('pointerdown',{pointerType:'touch',isPrimary:true,button:0,pointerId:6,clientX:50,clientY:200});
  await row(page).dispatchEvent('pointermove',{pointerType:'touch',pointerId:6,clientX:50,clientY:230});
  await page.waitForTimeout(650);await expect(menu(page)).toBeHidden();
});
test('message menu copies source text and quotes while preserving a draft and selected text',async({page,context})=>{
  await context.grantPermissions(['clipboard-read','clipboard-write']);await fixture(page);
  const message=page.locator('article.message.assistant');
  await message.click({button:'right'});await menu(page).getByRole('menuitem',{name:'Copy message'}).click();
  expect(await page.evaluate(()=>navigator.clipboard.readText())).toBe('A useful answer');
  await page.locator('#prompt-editor .cm-content').fill('Existing draft');await message.click({button:'right'});await menu(page).getByRole('menuitem',{name:'Quote in reply'}).click();
  await expect(page.locator('#prompt')).toHaveValue('Existing draft\n\n> A useful answer\n\n');await expect(page.locator('#prompt-editor .cm-content')).toBeFocused();
  await message.evaluate(node=>{const range=document.createRange();range.selectNodeContents(node.querySelector('.message-body'));getSelection().removeAllRanges();getSelection().addRange(range);});
  const intercepted=await message.evaluate(node=>{const event=new MouseEvent('contextmenu',{bubbles:true,cancelable:true,clientX:100,clientY:100});node.dispatchEvent(event);return event.defaultPrevented;});
  expect(intercepted).toBe(true);
  await menu(page).getByRole('menuitem',{name:'Quote selected text',exact:true}).click();
  await expect(page.locator('#prompt')).toHaveValue('Existing draft\n\n> A useful answer\n\n\n\n> A useful answer\n\n');
});

test('Markdown blocks quote their source while keeping whole-message actions',async({page,context})=>{
  await page.setViewportSize({width:1280,height:1200});
  await context.grantPermissions(['clipboard-read','clipboard-write']);
  const blocks=['First paragraph with **bold** and `inline`.','| A | B |\n| --- | --- |\n| x | y |','- First item\n  - Nested item','```js\nconst value = 1;\n```'];
  const replyClass='awreply-awmermaid-0123456789abcdef';
  const content=['<p>First paragraph with <strong>bold</strong> and <code>inline</code>.</p>','<table><thead><tr><th>A</th><th>B</th></tr></thead><tbody><tr><td>x</td><td>y</td></tr></tbody></table>','<ul><li>First item<ul><li>Nested item</li></ul></li></ul>','<pre><code class="language-js">const value = 1;\n</code></pre>'];
  await fixture(page,{markdown:{text:blocks.join('\n\n'),blocks,replyClass,html:content.map((html,i)=>`<div class="${replyClass}-${i}">${html}</div>`).join('')}});
  const message=page.locator('article.message.assistant'),chunks=message.locator('.markdown-reply-block');
  await expect(chunks).toHaveCount(4);
  await page.locator('#prompt-editor .cm-content').fill('Existing draft');
  await chunks.nth(1).locator('td').first().click({button:'right'});
  await expect(menu(page)).toHaveAttribute('aria-label','Markdown block actions');
  await menu(page).getByRole('menuitem',{name:'Quote block in reply',exact:true}).click();
  await expect(page.locator('#prompt')).toHaveValue('Existing draft\n\n'+blocks[1].split('\n').map(line=>'> '+line).join('\n')+'\n\n');
  for(const [index,target] of [[0,'code'],[2,'li li'],[3,'pre code']]){
    await page.locator('#prompt-editor .cm-content').fill('');
    await chunks.nth(index).locator(target).click({button:'right'});
    await menu(page).getByRole('menuitem',{name:'Quote block in reply',exact:true}).click();
    await expect(page.locator('#prompt')).toHaveValue(blocks[index].split('\n').map(line=>'> '+line).join('\n')+'\n\n');
  }
  await chunks.nth(1).focus();await page.keyboard.press('Shift+F10');
  await expect(menu(page).getByRole('menuitem',{name:'Copy formatted',exact:true})).toBeFocused();
  await page.keyboard.press('Escape');await expect(chunks.nth(1)).toBeFocused();
  await chunks.nth(1).dispatchEvent('pointerdown',{pointerType:'touch',isPrimary:true,button:0,pointerId:8,clientX:200,clientY:200});
  await expect(menu(page).getByRole('menuitem',{name:'Quote block in reply',exact:true})).toBeVisible();
  await chunks.nth(1).dispatchEvent('pointerup',{pointerType:'touch',pointerId:8});
  await menu(page).getByRole('menuitem',{name:'Copy message',exact:true}).click();
  expect(await page.evaluate(()=>navigator.clipboard.readText())).toBe(blocks.join('\n\n'));
});

test('selected text quotes just the captured range and keeps copying available',async({page,context})=>{
  await page.setViewportSize({width:1280,height:1200});
  await context.grantPermissions(['clipboard-read','clipboard-write']);
  const replyClass='awreply-awmermaid-0123456789abcdef';
  await fixture(page,{markdown:{text:'First paragraph with **bold words** and more.',html:`<div class="${replyClass}-0"><p>First paragraph with <strong>bold words</strong> and more.</p></div>`,replyClass,blocks:['First paragraph with **bold words** and more.']}});
  const body=page.locator('article.message.assistant .message-body');
  await expect(body.locator('.markdown-reply-block')).toHaveCount(1);
  await page.locator('#prompt-editor .cm-content').fill('Existing draft');
  const select=async()=>body.evaluate(node=>{
    const bold=node.querySelector('strong').firstChild,after=node.querySelector('strong').nextSibling;
    const range=document.createRange();range.setStart(bold,5);range.setEnd(after,4);
    getSelection().removeAllRanges();getSelection().addRange(range);
    node.querySelector('strong').dispatchEvent(new MouseEvent('contextmenu',{bubbles:true,cancelable:true,clientX:400,clientY:300}));
  });
  await select();await expect(menu(page)).toHaveAttribute('aria-label','Selected text actions');
  await expect(menu(page).getByRole('menuitem',{name:'Quote block in reply',exact:true})).toHaveCount(0);
  await menu(page).getByRole('menuitem',{name:'Quote selected text',exact:true}).click();
  await expect(page.locator('#prompt')).toHaveValue('Existing draft\n\n> words and\n\n');
  await select();await menu(page).getByRole('menuitem',{name:'Copy selected text',exact:true}).click();
  expect(await page.evaluate(()=>navigator.clipboard.readText())).toBe('words and');
  // A selection spanning two messages keeps the browser's native selection menu.
  const intercepted=await body.evaluate(node=>{
    const range=document.createRange();range.setStart(document.querySelector('article.message.user .message-body').firstChild,0);range.setEnd(node.querySelector('strong').firstChild,4);
    getSelection().removeAllRanges();getSelection().addRange(range);
    const event=new MouseEvent('contextmenu',{bubbles:true,cancelable:true});node.dispatchEvent(event);return event.defaultPrevented;
  });
  expect(intercepted).toBe(false);await expect(menu(page)).toBeHidden();
});

test('list items quote independently including nested content, with keyboard and touch menus',async({page})=>{
  await page.setViewportSize({width:1280,height:1200});
  const replyClass='awreply-awmermaid-0123456789abcdef';
  const sources=['First paragraph','3. Parent **item**\n   - Child item\n     continued here\n4. Sibling','3. Parent **item**\n   - Child item\n     continued here','- Child item\n  continued here','4. Sibling'];
  const html=`<div class="${replyClass}-0"><p>First paragraph</p></div><div class="${replyClass}-1"><ol start="3"><li class="${replyClass}-2">Parent <strong>item</strong><ul><li class="${replyClass}-3">Child item\ncontinued here</li></ul></li><li class="${replyClass}-4">Sibling</li></ol></div>`;
  await fixture(page,{markdown:{text:sources[0]+'\n\n'+sources[1],html,replyClass,blocks:sources}});
  const items=page.locator('article.message.assistant .markdown-reply-item');await expect(items).toHaveCount(3);
  await page.locator('#prompt-editor .cm-content').fill('Existing draft');
  await items.nth(0).locator('strong').click({button:'right'});
  await expect(menu(page)).toHaveAttribute('aria-label','List item actions');
  await menu(page).getByRole('menuitem',{name:'Quote list item in reply',exact:true}).click();
  await expect(page.locator('#prompt')).toHaveValue('Existing draft\n\n'+sources[2].split('\n').map(line=>'> '+line).join('\n')+'\n\n');
  await page.locator('#prompt-editor .cm-content').fill('');
  await items.nth(1).focus();await page.keyboard.press('Shift+F10');
  await expect(menu(page).getByRole('menuitem',{name:'Quote list item in reply',exact:true})).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page.locator('#prompt')).toHaveValue('> - Child item\n>   continued here\n\n');
  await items.nth(2).dispatchEvent('pointerdown',{pointerType:'touch',isPrimary:true,button:0,pointerId:15,clientX:400,clientY:300});
  await expect(menu(page).getByRole('menuitem',{name:'Quote list item in reply',exact:true})).toBeVisible();
  await items.nth(2).dispatchEvent('pointerup',{pointerType:'touch',pointerId:15});
  await menu(page).getByRole('menuitem',{name:'Quote list item in reply',exact:true}).click();
  await expect(page.locator('#prompt')).toHaveValue('> - Child item\n>   continued here\n\n\n\n> 4. Sibling\n\n');
});

test('table menu copies readable padded columns using visible text',async({page,context})=>{
  await page.setViewportSize({width:1280,height:1200});
  await context.grantPermissions(['clipboard-read','clipboard-write']);
  const replyClass='awreply-awmermaid-0123456789abcdef';
  const html=`<div class="${replyClass}-0"><p>First paragraph</p></div><div class="${replyClass}-1"><table><thead><tr><th>Name</th><th align="right">Count</th></tr></thead><tbody><tr><td><strong>Longer name</strong></td><td>2</td></tr><tr><td><code>a|b</code></td><td>100</td></tr><tr><td></td><td>0</td></tr></tbody></table></div>`;
  await fixture(page,{markdown:{text:'First paragraph\n\n| Name | Count |\n| --- | ---: |\n| **Longer name** | 2 |',html,replyClass,blocks:['First paragraph','table source']}});
  const blocks=page.locator('article.message.assistant .markdown-reply-block');
  await expect(blocks).toHaveCount(2);
  await page.locator('#prompt-editor .cm-content').fill('Keep my draft');
  await blocks.nth(0).click({button:'right'});
  await expect(menu(page).getByRole('menuitem',{name:'Copy formatted',exact:true})).toHaveCount(0);
  await page.keyboard.press('Escape');
  await blocks.nth(1).locator('td code').click({button:'right'});
  await menu(page).getByRole('menuitem',{name:'Copy formatted',exact:true}).click();
  expect(await page.evaluate(()=>navigator.clipboard.readText())).toBe([
    '| Name        | Count |',
    '| ----------- | ----: |',
    '| Longer name |     2 |',
    '| a\\|b        |   100 |',
    '|             |     0 |',
  ].join('\n'));
  await expect(page.locator('#prompt')).toHaveValue('Keep my draft');
});

test('touch messages offer quoting, links retain native context menus, and outside press dismisses',async({page})=>{
  await fixture(page);
  const message=page.locator('article.message.assistant');
  await message.dispatchEvent('pointerdown',{pointerType:'touch',isPrimary:true,button:0,pointerId:2,clientX:350,clientY:300});
  await expect(menu(page).getByRole('menuitem',{name:'Quote in reply'})).toBeVisible();
  await message.dispatchEvent('pointerup',{pointerType:'touch',pointerId:2});
  await page.locator('#prompt-editor .cm-content').click();await expect(menu(page)).toBeHidden();
  const intercepted=await message.evaluate(node=>{
    const link=document.createElement('a');link.href='https://example.com';link.textContent='Example';node.querySelector('.message-body').append(link);
    const event=new MouseEvent('contextmenu',{bubbles:true,cancelable:true});link.dispatchEvent(event);return event.defaultPrevented;
  });
  expect(intercepted).toBe(false);await expect(menu(page)).toBeHidden();
});

const projectHeading=page=>page.locator('.tree-heading[data-project-id="beta"]');
test('project context menu confirms archive, supports cancellation and unarchive',async({page})=>{
  const writes=await fixture(page,{withProjects:true});
  await projectHeading(page).click({button:'right'});
  await menu(page).getByRole('menuitem',{name:'Archive project…',exact:true}).click();
  await expect(page.locator('#project-remove-dialog')).toBeVisible();
  await expect(page.locator('#project-remove-title')).toHaveText('Archive Beta');
  await expect(page.locator('#project-remove-description')).toContainText('archives its 1 session');expect(writes).toHaveLength(0);
  await page.keyboard.press('Escape');expect(writes).toHaveLength(0);
  await projectHeading(page).click({button:'right'});await menu(page).getByRole('menuitem',{name:'Archive project…',exact:true}).click();
  await page.locator('#confirm-project-remove').click();
  await expect(projectHeading(page)).toHaveCount(0);
  expect(writes).toEqual([{path:'/api/projects/beta/archive',method:'POST',body:{archived:true,sessions:'cascade'},query:''}]);
  await expect(page.locator('#header-title')).toHaveText('Current session');
  await page.locator('#session-filter').selectOption('archived');await projectHeading(page).click({button:'right'});
  await menu(page).getByRole('menuitem',{name:'Unarchive project',exact:true}).click();
  await expect(projectHeading(page)).toHaveCount(0);expect(writes[1].body).toEqual({archived:false});
});
test('project delete requires confirmation, retries errors and can keep sessions in Ungrouped',async({page})=>{
  const writes=await fixture(page,{withProjects:true});
  let fail=true;
  await page.route('**/api/projects/beta?*',route=>{if(fail){fail=false;return route.fulfill({status:500,body:'Could not delete project'});}return route.fallback();});
  await projectHeading(page).focus();await page.keyboard.press('Shift+F10');await page.keyboard.press('End');await page.keyboard.press('Enter');
  await expect(page.locator('#project-remove-title')).toHaveText('Delete Beta');
  await expect(page.locator('#project-remove-description')).toContainText('saved history of its 1 session');expect(writes).toHaveLength(0);
  await page.locator('#confirm-project-remove').click();
  await expect(page.locator('#project-remove-error')).toContainText('Could not delete project');await expect(page.locator('#confirm-project-remove')).toBeEnabled();
  await page.locator('#project-remove-ungroup').check();
  await expect(page.locator('#project-remove-description')).toContainText('move to Ungrouped and keep running');
  await page.locator('#confirm-project-remove').click();await expect(projectHeading(page)).toHaveCount(0);
  expect(writes).toEqual([{path:'/api/projects/beta',method:'DELETE',body:null,query:'?sessions=ungroup'}]);
  await expect(row(page)).toBeVisible();await expect(page.locator('#header-title')).toHaveText('Current session');
});
test('project long press works in host view without toggling the group; edit uses the same confirmations',async({page})=>{
  await page.setViewportSize({width:390,height:844});const writes=await fixture(page,{withProjects:true});await page.locator('#session-home').click();
  await page.locator('#view-hosts').click();
  const heading=projectHeading(page),wasOpen=await heading.evaluate(node=>node.parentElement.open);
  await heading.dispatchEvent('pointerdown',{pointerType:'touch',isPrimary:true,button:0,pointerId:9,clientX:100,clientY:300});
  await expect(menu(page)).toBeVisible();await heading.dispatchEvent('pointerup',{pointerType:'touch',pointerId:9});await heading.dispatchEvent('click');
  expect(await heading.evaluate(node=>node.parentElement.open)).toBe(wasOpen);
  await menu(page).getByRole('menuitem',{name:'Edit project…'}).click();await expect(page.locator('#project-name')).toHaveValue('Beta');
  await page.locator('#delete-project').click();await expect(page.locator('#project-remove-title')).toHaveText('Delete Beta');expect(writes).toHaveLength(0);
  await page.locator('#dismiss-project-remove').click();await expect(page.locator('#project-dialog')).toBeVisible();
  await page.locator('#archive-project').click();await expect(page.locator('#project-remove-title')).toHaveText('Archive Beta');expect(writes).toHaveLength(0);
});

for(const [label,action,status] of [['Restart harness','restart','idle'],['Suspend harness','suspend','idle'],['Resume session','resume','suspended']]){
  test(`${label} targets a non-active session without switching chats`,async({page})=>{
    const writes=await fixture(page,{targetStatus:status});
    await row(page).click({button:'right'});
    const items=menu(page).getByRole('menuitem');
    await expect(items.nth(0)).toHaveText(/Fork/);await expect(items.nth(1)).toHaveText('Rename session…');
    await expect(items.last()).toHaveText('Delete history…');
    await menu(page).getByRole('menuitem',{name:label,exact:true}).click();
    await expect.poll(()=>writes.length).toBe(1);
    expect(writes[0]).toMatchObject({path:`/api/sessions/two/${action}`,method:'POST'});
    await expect(page.locator('#header-title')).toHaveText('Current session');
  });
}

test('busy Restart is disabled and keyboard navigation skips disabled actions',async({page})=>{
  const writes=await fixture(page,{targetStatus:'busy'});
  await row(page).locator('.session-select').focus();await page.keyboard.press('Shift+F10');
  const restart=menu(page).getByRole('menuitem',{name:'Restart harness',exact:true});
  await expect(restart).toBeDisabled();
  // Traverse all menu items and prove no disabled action can receive focus.
  const count=await menu(page).getByRole('menuitem').count();
  const visited=new Set();
  for(let i=0;i<count;i++){
    const focused=menu(page).locator(':focus');
    await expect(focused).toBeEnabled();visited.add(await focused.textContent());
    await page.keyboard.press('ArrowDown');
  }
  expect(visited.has('Restart harness')).toBe(false);expect(visited.has('Delete history…')).toBe(true);
  await page.keyboard.press('End');await expect(menu(page).getByRole('menuitem',{name:'Delete history…'})).toBeFocused();
  await page.keyboard.press('Home');await expect(menu(page).getByRole('menuitem').first()).toBeFocused();
  expect(writes).toEqual([]);await expect(page.locator('#header-title')).toHaveText('Current session');
});

test('Session settings pins timeout and secret saves to the pressed session across active changes',async({page})=>{
  const writes=await fixture(page);
  await row(page).click({button:'right'});await menu(page).getByRole('menuitem',{name:'Session settings…',exact:true}).click();
  await expect(page.locator('#session-settings-dialog')).toBeVisible();
  await expect(page.locator('#session-settings-scope')).toContainText('Other session');
  await expect(page.locator('#header-title')).toHaveText('Current session');
  const controls=page.locator('[data-timeout-scope="session"]');
  await controls.getByLabel('Override the global default for this session').check();
  await controls.getByLabel('Total turn limit (seconds)').fill('3600');
  await page.locator('#session-secret-controls').getByLabel('Secret to add').selectOption('fixture-secret');
  await page.locator('#session-secret-controls').getByRole('button',{name:'Add',exact:true}).click();
  // Simulate selection while the modal remains open (normal pointer input is inert).
  await row(page).locator('.session-select').evaluate(node=>node.click());
  await expect(page.locator('#header-title')).toHaveText('Other session');
  await page.locator('[data-session-id="one"] .session-select').evaluate(node=>node.click());
  await expect(page.locator('#header-title')).toHaveText('Current session');
  await page.locator('#save-session-settings').click();
  await expect(page.locator('#session-settings-dialog')).toBeHidden();
  expect(writes).toHaveLength(2);
  expect(writes[0]).toMatchObject({path:'/api/sessions/two/timeouts',method:'PUT',body:{policy:{totalSeconds:3600}}});
  expect(writes[1]).toMatchObject({path:'/api/sessions/two/secrets',method:'PUT',body:{assignments:[{secretId:'fixture-secret',delivery:'tool',delegation:'restricted',approval:'none'}]}});
  await expect(page.locator('#header-title')).toHaveText('Current session');
});

test('Change model provider opens the managed Goose target and rebinds without switching chats',async({page})=>{
  const writes=await fixture(page,{targetProvider:'goose',targetModelProvider:'profile-a',targetCaps:{resume:true}});
  await row(page).click({button:'right'});await menu(page).getByRole('menuitem',{name:'Change model provider…',exact:true}).click();
  await expect(page.locator('#session-provider-dialog')).toBeVisible();
  await expect(page.locator('#session-provider-profile')).toHaveValue('profile-a');
  await expect(page.locator('#header-title')).toHaveText('Current session');
  await page.locator('#session-provider-profile').selectOption('profile-b');
  await expect(page.locator('#session-provider-model')).toHaveValue('model-b');
  await page.locator('#apply-session-provider').click();
  await expect(page.locator('#session-provider-dialog')).toBeHidden();
  expect(writes).toEqual([{path:'/api/sessions/two/model-provider',method:'POST',body:{modelProvider:'profile-b',model:'model-b'}}]);
  await expect(page.locator('#header-title')).toHaveText('Current session');
});

test('a tall session action menu scrolls without dismissing on a short screen',async({page})=>{
  await page.setViewportSize({width:1280,height:380});await fixture(page,{targetProvider:'goose',targetModelProvider:'profile-a',targetCaps:{additionalDirectories:true,delete:{}}});
  await row(page).evaluate(node=>node.dispatchEvent(new MouseEvent('contextmenu',{bubbles:true,cancelable:true,clientX:100,clientY:150})));
  await expect(menu(page)).toBeVisible();
  await menu(page).evaluate(node=>{node.scrollTop=node.scrollHeight;});
  await expect(menu(page)).toBeVisible();
  await page.keyboard.press('End');await expect(menu(page).getByRole('menuitem',{name:'Delete history…',exact:true})).toBeFocused();
  await expect(menu(page)).toBeVisible();
  const bounds=await menu(page).boundingBox();expect(bounds.y+bounds.height).toBeLessThanOrEqual(380);
});

test('additional directories save against the pressed session without switching chats',async({page})=>{
  await fixture(page,{targetCaps:{additionalDirectories:true}});
  let saved;
  await page.route('**/api/sessions/two/additional-directories',route=>{saved=route.request().postDataJSON();return route.fulfill({json:{restarted:true}});});
  await row(page).click({button:'right'});await menu(page).getByRole('menuitem',{name:'Additional directories…',exact:true}).click();
  await page.locator('#additional-directories-add').click();
  await page.locator('#additional-directories-list input').fill('/repo/extra');
  await page.locator('#additional-directories-save').click();
  await expect(page.locator('#additional-directories-dialog')).toBeHidden();
  expect(saved).toEqual({directories:['/repo/extra']});await expect(page.locator('#header-title')).toHaveText('Current session');
});

test('provider-history deletion is capability gated and confirms the pressed session',async({page})=>{
  const writes=await fixture(page,{targetCaps:{delete:{}}});
  await row(page).click({button:'right'});
  page.once('dialog',dialog=>{expect(dialog.message()).toContain('Other session');expect(dialog.message()).toContain('provider');return dialog.dismiss();});
  await menu(page).getByRole('menuitem',{name:'Delete everywhere…',exact:true}).click();expect(writes).toHaveLength(0);
  await page.locator('[data-session-id="one"]').click({button:'right'});
  await expect(menu(page).getByRole('menuitem',{name:'Delete everywhere…',exact:true})).toHaveCount(0);
  await expect(page.locator('#header-title')).toHaveText('Current session');
});

test('change directory uses the pressed session and leaves the current chat open',async({page})=>{
  await fixture(page);
  await page.route('**/api/directories?*',route=>route.fulfill({json:{path:'/repo/new',root:'/repo',parent:'/repo',entries:[]}}));
  let saved;
  await page.route('**/api/sessions/two/directory',route=>{saved=route.request().postDataJSON();return route.fulfill({json:{restarted:true}});});
  await row(page).click({button:'right'});await menu(page).getByRole('menuitem',{name:'Change directory…',exact:true}).click();
  await expect(page.locator('#directory-picker-current')).toHaveText('/repo/new');
  await page.locator('#directory-picker-select').click();
  await expect.poll(()=>saved).toEqual({cwd:'/repo/new'});
  await expect(page.locator('#header-title')).toHaveText('Current session');
});
