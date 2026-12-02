// Root-to-current crumbs for canonical server paths. Windows hosts answer with
// `\` (including `C:\` and `\\?\C:\` roots); POSIX hosts with `/`. Each crumb's
// path extends the root with the host's own separator.
export function breadcrumbs(root,path){
  const sep=root.includes('\\')&&!root.includes('/')?'\\':'/';
  const base=root.endsWith(sep)?root:root+sep;
  const crumbs=[[root,root]];
  if(!path.startsWith(base))return crumbs;
  const parts=path.slice(base.length).split(/[\\/]/).filter(Boolean);
  parts.forEach((name,i)=>crumbs.push([name,base+parts.slice(0,i+1).join(sep)]));
  return crumbs;
}
// Folder picker for project and session directories. The server lists and
// creates folders only beneath the host's allowed roots; paths shown here are
// the server's canonical answers, never trusted browser input.
export function setupDirectoryPicker({$,api}) {
  let state=null,generation=0;
  // scope 'home' browses beneath the host's home directory, for choosing allowed roots.
  const query=(hostId,path,scope)=>`/api/directories?${new URLSearchParams({...(hostId!=='local'?{hostId}:{}),...(path?{path}:{}),...(scope==='home'?{scope}:{})})}`;
  function render(listing){
    const at=listing.path;state.path=at;state.root=listing.root;
    const crumbs=$('directory-picker-crumbs');crumbs.replaceChildren();
    const crumb=(label,path)=>{const b=document.createElement('button');b.type='button';b.className='text-button';b.textContent=label;b.onclick=()=>load(path);crumbs.append(b);};
    if(state.scope!=='home')crumb('Allowed roots',null);
    if(at){
      for(const [label,path] of breadcrumbs(listing.root,at))crumb(label,path);
      crumbs.lastElementChild.setAttribute('aria-current','location');
    }
    const list=$('directory-picker-list');list.replaceChildren();
    if(listing.parent){const up=document.createElement('li');const b=document.createElement('button');b.type='button';b.textContent='↑ Up';b.onclick=()=>load(listing.parent);up.append(b);list.append(up);}
    for(const entry of listing.entries){
      const item=document.createElement('li'),b=document.createElement('button');
      b.type='button';b.textContent=(at?'':'⌂ ')+entry.name;b.title=entry.path;b.onclick=()=>load(entry.path);
      item.append(b);list.append(item);
    }
    $('directory-picker-note').textContent=!at?(listing.entries.length?'Open an allowed root to choose or create a folder inside it.':'No allowed roots exist on this host. Add them in Settings (local) or in the host’s working directories.'):listing.entries.length?(listing.truncated?'Showing the first folders only.':''):'No folders here yet.';
    $('directory-picker-current').textContent=at||'';
    $('directory-picker-select').disabled=!at;$('directory-picker-create').disabled=!at;$('directory-picker-name').disabled=!at;
  }
  async function load(path){
    // Actions wait for the listing so they never apply to the previous folder.
    const gen=++generation;$('directory-picker-error').textContent='';
    $('directory-picker-select').disabled=true;$('directory-picker-create').disabled=true;
    try{const listing=await api(query(state.hostId,path,state.scope));if(gen===generation&&state)render(listing);}
    catch(error){
      if(gen!==generation||!state)return;if(path&&path===state.start){state.start=null;return load(null);}
      $('directory-picker-error').textContent=error.message;$('directory-picker-select').disabled=!state.path;$('directory-picker-create').disabled=!state.path;
    }
  }
  // Resolves to the chosen canonical path, or null when dismissed.
  function pick({hostId='local',hostName='Local',start='',scope='roots'}={}){
    state?.resolve(null);
    return new Promise(resolve=>{
      state={hostId,scope,start:start||null,path:null,root:null,resolve};
      $('directory-picker-host').textContent=scope==='home'?`Folders on ${hostName}, inside its home directory.`:`Folders on ${hostName}. Only folders inside allowed roots are shown.`;
      $('directory-picker-name').value='';$('directory-picker-list').replaceChildren();
      $('directory-picker-select').disabled=true;$('directory-picker-create').disabled=true;
      $('directory-picker-dialog').showModal();load(state.start);
    });
  }
  function finish(path){const current=state;state=null;generation++;$('directory-picker-dialog').close();current?.resolve(path);}
  $('directory-picker-select').onclick=()=>state?.path&&finish(state.path);
  $('dismiss-directory-picker').onclick=()=>finish(null);
  $('directory-picker-dialog').addEventListener('cancel',event=>{event.preventDefault();finish(null);});
  $('directory-picker-form').onsubmit=event=>{event.preventDefault();$('directory-picker-create').click();};
  $('directory-picker-create').onclick=async()=>{
    const name=$('directory-picker-name').value.trim();if(!state?.path||!name)return;
    const button=$('directory-picker-create');button.disabled=true;$('directory-picker-error').textContent='';
    try{
      const created=await api('/api/directories',{method:'POST',body:JSON.stringify({...(state.hostId!=='local'?{hostId:state.hostId}:{}),...(state.scope==='home'?{scope:'home'}:{}),parent:state.path,name})});
      $('directory-picker-name').value='';await load(created.path);
    }catch(error){$('directory-picker-error').textContent=error.message;}finally{button.disabled=!state?.path;}
  };
  return {pick};
}

