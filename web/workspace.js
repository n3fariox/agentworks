import {setupGithubBrowser} from './github-browser.js';
import {enhanceMermaid} from './mermaid.js';
import {languageForPath} from './display-preferences.js';
import {appUrl, localState as localStorage, sessionState as sessionStorage} from './hosting.js';
const isModelPath=path=>/\.(3dm|3ds|3mf|amf|bim|brp|brep|dae|fbx|fcstd|gltf|glb|ifc|igs|iges|stp|step|stl|obj|off|ply|wrl)$/i.test(path);
export function createWorkspace(hooks){
  const $=id=>document.getElementById(id),el=(tag,cls,text)=>{const node=document.createElement(tag);if(cls)node.className=cls;if(text!==undefined)node.textContent=text;return node;};
  const read=(storage,key,fallback)=>{try{return JSON.parse(storage.getItem(key))??fallback;}catch{return fallback;}};
  const initial=read(localStorage,'agentworks-workspace',{});
  const urlParams=new URLSearchParams(location.search);
  const requestedView=urlParams.get('view');
  if(['sessions','files','automations','github','host-terminal'].includes(requestedView)){
    initial.view=requestedView;
    if(urlParams.has('project'))initial.projectId=urlParams.get('project')||null;
    if(urlParams.has('location'))initial.locationKey=urlParams.get('location')||'';
    if(requestedView==='files'){
      initial.path=urlParams.get('path')||'';
      initial.filePath=urlParams.get('file')||null;
    }else if(requestedView==='automations'&&urlParams.has('automation')){
      initial.automationId=urlParams.get('automation')||null;
    }
  }
  const state={view:'sessions',projectId:initial.projectId||null,locationKey:initial.locationKey||'',path:'',hidden:false,file:null,sideFile:null,automationId:initial.automationId||null};
  let catalog={projects:[],locations:[],hosts:[]},sessions=[],definitions=[],runs=[],contextGeneration=0,filesGeneration=0,fileDetailGeneration=0,automationGeneration=0,editorGeneration=0,logGeneration=0,editing=null,runStarting=false,pendingFile=null;
  const pendingRuns=read(sessionStorage,'agentworks-pending-runs',{});
  const api=hooks.api;
  const githubBrowser=setupGithubBrowser({api,root:$('github-browser'),openSession:row=>hooks.openGithubSession(row),getActions:()=>hooks.getWorkflowActions?.()||[],runAction:(action,row)=>hooks.runWorkflowAction(action,row),selectSession:session=>hooks.selectSession(session),openSettings:()=>{hooks.openSettings();$('settings-tab-github').click();}});
  const save=()=>localStorage.setItem('agentworks-workspace',JSON.stringify({view:state.view,projectId:state.projectId,locationKey:state.locationKey,path:state.path,filePath:state.file?.path||null,automationId:state.automationId}));
  function option(select,value,label){const node=el('option','',label);node.value=value;select.append(node);}
  function options(select,items,value){const signature=JSON.stringify(items);if(select.dataset.items!==signature){select.replaceChildren();for(const [id,label]of items)option(select,id,label);select.dataset.items=signature;}select.value=value;}
  function projectOptions(select,value){options(select,[['','Ungrouped'],...catalog.projects.filter(p=>!p.archived||p.id===value).map(p=>[p.id,p.name])],value||'');}
  const shortPath=path=>path.replaceAll('\\','/').split('/').filter(Boolean).slice(-2).join('/')||'/';
  const currentLocation=()=>catalog.locations.find(l=>l.id===state.locationKey);
  function parsedRootKey(){
    if(state.locationKey.startsWith('root:'))return {hostId:'local',path:state.locationKey.slice(5)};
    if(state.locationKey.startsWith('remote-root:')){const rest=state.locationKey.slice(12),sep=rest.indexOf(':');if(sep>0)return {hostId:rest.slice(0,sep),path:rest.slice(sep+1)};}
    return null;
  }
  const locationHost=()=>currentLocation()?.hostId||parsedRootKey()?.hostId||'local';
  function directory(){return currentLocation()?.path||parsedRootKey()?.path||hooks.getConfig()?.roots[0]||'';}
  const normalizedPath=path=>path.replaceAll('\\','/').replace(/\/$/,'');
  const expandHome=(host,path)=>{const home=host?.worker?.home;if(!home)return path;if(path==='~')return home;if(path.startsWith('~/'))return home.replace(/\/$/,'')+path.slice(1);return path;};
  const insideRoot=(path,root)=>{const p=normalizedPath(path),r=normalizedPath(root);return p===r||p.startsWith(r+'/');};
  function allowedLocation(l){
    if(l.hostId==='local')return (hooks.getConfig()?.roots||[]).some(root=>insideRoot(l.path,root));
    const host=(catalog.hosts||[]).find(h=>h.id===l.hostId);
    if(!host||!(host.roots||[]).length)return false;
    return host.roots.some(root=>{const exp=expandHome(host,root);return exp.startsWith('~')&&!host.worker?.home?true:insideRoot(l.path,exp);});
  }
  function hostOptions(select,selected='local'){
    const items=[['local','Local'],...(catalog.hosts||[]).filter(h=>h.kind==='remote').map(h=>[h.id,h.name+(h.status!=='connected'?' · Offline':'')])];
    options(select,items,selected);
  }
  function contextControls(){
    if(state.projectId&&!catalog.projects.some(p=>p.id===state.projectId))state.projectId=null;
    projectOptions($('workspace-project'),state.projectId);
    const localLocations=catalog.locations.filter(l=>l.hostId==='local'&&allowedLocation(l));
    const items=localLocations.map(l=>[l.id,'Local · '+shortPath(l.path)]);
    for(const root of hooks.getConfig()?.roots||[])if(!localLocations.some(l=>l.path===root))items.push(['root:'+root,'Local · '+shortPath(root)]);
    for(const host of (catalog.hosts||[]).filter(h=>h.kind==='remote')){
      const suffix=host.status!=='connected'?' · Offline':'';
      const locs=catalog.locations.filter(l=>l.hostId===host.id&&allowedLocation(l));
      for(const l of locs)items.push([l.id,`${host.name} · ${shortPath(l.path)}${suffix}`]);
      for(const root of host.roots||[]){
        const exp=expandHome(host,root);
        if(!locs.some(l=>normalizedPath(l.path)===normalizedPath(exp)||normalizedPath(l.path)===normalizedPath(root)))
          items.push([`remote-root:${host.id}:${root}`,`${host.name} · ${shortPath(root)}${suffix}`]);
      }
    }
    if(!items.some(([id])=>id===state.locationKey))state.locationKey=items[0]?.[0]||'';
    options($('workspace-location'),items,state.locationKey);$('workspace-location').title=directory();
  }
  function resetFiles(){filesGeneration++;fileDetailGeneration++;state.path='';state.file=null;$('workspace-file-detail').replaceChildren(el('div','workspace-empty','Choose a file to preview.'));}
  async function ensureLocation({history:syncHistory=true}={}){
    const existing=currentLocation();if(existing)return existing;
    const cwd=directory(),hostId=locationHost();
    if(!cwd)throw new Error(hostId==='local'?'Add an allowed root in Settings first.':'Add working directories for this host first.');
    const generation=contextGeneration,projectId=state.projectId;
    const location=await api('/api/locations',{method:'POST',body:JSON.stringify({cwd,projectId,...(hostId!=='local'?{hostId}:{})})});
    if(generation!==contextGeneration)throw new Error('Directory selection changed.');
    catalog.locations=catalog.locations.filter(l=>l.id!==location.id).concat(location);
    const project=catalog.projects.find(p=>p.id===projectId);if(project&&!project.locationIds?.includes(location.id))(project.locationIds??=[]).push(location.id);
    state.locationKey=location.id;contextControls();save();if(syncHistory)hooks.navigate?.('replace');return location;
  }
  function showView(view,{history:pushHistory=true,load=true}={}){
    state.view=['sessions','files','automations','github','host-terminal'].includes(view)?view:'sessions';
    document.body.dataset.workspaceView=state.view;document.body.classList.remove('menu-open');
    $('host-terminal-view').hidden=state.view!=='host-terminal';$('workspace-session-area').hidden=state.view!=='sessions';$('workspace-files').hidden=state.view!=='files';$('workspace-automations').hidden=state.view!=='automations';$('workspace-github').hidden=state.view!=='github';githubBrowser.setActive(state.view==='github');
    for(const name of ['sessions','files','automations','github'])$('nav-'+name).setAttribute('aria-pressed',String(state.view===name||(name==='sessions'&&state.view==='host-terminal')));
    hooks.viewChanged?.(state.view);save();
    if(pushHistory)hooks.navigate?.('push');
    if(load&&state.view==='files')loadFiles();
    if(load&&state.view==='automations')loadAutomations({history:pushHistory});
  }
  function renderCrumbs(crumbs,path,go,filename){
    crumbs.replaceChildren();
    const root=el('button','text-button','Root');root.onclick=()=>go('');crumbs.append(root);
    const segments=path.split('/').filter(Boolean);for(let i=0;i<segments.length;i++){const button=el('button','text-button',segments[i]);button.onclick=()=>go(segments.slice(0,i+1).join('/'));crumbs.append(el('span','','/'),button);}
    if(filename){const current=el('strong','',filename);current.setAttribute('aria-current','page');crumbs.append(el('span','','/'),current);}
  }
  // Directory listing shared by the Files view and the side panel's Files tab.
  function renderListing({crumbs,list,result,go,open,selected}){
    renderCrumbs(crumbs,result.path,go);
    list.replaceChildren();
    if(result.path){const parent=el('button','file-entry','↰ Parent directory');parent.onclick=()=>go(result.path.split('/').slice(0,-1).join('/'));list.append(parent);}
    for(const entry of result.entries){
      const button=el('button','file-entry'+(selected===entry.path?' selected':''));button.append(el('span','file-kind',entry.kind==='directory'?'▸':entry.kind==='blocked'?'↗':'▤'),el('span','file-name',entry.name));
      button.dataset.path=entry.path;button.title=entry.kind==='blocked'?'This entry cannot be opened inside this project directory':entry.name;button.disabled=entry.kind==='blocked';
      button.onclick=()=>{if(entry.kind==='directory')go(entry.path);else open(entry.path);};list.append(button);
    }
    if(!result.entries.length)list.append(el('p','field-note','This directory is empty.'));
    if(result.truncated)list.append(el('p','field-note','Showing entries from the first 5,000 directory items.'));
  }
  const listUrl=(location,path)=>`/api/locations/${location.id}/files?path=${encodeURIComponent(path)}&hidden=${state.hidden}`;
  function openDirectory(path,{history:pushHistory=true}={}){
    state.path=path;if(pushHistory)hooks.navigate?.('push');loadFiles();
  }
  async function loadFiles({history:syncHistory=true}={}){
    const gen=++filesGeneration;const rootButton=el('button','text-button','Root');rootButton.onclick=()=>openDirectory('');$('file-breadcrumbs').replaceChildren(rootButton);$('files-error').textContent='';$('file-entries').replaceChildren(el('p','field-note','Loading directory…'));
    try{
      const location=await ensureLocation({history:syncHistory});if(gen!==filesGeneration)return;
      const result=await api(listUrl(location,state.path));
      if(gen!==filesGeneration)return;const changed=result.path!==state.path;state.path=result.path;save();if(changed&&syncHistory)hooks.navigate?.('replace');
      renderListing({crumbs:$('file-breadcrumbs'),list:$('file-entries'),result,selected:state.file?.path,go:path=>openDirectory(path),open:path=>openFile(location,path,false)});
    }catch(error){if(gen===filesGeneration){$('file-entries').replaceChildren();$('files-error').textContent=error.message;}}
  }
  // Side panel Files tab: browses the active session's directory, and shows a
  // file preview in place of the listing until "← Files".
  const side={location:null,path:'',generation:0};
  function goSideDirectory(path){state.sideFile=null;side.path=path;loadSideFiles();}
  function sideListing(){$('side-file-browser').hidden=false;$('workspace-preview').hidden=true;}
  async function loadSideFiles(){
    const gen=++side.generation,location=side.location;sideListing();
    $('side-files-error').textContent='';$('side-file-entries').replaceChildren(el('p','field-note','Loading directory…'));
    try{
      const result=await api(listUrl(location,side.path));if(gen!==side.generation)return;side.path=result.path;
      renderListing({crumbs:$('side-file-crumbs'),list:$('side-file-entries'),result,selected:state.sideFile?.path,go:path=>{side.path=path;loadSideFiles();},open:path=>openFile(location,path,true)});
    }catch(error){if(gen===side.generation){$('side-file-entries').replaceChildren();$('side-files-error').textContent=error.message;}}
  }
  const sideFiles={
    show(session){
      if(side.location?.id!==session.locationId){side.location={id:session.locationId,hostId:session.hostId||'local',path:session.cwd};side.path='';}
      if(state.sideFile&&(state.sideFile.location.path!==session.cwd||(state.sideFile.location.hostId||'local')!==(session.hostId||'local')))state.sideFile=null;
      if(state.sideFile){$('side-file-browser').hidden=true;$('workspace-preview').hidden=false;renderPreview(state.sideFile,true);}else loadSideFiles();
    },
    hide(){side.generation++;},
  };
  // Files opened from chat links keep the session file endpoint, so forked
  // sessions still resolve references against their original directory.
  function fileUrl(file,download=false){
    const query=`file?path=${encodeURIComponent(file.path)}${download?'&download=true':''}`;
    const path=file.location.sessionId?`api/sessions/${file.location.sessionId}/${query}`:`api/locations/${file.location.id}/${query}`;
    return appUrl(path);
  }
  function localPath(href,base){
    if(!href||href.startsWith('#'))return null;
    if(/^file:/i.test(href)){try{const url=new URL(href);return ['','localhost'].includes(url.hostname)?decodeURIComponent(url.pathname):null;}catch{return null;}}
    if(/^[a-z][a-z0-9+.-]*:/i.test(href)||href.startsWith('//'))return null;
    const path=decodeURIComponent(href.split('#')[0]);return path.startsWith('/')?path:base+path;
  }
  function decorate(node,file,side){
    const base=file.path.includes('/')?file.path.slice(0,file.path.lastIndexOf('/')+1):'';
    for(const link of node.querySelectorAll('a')){
      const path=localPath(link.getAttribute('href'),base);
      if(path!==null){link.href='#';link.onclick=event=>{event.preventDefault();openFile(file.location,path,side);};}else if(/^file:/i.test(link.getAttribute('href')||''))link.removeAttribute('href');else{link.target='_blank';link.rel='noopener noreferrer';}
    }
    for(const img of node.querySelectorAll('img')){const path=localPath(img.getAttribute('src'),base);if(path!==null)img.src=fileUrl({...file,path});img.loading='lazy';hooks.imageViewer.decorate(img);}
  }
  function renderPreview(file,side){
    const area=side?$('workspace-preview'):$('workspace-file-detail');area.replaceChildren();
    const header=el('div','workspace-preview-header'),crumbs=el('nav','workspace-preview-path');crumbs.setAttribute('aria-label','File path');crumbs.title=file.path;
    const root=file.location.path.replaceAll('\\','/').replace(/\/$/,''),normalized=file.path.replaceAll('\\','/');
    const relative=normalized.startsWith(root+'/')?normalized.slice(root.length+1):normalized;
    // Session references can point outside the selected directory. Keep those
    // labels intact without offering folder links outside the browser's root.
    const outside=/^(\/|[a-z]:\/)/i.test(relative),segments=outside?[]:relative.split('/').filter(Boolean),filename=outside?file.path:segments.pop();
    renderCrumbs(crumbs,segments.join('/'),path=>{
      if(side)goSideDirectory(path);
      else{fileDetailGeneration++;state.file=null;state.path=path;$('workspace-file-detail').replaceChildren(el('div','workspace-empty','Choose a file to preview.'));hooks.navigate?.('push');loadFiles();}
    },filename);header.append(crumbs);
    const actions=el('div','workspace-preview-actions');const download=el('a','text-button','Download ↓');download.href=fileUrl(file,true);download.download=file.path.split('/').at(-1);actions.append(download);
    if(side){const back=el('button','text-button','← Files');back.onclick=()=>{state.sideFile=null;loadSideFiles();};actions.prepend(back);}header.append(actions);area.append(header);
    const model=hooks.getConfig()?.features?.modelViewer&&isModelPath(file.path);
    if(!model&&file.type?.startsWith('text/')){
      const tabs=el('div','workspace-preview-tabs');for(const [source,label]of [[false,'Preview'],[true,'Source']]){
        const button=el('button','text-button',label);button.setAttribute('aria-pressed',String(file.source===source));button.onclick=()=>{file.source=source;renderPreview(file,side);};tabs.append(button);
      }area.append(tabs);
    }
    const body=el('div','workspace-preview-body markdown');area.append(body);
    if(file.error)body.textContent=file.error;
    else if(file.loading)body.textContent='Loading file…';
    else if(model){
      const frame=el('iframe','model-viewer');frame.title='3D model: '+filename;frame.setAttribute('referrerpolicy','no-referrer');
      frame.src=appUrl('model-viewer-frame.html')+'#'+encodeURIComponent(JSON.stringify({url:fileUrl(file),path:file.path}));body.append(frame);
    }
    else if(file.type?.startsWith('image/')){
      const image=el('img','file-image');image.src=fileUrl(file);image.alt=file.path;hooks.imageViewer.decorate(image);body.append(image);
      const enlarge=el('button','text-button','Enlarge image');enlarge.type='button';enlarge.onclick=()=>image.click();actions.prepend(enlarge);
    }
    else if(file.type?.startsWith('text/')){
      if(!file.source&&file.html){body.innerHTML=file.html;decorate(body,file,side);enhanceMermaid(body,file.mermaidClass);}else body.append(el('pre','workspace-source',file.text.slice(0,100000)));
      hooks.enhanceBlocks?.(body,`workspace:${file.location.id}:${file.path}`,{language:!file.source&&file.html?'':languageForPath(file.path),lineNumbers:file.source||!file.html,raw:file.source||!file.html?file.text:undefined});
      if(file.line&&file.source){
        const code=body.querySelector('pre code');
        if(code){
          // Wrap just the requested source line, retaining highlighted tokens and
          // the code block's exact raw copy buffer.
          const lines=file.text.split('\n'),target=Math.min(file.line,lines.length);
          const start=lines.slice(0,target-1).reduce((n,line)=>n+line.length+1,0),end=start+lines[target-1].length;
          const walker=document.createTreeWalker(code,NodeFilter.SHOW_TEXT),positions=[];let offset=0;
          while(walker.nextNode()){const node=walker.currentNode;positions.push({node,start:offset,end:offset+node.length});offset+=node.length;}
          const first=positions.find(p=>p.end>=start),last=positions.find(p=>p.end>=end);
          if(first&&last){
            const range=document.createRange();range.setStart(first.node,start-first.start);range.setEnd(last.node,end-last.start);
            const marker=el('span','referenced-line');marker.dataset.line=target;marker.setAttribute('aria-label',`Line ${target}`);marker.append(range.extractContents());range.insertNode(marker);
            requestAnimationFrame(()=>{if(marker.isConnected)marker.scrollIntoView({block:'center',behavior:'instant'});});
          }
        }
      }
      const limit=!file.source&&file.html?24000:100000;if(!file.line&&file.text.length>limit)body.append(el('p','field-note','Preview shortened. Download the file to read it in full.'));
    }else body.append(el('p','field-note','Preview is unavailable for this format. Use Download to save it.'));
    const footer=el('div','workspace-preview-footer'),ask=el('button','text-button','Ask about this file ↗');ask.disabled=!!file.error||file.loading;ask.onclick=()=>askAbout(file);footer.append(ask);
    if(!side){const beside=el('button','text-button','Open beside chat');beside.disabled=!!file.error||file.loading;beside.onclick=()=>{const active=hooks.getActive();if(!active){hooks.openCreate({projectId:state.projectId,hostId:file.location.hostId||'local',cwd:file.location.path});return;}if(active.cwd!==file.location.path||(active.hostId||'local')!==(file.location.hostId||'local')){hooks.toast('Choose a session in this directory, or start one with Ask about this file.');return;}state.sideFile=file;showView('sessions');hooks.openPanel('files');};footer.append(beside);}
    area.append(footer);
  }
  async function openFile(location,path,side=false,line=null,{history:pushHistory=true}={}){
    const file={location,path,line,source:!!line,text:'',type:'',loading:true};if(side){state.sideFile=file;$('side-file-browser').hidden=true;$('workspace-preview').hidden=false;}else{fileDetailGeneration++;state.file=file;for(const node of $('file-entries').querySelectorAll('button'))node.classList.toggle('selected',node.dataset.path===path);save();if(pushHistory)hooks.navigate?.('push');}renderPreview(file,side);
    try{
      if(hooks.getConfig()?.features?.modelViewer&&isModelPath(path))return;
      const response=await fetch(fileUrl(file));if(!response.ok)throw new Error(await response.text());
      file.type=response.headers.get('content-type')||'';
      if(file.type.startsWith('text/')){
        file.text=await response.text();
        if(/\.md$/i.test(file.path)){const result=await api('/api/markdown',{method:'POST',body:JSON.stringify({text:file.text.slice(0,24000)})});file.html=result.html;file.mermaidClass=result.mermaidClass;}
      }
    }catch(error){file.error=error.message;}finally{file.loading=false;if((side?state.sideFile:state.file)===file)renderPreview(file,side);}
  }
  function sessionLocation(session){return {id:session.locationId,hostId:session.hostId||'local',path:session.cwd,sessionId:session.id};}
  function openSideFile(session,path,line=null){
    openFile(sessionLocation(session),path,true,line);hooks.openPanel('files');
  }
  let logFileGeneration=0;
  async function openLogFile(session,path,line=null,trigger=document.activeElement){
    const generation=++logFileGeneration,file={location:sessionLocation(session),path};
    const openInFiles=()=>openSideFile(session,path,line);
    const downloadUrl=fileUrl(file,true),url=fileUrl(file);
    if(!line&&isModelPath(path)){
      if(hooks.getConfig()?.features?.modelViewer){
        const dialog=el('dialog','log-model-viewer');dialog.setAttribute('aria-label','3D model viewer');
        const toolbar=el('div','image-toolbar'),name=el('span','log-model-name',path.split('/').at(-1));
        const download=el('a','text-button','Download');download.href=downloadUrl;download.download=name.textContent;
        const files=el('button','text-button','Open in Files'),close=el('button','text-button','×');
        files.type=close.type='button';close.setAttribute('aria-label','Close model viewer');
        const frame=el('iframe','model-viewer');frame.title='3D model: '+name.textContent;frame.setAttribute('referrerpolicy','no-referrer');
        frame.src=appUrl('model-viewer-frame.html')+'#'+encodeURIComponent(JSON.stringify({url,path}));
        const messages=$('messages'),chatTop=messages.scrollTop;
        close.onclick=()=>dialog.close();files.onclick=()=>{dialog.close();openInFiles();};
        dialog.addEventListener('close',()=>{dialog.remove();trigger?.focus({preventScroll:true});messages.scrollTo({top:chatTop,behavior:'instant'});},{once:true});
        toolbar.append(name,download,files,close);dialog.append(toolbar,frame);document.body.append(dialog);dialog.showModal();close.focus();
      }else downloadFile();
      return;
    }
    if(line){openInFiles();return;}
    try{
      // Inspect headers without transferring a potentially large download twice.
      const response=await fetch(url,{method:'HEAD'});
      if(generation!==logFileGeneration||session.id!==hooks.getActive()?.id)return;
      const type=response.headers.get('content-type')||'';
      if(!response.ok||type.startsWith('text/')){openInFiles();return;}
      if(type.startsWith('image/'))hooks.imageViewer.open({url,alt:path,trigger,downloadUrl,openFile:openInFiles});
      else downloadFile();
    }catch(error){hooks.toast(error.message);}
    function downloadFile(){const link=el('a');link.href=downloadUrl;link.download=path.split('/').at(-1);document.body.append(link);link.click();link.remove();}
  }
  function askAbout(file){
    const active=hooks.getActive(),text=`Please read the ${file.location.hostId&&file.location.hostId!=='local'?'':'local '}file ${file.path} and help me understand it.`;
    if(active?.cwd===file.location.path&&(active.hostId||'local')===(file.location.hostId||'local')){hooks.selectSession(active);hooks.appendDraft(text);state.sideFile=file;if(!narrow())hooks.openPanel('files');}
    else{pendingFile={hostId:file.location.hostId||'local',cwd:file.location.path,text,file};hooks.openCreate({projectId:state.projectId,hostId:file.location.hostId||'local',cwd:file.location.path});}
  }
  // A saved definition keeps its harness, even a hidden or retired one.
  function automationOptions(keep){
    const config=hooks.getConfig();if(!config)return;
    const items=config.providers.filter(p=>!p.hidden||p.id===keep).map(p=>[p.id,p.name]);
    if(keep&&!items.some(([id])=>id===keep))items.push([keep,hooks.labels[keep]||keep]);
    const previous=$('automation-provider').value;options($('automation-provider'),items,keep||(items.some(([id])=>id===previous)?previous:items[0]?.[0]));
    projectOptions($('automation-project'),$('automation-project').value);
  }
  function automationHosts(selected='local'){
    const items=[['local','Local'],...(catalog.hosts||[]).filter(h=>h.kind==='remote').map(h=>[h.id,h.name+(h.status!=='connected'?' · Offline':'')])];
    options($('automation-host'),items,selected);
  }
  function automationHostChanged(){
    editorGeneration++;const id=$('automation-host').value,active=hooks.getActive();
    $('automation-directory').value=active?.hostId===id?active.cwd:id==='local'?directory():(catalog.hosts.find(h=>h.id===id)?.roots?.[0]||'');
    $('automation-model').value='';cachedAutomationModels();automationProfiles($('automation-model-provider').value,false);
  }
  // Goose provider profiles enabled on the chosen host. A saved profile that is gone or not enabled
  // there stays selected and marked, so saving reports it instead of silently using the host environment.
  let profileGeneration=0,automationProfileList=[];
  const automationProfile=()=>$('automation-provider').value==='goose'?$('automation-model-provider').value||null:null;
  function automationProfileChanged(){const p=automationProfileList.find(p=>p.id===automationProfile());$('automation-model').placeholder=p?'Profile default · '+p.defaultModel:'Host default';cachedAutomationModels();}
  // Last known list for this harness; Load models asks the harness again.
  function cachedAutomationModels(){
    const known=hooks.modelCatalog.lookup($('automation-provider').value,{hostId:$('automation-host').value||'local',modelProvider:automationProfile()});
    hooks.modelCatalog.fillDatalist($('automation-models'),known?.options);
  }
  async function automationProfiles(selected,keepMissing=true){
    const gen=++profileGeneration,goose=$('automation-provider').value==='goose',select=$('automation-model-provider'),note=$('automation-model-provider-note');
    $('automation-model-provider-field').hidden=!goose;automationProfileList=[];
    select.replaceChildren(new Option('Host environment configuration',''),...(goose&&selected?[new Option('Loading saved provider…',selected)]:[]));select.value=goose&&selected||'';note.textContent='';
    if(!goose){automationProfileChanged();return;}
    select.disabled=true;
    try{
      const result=await api('/api/model-providers?hostId='+encodeURIComponent($('automation-host').value||'local'));if(gen!==profileGeneration)return;
      automationProfileList=result.profiles;const missing=selected&&!automationProfileList.some(p=>p.id===selected)&&keepMissing;
      select.replaceChildren(new Option('Host environment configuration',''),...automationProfileList.map(p=>new Option(`${p.name} · ${p.keyConfigured?'API key stored':'No API key stored'}`,p.id)),...(missing?[new Option('Unavailable profile · choose another',selected)]:[]));
      select.value=automationProfileList.some(p=>p.id===selected)||missing?selected:'';
      note.textContent=missing?'The saved provider profile was deleted or is not enabled on this host. Choose another before saving.':automationProfileList.length?'A profile replaces the host’s Goose environment for runs. Its key is only checked when a run contacts the provider.':'No provider profiles are enabled on this host. Add one in Settings → Model providers, or use the host environment.';
    }catch(error){if(gen===profileGeneration)note.textContent=error.message;}
    finally{if(gen===profileGeneration){select.disabled=$('automation-trigger').value==='scheduledScript';automationProfileChanged();}}
  }
  // Recipe steps being edited. The server derives the run prompt from them; legacy definitions are one step.
  const MAX_STEPS=20;let steps=[];
  const stepsOf=def=>def?.workflow?.steps?.map(step=>step.text)||(def?.prompt?[def.prompt]:['']);
  function renderSteps(focus=null){
    const list=$('automation-steps');list.replaceChildren();
    steps.forEach((text,i)=>{
      const item=el('li','recipe-step'),input=el('textarea'),tools=el('div','recipe-step-tools');
      input.rows=3;input.required=true;input.maxLength=32768;input.value=text;input.placeholder=i?'Then…':'Describe what the agent should do first.';input.setAttribute('aria-label',`Step ${i+1} instructions`);input.oninput=()=>{steps[i]=input.value;};
      const tool=(label,glyph,disabled,action)=>{const button=el('button','icon-button',glyph);button.type='button';button.title=label;button.setAttribute('aria-label',`${label} step ${i+1}`);button.disabled=disabled;button.onclick=action;tools.append(button);};
      tool('Move up','↑',i===0,()=>moveStep(i,-1));tool('Move down','↓',i===steps.length-1,()=>moveStep(i,1));
      tool('Remove','×',steps.length===1,()=>{steps.splice(i,1);renderSteps(Math.min(i,steps.length-1));});
      item.append(el('span','recipe-step-number',String(i+1)),input,tools);list.append(item);
    });
    $('add-automation-step').disabled=steps.length>=MAX_STEPS||$('automation-trigger').value==='scheduledScript'||$('automation-delivery').value==='message'&&$('automation-trigger').value!=='githubReview';
    if(focus!==null)list.querySelectorAll('textarea')[focus]?.focus();
  }
  function moveStep(i,delta){const [step]=steps.splice(i,1);steps.splice(i+delta,0,step);renderSteps(i+delta);}
  // Weekly schedule trigger (A-01). Days are ISO weekdays, 1 = Monday.
  const DAYS=['Mon','Tue','Wed','Thu','Fri','Sat','Sun'];
  const triggerOf=def=>def?.workflow?.trigger||{kind:'manual'};
  const localZone=()=>{try{return Intl.DateTimeFormat().resolvedOptions().timeZone||'UTC';}catch{return 'UTC';}};
  function describeTrigger(trigger,registrations=[]){
    const scheduled=registrations.find(r=>r.kind==='schedule');if(scheduled)return describeTrigger({kind:'schedule',...scheduled.schedule});
    if(trigger.kind==='script')return registrations.length?registrations.map(r=>`${r.host}/${r.repo} · ${r.events.map(event=>event==='pr.review_requested'?'review requested':event==='pr.pushed'?'pushed':event==='pr.commented'?'commented':'assigned to me').join(' or ')}`).join('; '):trigger.script;
    if(trigger.kind==='once')return `Once on ${trigger.at.replace('T',' at ')} (${trigger.timeZone})${trigger.afterRun==='delete'?', then delete it':''}`;
    if(trigger.kind!=='schedule')return 'I click Run now';
    const days=trigger.days.length===7?'Every day':trigger.days.join()==='1,2,3,4,5'?'Weekdays':trigger.days.map(d=>DAYS[d-1]).join(', ');
    return `${days} at ${trigger.at} (${trigger.timeZone})`;
  }
  function deliveryChanged(){
    const message=$('automation-delivery').value==='message',script=['githubReview','scheduledScript'].includes($('automation-trigger').value);
    $('automation-delivery-fields').hidden=script;
    $('automation-recipient-field').hidden=!message;
    $('automation-recipient').required=message&&!script;
    if(message&&!script){$('automation-dialog').querySelector('.dialog-description').textContent='Send a message to an existing session when this automation runs.';$('automation-step-note').textContent='Use one message. It waits in the recipient’s input queue for an available turn.';}
    $('add-automation-step').disabled=steps.length>=MAX_STEPS||$('automation-trigger').value==='scheduledScript'||message&&!script;
  }
  function deliverySteps(){
    if($('automation-delivery').value!=='message')return steps.map(text=>({kind:'agent',text}));
    if(steps.length!==1)throw new Error('Message delivery requires one step. Combine the instructions into a single message.');
    return [{kind:'message',recipient:$('automation-recipient').value.trim(),text:steps[0]}];
  }
  function triggerKindChanged(){const kind=$('automation-trigger').value;$('automation-dialog').querySelector('.dialog-description').textContent=kind==='scheduledScript'?'The schedule, cached PR policy and actions are configured in this script.':kind==='githubReview'?'Fill in the form to generate your automation’s .star file. You can preview and edit it before saving.':'When it starts, an agent session does each step in order.';$('automation-step-note').textContent=kind==='githubReview'?'These instructions and run settings are written into the generated script.':'Every step goes to one agent session as an ordered checklist and runs in a single turn, with the harness’s normal permissions. Steps get no separate status, retries or approval gates.';$('automation-schedule').hidden=!['schedule','once'].includes(kind);$('automation-review-fields').hidden=!['githubReview','scheduledScript'].includes(kind);$('automation-source-panel').hidden=kind==='scheduledScript'?false:$('automation-source-panel').hidden;$('automation-regenerate-script').hidden=kind==='scheduledScript'||!scriptCustomized;$('automation-github-form').hidden=kind==='scheduledScript';$('automation-steps').hidden=$('add-automation-step').hidden=$('automation-step-note').hidden=kind==='scheduledScript';for(const field of $('automation-steps').querySelectorAll('textarea'))field.disabled=kind==='scheduledScript';for(const id of ['automation-review-host','automation-review-repo','automation-review-account'])$(id).required=kind==='githubReview';$('automation-days').hidden=kind!=='schedule';$('automation-date-field').hidden=$('automation-after-run-field').hidden=kind!=='once';deliveryChanged();
    const sourceOnly=kind==='scheduledScript';
    for(const id of ['automation-provider','automation-model','automation-model-provider','automation-project','automation-host','automation-directory','automation-load-models'])$(id).disabled=sourceOnly;
    $('automation-name').readOnly=sourceOnly;
    if(sourceOnly&&!$('automation-source-code').value){
      $('automation-name').value||='Morning PR status';
      const settings={provider:$('automation-provider').value,cwd:$('automation-directory').value,projectId:$('automation-project').value,hostId:$('automation-host').value,title:$('automation-name').value};
      $('automation-source-code').value=`load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "send_message")

SETTINGS = ${JSON.stringify(settings,null,4)}

def morning_status(ctx: WorkflowContext, event: Event) -> list[Action]:
    if ctx.prs["stale"] or not ctx.prs["complete"]:
        return [send_message("orchestrator", "Morning PR status unavailable: " + (ctx.prs.get("error") or "Incomplete PR data"))]
    requests = []
    for row in ctx.prs["rows"]:
        if row["authored"] and not row["pr"].get("draft") and row.get("sessions"):
            requests.append(row["pr"]["url"] + "\\nSessions: " + ", ".join([session["uri"] for session in row["sessions"]]))
    return [send_message("orchestrator", "Request status reports for these PRs: progress, blockers, who we are waiting on, and next action. Collect replies and summarize.\\n\\n" + "\\n\\n".join(requests))] if requests else []

agent.register_schedule(
    morning_status,
    at = "08:00",
    time_zone = ${JSON.stringify(localZone())},
    days = [1, 2, 3, 4, 5],
    host = "github.com",
    account = "YOUR_GITHUB_LOGIN",
    refresh_github_if_stale = True,
    missed = "runOnce",
    settings = SETTINGS,
    instructions = "Request morning status reports for my open PRs with existing sessions.",
)
`;
      scriptCustomized=true;scriptNote();
    }
  }
  function scheduleFields(trigger){
    const scheduled=trigger.kind==='schedule',once=trigger.kind==='once',timed=scheduled||once;$('automation-trigger').value=trigger.kind;
    if(trigger.kind==='script')$('automation-trigger').value='githubReview';
    $('automation-review-host').value='github.com';$('automation-review-repo').value='';$('automation-review-account').value='';$('automation-review-assigned').checked=$('automation-review-requested').checked=true;$('automation-review-commented').checked=$('automation-review-pushed').checked=$('automation-review-existing').checked=false;
    const tomorrow=new Date(Date.now()+86400000),pad=n=>String(n).padStart(2,'0');
    $('automation-date').value=once?trigger.at.slice(0,10):`${tomorrow.getFullYear()}-${pad(tomorrow.getMonth()+1)}-${pad(tomorrow.getDate())}`;$('automation-after-run').value=once?trigger.afterRun||'complete':'complete';
    $('automation-at').value=scheduled?trigger.at:once?trigger.at.slice(11):'09:00';$('automation-time-zone').value=timed?trigger.timeZone:localZone();$('automation-missed').value=timed?trigger.missed||'skip':'skip';triggerKindChanged();
    const days=scheduled?trigger.days:[1,2,3,4,5];for(const box of $('automation-days').querySelectorAll('input'))box.checked=days.includes(Number(box.value));
    const zones=$('automation-time-zones');if(!zones.children.length){let names=[];try{names=Intl.supportedValuesOf('timeZone');}catch{}for(const name of new Set(['UTC',...names])){const node=el('option');node.value=name;zones.append(node);}}
  }
  function triggerInput(){
    const kind=$('automation-trigger').value;if(kind==='manual')return {kind};
    if(kind==='githubReview')return null;
    if(kind==='once')return {kind,at:`${$('automation-date').value}T${$('automation-at').value}`,timeZone:$('automation-time-zone').value,missed:$('automation-missed').value,afterRun:$('automation-after-run').value};
    return {kind:'schedule',at:$('automation-at').value,timeZone:$('automation-time-zone').value,days:[...$('automation-days').querySelectorAll('input:checked')].map(box=>Number(box.value)),missed:$('automation-missed').value};
  }
  function recipeView(def){
    const box=el('div','automation-recipe-view'),when=el('p','recipe-row'),then=el('p','recipe-row'),list=el('ol','recipe-steps'),texts=stepsOf(def).filter(Boolean);
    when.append(el('span','recipe-word','When'),el('span','recipe-trigger',describeTrigger(triggerOf(def),def.registrations||[])));
    then.append(el('span','recipe-word','Do'),el('span','field-note',triggerOf(def).kind==='script'?(texts.length?'instructions supplied to the script':'Starlark script handler'):def?.workflow?.steps?.[0]?.kind==='message'?`Send to ${def.workflow.steps[0].recipient}`:texts.length>1?`${texts.length} steps in order, in one agent turn`:'1 step'));
    for(const text of texts)list.append(el('li','automation-instructions',text));
    box.append(when,then);if(list.children.length)box.append(list);return box;
  }
  let scriptCustomized=false,scriptFilename=null,scriptLoading=false,scriptEditorToken=0,scriptSettings=null,scriptFormName='',importFilename=null;
  function reviewForm(){return {host:$('automation-review-host').value.trim(),repo:$('automation-review-repo').value.trim(),account:$('automation-review-account').value.trim(),assigned:$('automation-review-assigned').checked,reviewRequested:$('automation-review-requested').checked,pushed:$('automation-review-pushed').checked,commented:$('automation-review-commented').checked,includeExisting:$('automation-review-existing').checked,settings:{...(scriptSettings||{}),provider:$('automation-provider').value,model:$('automation-model').value||null,modelProvider:automationProfile()||null,projectId:$('automation-project').value,hostId:$('automation-host').value,cwd:$('automation-directory').value,title:scriptSettings&&$('automation-name').value===scriptFormName?scriptSettings.title:$('automation-name').value},steps:steps.map(text=>({kind:'agent',text}))};}
  function scriptNote(){ $('automation-source-name').textContent=scriptFilename||'A new automation .star file will be created on save.';$('automation-source-note').textContent=$('automation-trigger').value==='scheduledScript'?($('automation-source-code').value.includes('YOUR_GITHUB_LOGIN')?'Edit the schedule, GitHub account, name and run settings in this source. Replace YOUR_GITHUB_LOGIN before saving.':'Edit the schedule, script actions (including exec), name and settings in this source.'):scriptCustomized?'Custom script: saved as written. Form changes will not replace it.':'Generated from this form. Saving regenerates this preview from the current values.';$('automation-regenerate-script').hidden=!scriptCustomized||$('automation-trigger').value==='scheduledScript'; }
  async function generateScript(){const form=JSON.stringify(reviewForm()),token=scriptEditorToken,before=$('automation-source-code').value;const result=await api('/api/automations/preview-script',{method:'POST',body:form});if(token!==scriptEditorToken||form!==JSON.stringify(reviewForm())||before!==$('automation-source-code').value)throw new Error('The form or script changed while generating; preview again.');$('automation-source-code').value=result.source;scriptCustomized=false;scriptNote();return result.source;}
  function applyScriptFile(result,def,showSource){
    scriptFilename=result.name;scriptCustomized=!result.generated;$('automation-source-code').value=result.source;
    if(result.form){const form=result.form,settings=form.settings;scriptSettings=settings;scriptFormName=$('automation-name').value;
      $('automation-review-host').value=form.host;$('automation-review-repo').value=form.repo;$('automation-review-account').value=form.account;$('automation-review-assigned').checked=form.assigned;$('automation-review-requested').checked=form.reviewRequested;$('automation-review-pushed').checked=!!form.pushed;$('automation-review-commented').checked=!!form.commented;$('automation-review-existing').checked=form.includeExisting;
      steps=form.steps.map(step=>step.text);renderSteps();automationOptions(settings.provider);automationHosts(settings.hostId);$('automation-project').value=settings.projectId;$('automation-directory').value=settings.cwd;$('automation-model').value=settings.model||'';automationProfiles(settings.modelProvider||'');
    }
    if(result.schedule){const settings=result.settings;scriptCustomized=true;$('automation-trigger').value='scheduledScript';automationOptions(settings.provider);automationHosts(settings.hostId);$('automation-project').value=settings.projectId;$('automation-directory').value=settings.cwd;$('automation-model').value=settings.model||'';triggerKindChanged();}
    scriptNote();$('automation-source-panel').hidden=!(showSource||scriptCustomized);
    if(result.error)$('automation-error').textContent=result.error;
  }
  async function loadAutomationScript(def,generation,showSource){scriptLoading=true;$('save-automation').disabled=true;
    try{const result=await api(`/api/automations/${def.id}/script`);if(generation!==scriptEditorToken)return;applyScriptFile(result,def,showSource);}
    catch(error){if(generation===scriptEditorToken)$('automation-error').textContent=error.message;}finally{if(generation===scriptEditorToken){scriptLoading=false;$('save-automation').disabled=false;}}
  }
  $('import-automation').onclick=()=>$('import-automation-file').click();
  $('import-automation-file').onchange=async()=>{const file=$('import-automation-file').files[0];if(!file)return;$('import-automation-file').value='';
    try{const source=await file.text(),result=await api('/api/automations/inspect-script',{method:'POST',body:JSON.stringify({name:file.name,source})});
      automationEditor();$('automation-trigger').value='githubReview';triggerKindChanged();$('automation-name').value=(result.form?.settings||result.settings)?.title||file.name.replace(/\.star$/,'');$('automation-enabled').checked=false;importFilename=file.name;applyScriptFile(result,null,true);
    }catch(error){hooks.toast(error.message);}
  };
  $('automation-source-code').oninput=()=>{scriptCustomized=true;scriptNote();};
  $('automation-preview-script').onclick=async()=>{try{if(!scriptCustomized)await generateScript();$('automation-source-panel').hidden=false;$('automation-source-code').scrollIntoView({block:'nearest'});}catch(error){$('automation-error').textContent=error.message;}};
  $('automation-regenerate-script').onclick=async()=>{try{await generateScript();}catch(error){$('automation-error').textContent=error.message;}};
  $('automation-download-script').onclick=async()=>{try{if(!scriptCustomized&&$('automation-trigger').value!=='scheduledScript')await generateScript();const blob=new Blob([$('automation-source-code').value],{type:'text/plain;charset=utf-8'}),url=URL.createObjectURL(blob),link=document.createElement('a');link.href=url;link.download=scriptFilename||'github_review.star';link.click();setTimeout(()=>URL.revokeObjectURL(url),1000);}catch(error){$('automation-error').textContent=error.message;}};
  function automationEditor(def=null,showSource=false){
    editorGeneration++;const generation=++scriptEditorToken;scriptLoading=false;scriptCustomized=false;scriptSettings=null;scriptFormName='';importFilename=null;scriptFilename=null;$('automation-source-code').value='';$('automation-source-panel').hidden=true;editing=def?.id||null;automationOptions(def?.provider);automationHosts(def?.hostId||hooks.getActive()?.hostId||'local');$('automation-dialog-title').textContent=def?'Edit automation':'New automation';
    $('automation-name').value=def?.name||'';$('automation-model').value=def?.model||'';
    $('automation-project').value=def?.projectId||state.projectId||'';$('automation-directory').value=def?.cwd||(hooks.getActive()?.hostId===$('automation-host').value?hooks.getActive().cwd:$('automation-host').value==='local'?directory():catalog.hosts.find(h=>h.id===$('automation-host').value)?.roots?.[0]||'');steps=stepsOf(def);if(!steps.length)steps=[''];$('automation-delivery').value=def?.workflow?.steps?.[0]?.kind==='message'?'message':'agent';$('automation-recipient').value=def?.workflow?.steps?.[0]?.recipient||'orchestrator';renderSteps();scheduleFields(triggerOf(def));$('automation-enabled').checked=def?.enabled??true;automationProfiles(def?.modelProvider||'');
    $('delete-automation').hidden=!def;$('automation-error').textContent='';cachedAutomationModels();hooks.modelCatalog.refresh().then(()=>{if($('automation-dialog').open)cachedAutomationModels();});$('automation-load-models').disabled=false;$('automation-dialog').showModal();
    if(triggerOf(def).kind==='script')loadAutomationScript(def,generation,showSource);
  }
  async function loadAutomations({history:syncHistory=false}={}){
    const gen=++automationGeneration;
    try{const list=await api('/api/automations');if(gen!==automationGeneration)return;definitions=list;renderAutomations({history:syncHistory});}
    catch(error){if(gen===automationGeneration)$('automation-list').replaceChildren(el('p','error-text',error.message));}
  }
  function visibleDefinitions(){return definitions;}
  function renderAutomations({history:syncHistory=false}={}){
    const list=$('automation-list');list.replaceChildren();const visible=visibleDefinitions();const prevId=state.automationId;
    if(!visible.some(d=>d.id===state.automationId))state.automationId=visible[0]?.id||null;
    for(const def of visible){const button=el('button','automation-item'+(def.id===state.automationId?' selected':''));button.append(el('strong','',def.name),el('small','',`${hooks.labels[def.provider]||'Script'} · ${def.completed?'Completed':def.enabled?{schedule:'Scheduled',once:'Once',script:'Script trigger'}[triggerOf(def).kind]||'Manual':'Paused'} · ${triggerOf(def).kind==='script'?(def.registrations?.length||1)+' trigger(s)':stepsOf(def).length===1?'1 step':stepsOf(def).length+' steps'}`));button.onclick=()=>{if(state.automationId===def.id)return;state.automationId=def.id;save();renderAutomations({history:false});hooks.navigate?.('push');};list.append(button);}
    if(!visible.length)list.append(el('p','field-note','No automations in this project yet.'));
    const def=visible.find(d=>d.id===state.automationId);renderAutomation(def);if(def)loadRuns(def.id);
    if(syncHistory&&state.automationId!==prevId){save();hooks.navigate?.('replace');}
  }
  function renderAutomation(def){
    const area=$('automation-detail');area.replaceChildren();if(!def){area.append(el('div','workspace-empty','Save repeatable instructions, then start a manual run.'));return;}
    const header=el('div','automation-detail-header'),titles=el('div');const kind=triggerOf(def).kind,scheduled=kind!=='manual';titles.append(el('div','workspace-eyebrow',{schedule:'SCHEDULED AUTOMATION',once:'ONE-TIME AUTOMATION',script:'SCRIPT AUTOMATION'}[kind]||'MANUAL AUTOMATION'),el('h1','',def.name));
    const actions=el('div','workspace-action-row'),edit=el('button','text-button','Edit'),run=el('button','primary','Run now ↗');edit.onclick=()=>automationEditor(def);run.id='run-automation';run.hidden=kind==='script'&&!def.scriptSchedule;run.disabled=!def.enabled||runStarting;run.onclick=()=>runAutomation(def);actions.append(edit,run);if(kind==='script'){const source=el('button','text-button','View .star');source.onclick=()=>automationEditor(def,true);actions.append(source);}header.append(titles,actions);area.append(header);
    const details=el('div','automation-execution');details.append(el('p','',`${hooks.labels[def.provider]||'Script'} · ${def.model||'Host default'} · ${catalog.hosts.find(h=>h.id===def.hostId)?.name||def.hostId||'Local'}`));
    if(def.modelProvider){const status=def.modelProviderStatus||{};details.append(status.available?el('p','field-note',`Model provider: ${status.name} · ${status.keyConfigured?'API key stored (checked when a run contacts the provider)':'No API key stored'}`):el('p','error-text',`Model provider unavailable: ${status.detail||'unknown profile'}. Runs will not start until you choose another.`));}
    if(def.createdBy)details.append(el('p','field-note',`Created by agent: ${def.createdBy.title}. Unattended runs need its current Manage automations and Start sessions grants; GitHub review triggers also need Prompt sessions.`));details.append(el('p','field-note',def.cwd),el('span','automation-badge',def.completed?'Completed '+new Date(def.completed).toLocaleString():!def.enabled?'Paused':!scheduled?'Manual trigger':kind==='script'&&!def.scriptSchedule?'Watching script trigger':def.nextRun?'Next run '+new Date(def.nextRun).toLocaleString():'No upcoming run'));if(def.scriptError)details.append(el('p','error-text',def.scriptError));if(kind==='script'&&def.githubPolling?.error)details.append(el('p','error-text',def.githubPolling.error));area.append(details);
    area.append(el('h2','','Recipe'),recipeView(def),el('h2','','Recent runs'));
    const rows=el('div');rows.id='automation-runs';rows.append(el('p','field-note','Loading runs…'));area.append(rows);
  }
  async function openRunLog(automationId,run,label){
    const token=++logGeneration;
    const statusLabel=({waiting:'Needs approval',delivered:'Delivered',delivery_pending:'Delivery pending',delivery_failed:'Delivery failed'})[run.status]||run.status;
    $('automation-log-title').textContent=`${label} log`;
    $('automation-log-meta').textContent=`${new Date(run.scheduledFor||run.created).toLocaleString()} · ${statusLabel}`;
    const base=`/api/automations/${encodeURIComponent(automationId)}/runs/${encodeURIComponent(run.id)}/log`;
    $('automation-log-raw').href=appUrl(`${base}?format=text`);
    $('automation-log-download').href=appUrl(`${base}?download=true`);
    $('automation-log-body').textContent='Loading log…';
    $('automation-log-error').textContent='';
    $('automation-log-dialog').showModal();
    try{
      const result=await api(base);
      if(token!==logGeneration||!$('automation-log-dialog').open)return;
      $('automation-log-body').textContent=result.text||'No log entries recorded for this run.';
    }catch(error){
      if(token!==logGeneration||!$('automation-log-dialog').open)return;
      $('automation-log-body').textContent='';
      $('automation-log-error').textContent=error.message;
    }
  }
  async function loadRuns(id){
    try{const result=await api(`/api/automations/${id}/runs`);if(state.automationId!==id||!$('automation-runs'))return;runs=result;
      const area=$('automation-runs');area.replaceChildren();
      for(const run of runs){
        const row=el('div','automation-run'+(run.sessionId?' clickable':''));
        const open=el('button','automation-run-open');open.type='button';open.disabled=!run.sessionId;
        const label=run.scheduledFor?'Scheduled run':run.id?.startsWith('event:')?(definitions.find(d=>d.id===id)?.scriptSchedule?'Scheduled script':'GitHub review request'):'Manual run';
        const title=el('span');title.append(el('strong','',label),el('small','',new Date(run.scheduledFor||run.created).toLocaleString()));if(run.detail)title.append(el('small','',run.detail));
        open.append(title);
        const actions=el('span','automation-run-actions');
        actions.append(el('span','run-status '+run.status,({waiting:'Needs approval',delivered:'Delivered',delivery_pending:'Delivery pending',delivery_failed:'Delivery failed'})[run.status]||run.status));
        const logBtn=el('button','text-button automation-run-log','Log');logBtn.type='button';logBtn.title='View isolated run log';logBtn.setAttribute('aria-label',`View log for ${label}`);
        logBtn.onclick=event=>{event.stopPropagation();openRunLog(id,run,label);};
        actions.append(logBtn);
        const openSession=async()=>{if(!run.sessionId)return;try{const snapshot=await api('/api/sessions/'+run.sessionId);hooks.selectSession(snapshot.session);}catch(error){hooks.toast(error.message);}};
        open.onclick=openSession;
        row.onclick=event=>{if(run.sessionId&&!event.target.closest('.automation-run-log'))openSession();};
        row.append(open,actions);area.append(row);
      }
      if(!runs.length)area.append(el('p','field-note',triggerOf(definitions.find(d=>d.id===id)).kind==='script'?'No script events observed yet.':'No runs yet. Run now starts a new agent session.'));
      const button=$('run-automation');if(button)button.disabled=runStarting||!definitions.find(d=>d.id===id)?.enabled||runs.some(r=>['starting','resuming','running','waiting','cancelling','configuring'].includes(r.status));
    }catch(error){if(state.automationId===id&&$('automation-runs'))$('automation-runs').textContent=error.message;}
  }
  async function runAutomation(def){
    if(runStarting)return;runStarting=true;$('run-automation').disabled=true;
    pendingRuns[def.id]??=hooks.uuid();sessionStorage.setItem('agentworks-pending-runs',JSON.stringify(pendingRuns));
    try{const result=await api(`/api/automations/${def.id}/run`,{method:'POST',body:JSON.stringify({requestId:pendingRuns[def.id]})});delete pendingRuns[def.id];sessionStorage.setItem('agentworks-pending-runs',JSON.stringify(pendingRuns));await hooks.refreshSessions();if(result.session)hooks.selectSession(result.session);else{hooks.toast('Scheduled script queued');loadRuns(def.id);}}
    catch(error){if(error.status===410){delete pendingRuns[def.id];sessionStorage.setItem('agentworks-pending-runs',JSON.stringify(pendingRuns));}hooks.toast(error.message);}finally{runStarting=false;if(state.view==='automations')loadRuns(def.id);}
  }
  function sessionSelected(session){
    if(session.locationId&&!catalog.locations.some(l=>l.id===session.locationId))catalog.locations.push({id:session.locationId,hostId:session.hostId||'local',path:session.cwd});
    const project=catalog.projects.find(p=>p.id===session.projectId);if(project&&!project.locationIds?.includes(session.locationId))(project.locationIds??=[]).push(session.locationId);
    if(state.locationKey!==session.locationId)resetFiles();
    state.projectId=session.projectId||null;state.locationKey=session.locationId;contextControls();showView('sessions',{history:false});
    if(state.sideFile&&(state.sideFile.location.path!==session.cwd||(state.sideFile.location.hostId||'local')!==(session.hostId||'local')))state.sideFile=null;
    const source=$('automation-source');source.hidden=!session.automation;source.textContent=session.automation?'Automation · '+session.automation.name:'';
    if(pendingFile?.cwd===session.cwd&&pendingFile.hostId===(session.hostId||'local')){const pending=pendingFile;pendingFile=null;hooks.appendDraft(pending.text);state.sideFile=pending.file;if(!narrow())hooks.openPanel('files');}
  }
  // Below this width the side panel replaces the chat rather than sitting beside it.
  const narrow=()=>matchMedia('(max-width:800px)').matches;
  function openAutomation(id,projectId,{history:pushHistory=true}={}){if(projectId!==undefined){state.projectId=projectId||null;contextControls();}state.automationId=id;showView('automations',{history:pushHistory});}
  // On phones the Sessions tab is the full-screen session browser.
  $('nav-sessions').onclick=()=>{if(matchMedia('(max-width:650px)').matches&&hooks.openBrowser)hooks.openBrowser();else{showView('sessions');if(matchMedia('(max-width:650px)').matches)document.body.classList.add('menu-open');}};$('nav-files').onclick=()=>showView('files');$('nav-automations').onclick=()=>showView('automations');$('nav-github').onclick=()=>showView('github');$('nav-settings').onclick=()=>hooks.openSettings();
  $('workspace-project').onchange=()=>{contextGeneration++;state.projectId=$('workspace-project').value||null;state.locationKey='';contextControls();resetFiles();save();
    if(state.view==='sessions'){const session=sessions.find(s=>(s.projectId||null)===state.projectId);if(session)hooks.selectSession(session);else hooks.overview();}
    else if(state.view==='files'){hooks.navigate?.('push');loadFiles();}else{hooks.navigate?.('push');loadAutomations({history:true});}
  };
  $('workspace-location').onchange=()=>{contextGeneration++;state.locationKey=$('workspace-location').value;resetFiles();save();
    if(state.view==='sessions'){const session=sessions.find(s=>s.cwd===directory()&&(s.projectId||null)===state.projectId);if(session)hooks.selectSession(session);else hooks.overview();}else if(state.view==='files'){hooks.navigate?.('push');loadFiles();}
  };
  function locationHostChanged(useDefault=false){
    const hostId=$('location-host').value||'local';
    const host=hostId==='local'?null:(catalog.hosts||[]).find(h=>h.id===hostId);
    const roots=hostId==='local'?(hooks.getConfig()?.roots||[]):(host?.roots||[]);
    $('location-roots').replaceChildren(...roots.map(r=>{const o=el('option');o.value=r;return o;}));
    $('location-roots-note').textContent=hostId==='local'
      ?'Must be inside an allowed root. Add roots in Settings if needed.'
      :roots.length?`Must be inside a working directory on ${host.name}: ${roots.join(', ')}`
        :`Add working directories for ${host?.name||'this host'} in Hosts settings first.`;
    if(useDefault)$('location-path').value=hostId===locationHost()?directory():(roots[0]||'');
  }
  $('location-host').onchange=()=>locationHostChanged(true);
  $('add-location').onclick=()=>{hostOptions($('location-host'),locationHost());locationHostChanged(false);$('location-path').value=directory();$('location-error').textContent='';$('location-dialog').showModal();};
  $('dismiss-location').onclick=()=>$('location-dialog').close();$('location-form').onsubmit=async event=>{event.preventDefault();$('save-location').disabled=true;
    const hostId=$('location-host').value||'local';
    try{const location=await api('/api/locations',{method:'POST',body:JSON.stringify({cwd:$('location-path').value,projectId:state.projectId,...(hostId!=='local'?{hostId}:{})})});await hooks.refreshSessions();state.locationKey=location.id;contextControls();resetFiles();$('location-dialog').close();showView('files');}
    catch(error){$('location-error').textContent=error.message;}finally{$('save-location').disabled=false;}
  };
  $('refresh-files').onclick=loadFiles;
  // Both file browsers share the hidden-files flag, so the two checkboxes stay in step.
  const setHiddenFiles=checked=>{state.hidden=checked;$('files-hidden').checked=checked;$('side-files-hidden').checked=checked;};
  $('files-hidden').onchange=()=>{setHiddenFiles($('files-hidden').checked);loadFiles();};
  $('side-files-hidden').onchange=()=>{setHiddenFiles($('side-files-hidden').checked);loadSideFiles();};
  $('automation-source').onclick=()=>{const origin=hooks.getActive()?.automation;if(origin)openAutomation(origin.automationId);};
  $('new-automation').onclick=()=>automationEditor();$('dismiss-automation').onclick=()=>$('automation-dialog').close();$('dismiss-automation-log').onclick=()=>$('automation-log-dialog').close();
  $('add-automation-step').onclick=()=>{if(steps.length>=MAX_STEPS)return;steps.push('');renderSteps(steps.length-1);};
  $('automation-host').onchange=automationHostChanged;
  $('automation-trigger').onchange=triggerKindChanged;
  $('automation-delivery').onchange=triggerKindChanged;
  $('automation-provider').onchange=()=>{editorGeneration++;$('automation-model').value='';cachedAutomationModels();automationProfiles('');};
  $('automation-model-provider').onchange=()=>{editorGeneration++;cachedAutomationModels();automationProfileChanged();};$('automation-directory').oninput=()=>{editorGeneration++;};
  $('automation-load-models').onclick=async()=>{const token=editorGeneration;const button=$('automation-load-models');button.disabled=true;$('automation-error').textContent='';
    try{const result=await hooks.modelCatalog.discover({provider:$('automation-provider').value,modelProvider:automationProfile(),cwd:$('automation-directory').value,...($('automation-host').value!=='local'?{hostId:$('automation-host').value}:{})});if(token!==editorGeneration)return;hooks.modelCatalog.fillDatalist($('automation-models'),result.options);}
    catch(error){if(token===editorGeneration)$('automation-error').textContent=error.message;}finally{button.disabled=false;}
  };
  $('automation-form').onsubmit=async event=>{event.preventDefault();$('save-automation').disabled=true;$('automation-error').textContent='';
    try{if(scriptLoading)throw new Error('The saved script is still loading');const source=['githubReview','scheduledScript'].includes($('automation-trigger').value)?(scriptCustomized||$('automation-trigger').value==='scheduledScript'?$('automation-source-code').value:await generateScript()):null;const body=source!==null?{name:$('automation-name').value,enabled:$('automation-enabled').checked,source,...(importFilename?{scriptName:importFilename}:{})}:{name:$('automation-name').value,provider:$('automation-provider').value,model:$('automation-model').value||null,...(automationProfile()?{modelProvider:automationProfile()}:{}),projectId:$('automation-project').value||null,...($('automation-host').value!=='local'?{hostId:$('automation-host').value}:{}),cwd:$('automation-directory').value,workflow:{version:1,trigger:triggerInput(),steps:deliverySteps()},enabled:$('automation-enabled').checked};const def=await api(editing?'/api/automations/'+editing:'/api/automations',{method:editing?'PUT':'POST',body:JSON.stringify(body)});state.projectId=def.projectId;state.locationKey=def.locationId;state.automationId=def.id;await hooks.refreshSessions();$('automation-dialog').close();showView('automations');}
    catch(error){$('automation-error').textContent=error.message;}finally{$('save-automation').disabled=false;}
  };
  $('delete-automation').onclick=async()=>{if(!editing||!confirm('Delete this automation and its script? Existing sessions and run history will remain.'))return;try{await api('/api/automations/'+editing,{method:'DELETE'});$('automation-dialog').close();loadAutomations();}catch(error){$('automation-error').textContent=error.message;}};
  return {
    sync(next,list){catalog=next;sessions=list;contextControls();if(state.view==='automations')loadAutomations({history:false});},
    view(){return state.view;},
    routeState(){return {view:state.view,projectId:state.projectId,locationKey:state.locationKey,path:state.path,filePath:state.file?.path||null,automationId:state.automationId};},
    restoreContext({projectId,locationKey}={}){const changed=(projectId||null)!==state.projectId||(locationKey||'')!==state.locationKey;if(projectId!==undefined)state.projectId=projectId||null;if(locationKey!==undefined)state.locationKey=locationKey||'';if(changed){contextControls();save();}},
    restoreFromHistory(entry){
      const projectChanged=(entry.projectId||null)!==state.projectId;
      const locationChanged=(entry.locationKey||'')!==state.locationKey;
      const pathChanged=(entry.path||'')!==state.path;
      const viewChanged=entry.view!==state.view;
      if('projectId' in entry)state.projectId=entry.projectId||null;
      if('locationKey' in entry)state.locationKey=entry.locationKey||'';
      if(projectChanged||locationChanged)contextControls();
      if(entry.view==='files'){
        const nextPath=entry.path||'';
        const nextFile=entry.filePath||null;
        const needListing=viewChanged||projectChanged||locationChanged||pathChanged||!$('file-entries').children.length;
        state.path=nextPath;
        if(!nextFile){
          fileDetailGeneration++;
          state.file=null;
          $('workspace-file-detail').replaceChildren(el('div','workspace-empty','Choose a file to preview.'));
          for(const node of $('file-entries').querySelectorAll('button'))node.classList.remove('selected');
        }
        showView('files',{history:false,load:false});
        if(needListing)loadFiles({history:false});
        if(nextFile){
          const detailGen=++fileDetailGeneration,expected=directory();
          ensureLocation({history:false}).then(location=>{
            if(detailGen===fileDetailGeneration&&state.view==='files'&&directory()===expected)openFile(location,nextFile,false,null,{history:false});
          }).catch(()=>{});
        }else save();
        return;
      }
      if(entry.view==='automations'){
        if('automationId' in entry)state.automationId=entry.automationId||null;
        showView('automations',{history:false,load:false});
        if(definitions.length&&!viewChanged&&!projectChanged)renderAutomations({history:false});
        loadAutomations({history:false});save();return;
      }
      showView(entry.view,{history:false,load:false});
    },
    selectedPr:()=>githubBrowser.selectedPr(),
    sessionSelected,showView,sideFiles,openAutomation,githubContext:githubBrowser.context,
    openSideFile,openLogFile,
    context(){return {projectId:state.projectId,cwd:directory()};},
    restoreView(){if(initial.view&&initial.view!=='sessions'){state.projectId=initial.projectId||null;state.locationKey=initial.locationKey||'';state.path=initial.path||'';contextControls();showView(initial.view,{history:false,load:initial.view!=='files'||!initial.filePath});if(initial.view==='files'&&initial.filePath){loadFiles({history:false});const detailGen=++fileDetailGeneration,expected=directory();ensureLocation({history:false}).then(location=>{if(detailGen===fileDetailGeneration&&state.view==='files'&&directory()===expected&&!state.file)openFile(location,initial.filePath,false,null,{history:false});}).catch(()=>{});}}},
    rootsChanged(){contextControls();if(state.view==='files')loadFiles({history:false});},
  };
}