export const TRASH_ICON='<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4h8v2"/><path d="M19 6l-1 14H6L5 6"/><path d="M10 11v6M14 11v6"/></svg>';

// One editable folder in a list: path, Browse… (the shared picker) and remove. Allowed
// roots, host working directories and session additional directories all use it.
// `browse.unavailable` returns why browsing is off, or '' when it is usable; an empty row
// starts browsing at `browse.start`, when given.
export function directoryRow(picker,{value='',label,removeLabel='Remove '+label.toLowerCase(),placeholder='',required=false,browse,onRemove}){
  const row=document.createElement('div');row.className='root-item';
  const input=document.createElement('input');input.value=value;input.placeholder=placeholder;input.required=required;
  input.setAttribute('aria-label',label);input.autocomplete='off';input.spellcheck=false;
  const find=document.createElement('button');find.type='button';find.className='settings-action';find.textContent='Browse…';
  find.setAttribute('aria-label','Browse for '+label.toLowerCase());
  const why=browse.unavailable?.()||'';
  if(why){find.disabled=true;find.title=why;}
  find.onclick=async()=>{
    const path=await picker.pick({hostId:browse.hostId,hostName:browse.hostName(),start:input.value.trim()||browse.start||'',scope:browse.scope});
    if(path){input.value=path;input.dispatchEvent(new Event('input',{bubbles:true}));input.focus();}
  };
  const remove=document.createElement('button');remove.type='button';remove.className='settings-action danger';remove.innerHTML=TRASH_ICON;
  remove.setAttribute('aria-label',removeLabel);remove.title=removeLabel;remove.onclick=()=>{row.remove();onRemove?.();};
  row.append(input,find,remove);
  return row;
}

// Explicit ordered project folders. The first entry is the project default.
export function setupProjectDirectory({$,picker,hosts}) {
  let original=[],rows=[];
  const value=()=>rows.map(row=>({hostId:row.host.value,path:row.input.value.trim()}));
  function render(){
    const list=$('project-directories');list.replaceChildren();
    rows.forEach((row,index)=>{
      const item=document.createElement('li');item.className='project-directory-item';
      const title=document.createElement('span');title.className='field-note';
      title.textContent=index===0?'Default for new sessions':`Folder ${index+1}`;
      const fields=document.createElement('div');fields.className='project-directory-fields';
      const button=(label,text,action,disabled=false,className='settings-action')=>{
        const b=document.createElement('button');b.type='button';b.className=className;b.textContent=text;
        b.setAttribute('aria-label',label);b.title=label;b.disabled=disabled;b.onclick=action;return b;
      };
      const move=delta=>{
        [rows[index],rows[index+delta]]=[rows[index+delta],rows[index]];render();
        list.children[index+delta].querySelector('.project-directory-actions button:not(:disabled)').focus();
      };
      const browse=button(`Browse for folder ${index+1}`,'Browse…',async()=>{
        const hostId=row.host.value,host=hosts().find(h=>h.id===hostId);
        const path=await picker.pick({hostId,hostName:host?.name||'Local',start:row.input.value.trim()});
        if(path)row.input.value=path;
      });
      fields.append(row.host,row.input);
      const actions=document.createElement('div');actions.className='project-directory-actions';
      const remove=button(`Remove folder ${index+1}`,'',()=>{
        rows.splice(index,1);render();
        (list.children[Math.min(index,rows.length-1)]?.querySelector('.danger')||$('project-directory-add')).focus();
      },false,'settings-action danger');
      remove.innerHTML=TRASH_ICON;
      actions.append(browse,button(`Move folder ${index+1} up`,'↑',()=>move(-1),index===0),
        button(`Move folder ${index+1} down`,'↓',()=>move(1),index===rows.length-1),
        remove);
      row.host.setAttribute('aria-label',`Node for folder ${index+1}`);
      row.input.setAttribute('aria-label',`Path for folder ${index+1}`);
      item.append(title,fields,actions);list.append(item);
    });
    $('project-directory-note').textContent=rows.length?'':'No project folders. New sessions require an explicit folder choice.';
  }
  function add({hostId='local',path=''}={}){
    const host=document.createElement('select');host.append(new Option('Local','local'));
    for(const h of hosts().filter(h=>h.kind==='remote'))host.append(new Option(h.name+(h.status==='connected'?'':' · offline'),h.id));
    if(![...host.options].some(o=>o.value===hostId))host.append(new Option(hostId+' · unavailable',hostId));
    host.value=hostId;
    const input=document.createElement('input');input.value=path;input.required=true;
    input.placeholder='Choose a folder';input.autocomplete='off';input.spellcheck=false;
    host.onchange=()=>{input.value='';};rows.push({host,input});render();
  }
  $('project-directory-add').onclick=()=>{add();rows.at(-1).input.focus();};
  return {
    open({directories=[]}={}){original=structuredClone(directories);rows=[];for(const directory of directories)add(directory);render();},
    value(){const current=value();return JSON.stringify(current)===JSON.stringify(original)?undefined:current;},
    commit(){original=value();},
    setDisabled(disabled){if(!disabled){render();return;}for(const control of $('project-directories').querySelectorAll('input,select,button'))control.disabled=disabled;},
  };
}
