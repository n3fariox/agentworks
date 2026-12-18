// Command/action palette and session-activation palette. Ranking is pure and side-effect free so it can be
// tested without a browser; setupPalettes only wires the dialog, keyboard shortcuts and existing UI actions.
const BOUNDARY=/[\s/\\\-_.:,;·()[\]{}@#]/;
// Word starts beat mid-word characters, but never enough to beat a contiguous run.
const START_BONUS=12,WORD_BONUS=7,CONSECUTIVE_BONUS=7,GAP_PENALTY=.4;
const ACTION_WEIGHTS={label:1,search:.6,hint:.35,detail:.5,group:.25};
// The full path is searchable so a query can name any part of it, but it scores below the tail because the
// leading directories are usually shared by every session.
const SESSION_WEIGHTS={label:1.4,search:.9,detail:.7,group:.2,path:.5};
const QUERY_LIMIT=128,FIELD_LIMIT=8192,CELL_LIMIT=262144;

// Score one term against one field, or null when the term is not a subsequence of it. The dynamic program
// scores the alignment it actually reports, gap penalty included, so the result is the best complete match.
export function fuzzyScore(term,text,original=text){
  if(!term)return {score:0,positions:[]};
  const needle=term.toLowerCase(),hay=String(text??'').toLowerCase(),source=String(original??text??'');
  const width=needle.length,length=hay.length;
  if(!length||width>length||width>QUERY_LIMIT||length>FIELD_LIMIT||width*length>CELL_LIMIT)return null;
  const score=Array.from({length:width},()=>new Float64Array(length).fill(-Infinity));
  const via=Array.from({length:width},()=>new Int8Array(length).fill(-1)); // 0 continued in the previous column, 1 skipped columns
  let best=-Infinity,bestEnd=-1;
  for(let i=0;i<width;i++){
    // Best predecessor score plus the gap penalty already paid to reach each of its columns. Every skipped
    // column costs GAP_PENALTY, and those costs telescope into the gap between the first and last match.
    let run=-Infinity; // best (row i-1 value + GAP_PENALTY * column) for columns at least two back
    // Only the final needle row decides the answer: a strong partial prefix must never outrank, or stand in
    // for, an alignment that matches the whole term.
    let rowBest=-Infinity,rowEnd=-1;
    for(let j=0;j<length;j++){
      if(needle[i]===hay[j]){
        const boundary=j===0?START_BONUS:(BOUNDARY.test(hay[j-1])||(/[a-z0-9]/.test(source[j-1]??'')&&/[A-Z]/.test(source[j]??''))?WORD_BONUS:0);
        let base,continued;
        if(i===0){base=0;continued=false;}
        else{
          const diagonal=j>0?score[i-1][j-1]:-Infinity; // matching the previous column pays no gap
          const skipped=run-GAP_PENALTY*(j-1);
          continued=diagonal+CONSECUTIVE_BONUS>=skipped; // ties prefer the tighter, consecutive alignment
          base=continued?diagonal:skipped;
        }
        if(base>-Infinity){
          // Each consecutive character adds one step of CONSECUTIVE_BONUS, so a run of n scores (n-1) of them.
          const value=base+boundary+(continued?CONSECUTIVE_BONUS:0);
          score[i][j]=value;via[i][j]=continued?0:1;
          if(value>rowBest){rowBest=value;rowEnd=j;}
        }
      }
      if(i>0&&j>0&&j<length-1){
        const carried=score[i-1][j-1]+GAP_PENALTY*(j-1); // usable as a skipped predecessor from column j+1
        if(carried>run)run=carried;
      }
    }
    best=rowBest;bestEnd=rowEnd;
  }
  if(bestEnd<0||score[width-1][bestEnd]===-Infinity)return null;
  const positions=new Array(width);
  let end=bestEnd;
  for(let i=width-1;i>0;i--){
    positions[i]=end;
    if(via[i][end]===0){end--;continue;}
    let pick=-1,pickScore=-Infinity;
    for(let k=end-2;k>=0;k--){
      const value=score[i-1][k]+GAP_PENALTY*k;
      if(value>pickScore){pickScore=value;pick=k;}
    }
    if(pick<0||pickScore===-Infinity)return null;
    end=pick;
  }
  positions[0]=end;
  return {score:best,positions};
}

// Rank items against a fuzzy query. Every whitespace-separated term must match at least one field (AND), so
// "alpha api" finds a session whose title and directory both contribute. Input items are never mutated.
export function rankItems(query,items,{fields=['label','search','hint','detail','group'],weights=ACTION_WEIGHTS,limit=200}={}){
  if(String(query??'').length>QUERY_LIMIT)return [];
  const terms=String(query??'').trim().toLowerCase().split(/\s+/).filter(Boolean);
  const ranked=[];
  for(let index=0;index<items.length;index++){
    const item=items[index];
    let total=0,hits=0;
    const matches={};
    for(const term of terms){
      let best=null;
      for(const field of fields){
        const text=item[field];
        if(!text)continue;
        const result=fuzzyScore(term,text);
        if(!result)continue;
        const weighted=result.score*(weights[field]??1);
        if(!best||weighted>best.score)best={score:weighted,field,positions:result.positions};
      }
      if(!best)break;
      total+=best.score;matches[best.field]=best.positions;hits++;
    }
    if(hits===terms.length)ranked.push({...item,score:total,matches,index});
  }
  ranked.sort((a,b)=>b.score-a.score||a.index-b.index);
  return ranked.slice(0,limit);
}

// Advertised harness commands use the same text the composer shows, so a palette choice matches what is sent.
export function commandText(command){
  const name=typeof command==='string'?command:command?.name||'';
  return name.startsWith('$')?name:'/'+name.replace(/^\//,'');
}
export function pathTail(path,segments=1){
  return String(path??'').replaceAll('\\','/').split('/').filter(Boolean).slice(-segments).join('/');
}
export function statusLabel(status){
  return {running:'Running turn',starting:'Starting',resuming:'Resuming',configuring:'Configuring',cancelling:'Cancelling',
    waiting:'Waiting for approval',idle:'Ready',suspended:'Suspended',error:'Error',closed:'Closed'}[status]||status||'Unknown';
}

export function sessionItems(sessions,{labels={},hosts=[],projects=[],activeId=null,includeArchived=false,recent=[]}={}){
  // Archived sessions stay out unless asked for; the current session is always listed so it never vanishes.
  const list=(sessions||[]).filter(session=>includeArchived||!session.archived||session.id===activeId);
  const hostName=id=>hosts.find(h=>h.id===id)?.name||id||'Local';
  const projectName=id=>projects.find(p=>p.id===id)?.name||null;
  const titles=new Map();
  for(const session of list)titles.set(session.title,(titles.get(session.title)||0)+1);
  const items=list.map(session=>{
    const project=projectName(session.projectId),host=hostName(session.hostId);
    // Equal titles need more of the path to stay distinguishable in the list.
    const directory=pathTail(session.cwd,(titles.get(session.title)||0)>1?3:1);
    // Status is the right-hand caption; the line under the title carries the context needed to tell two
    // similarly named sessions apart: current marker, automation, agent, project, host and directory.
    const detail=[session.id===activeId?'Current':null,session.archived?'Archived':null,session.automation?'Automation':null,labels[session.provider]||session.provider,project,host,directory].filter(Boolean).join(' · ');
    return {id:session.id,label:session.title,group:statusLabel(session.status),detail,hint:session.cwd,
      // The searchable tail keeps ordinary matches strong; path holds the whole directory at a lower weight.
      search:[session.title,project,host,pathTail(session.cwd,3),labels[session.provider]||session.provider,statusLabel(session.status)].filter(Boolean).join(' '),
      path:session.cwd,status:session.status,current:session.id===activeId,session};
  });
  // Unprompted lists open on the current session, then the sessions this browser visited most recently so
  // two of them can be flipped between, then live work (busy, ready, then suspended or stopped), then
  // archived sessions. The session API already returns newest first, which breaks every remaining tie.
  const busy=item=>['running','waiting','starting','resuming','configuring','cancelling'].includes(item.status);
  const visited=new Map((recent||[]).map((id,index)=>[id,index]));
  const tier=item=>item.current?0:item.session.archived?(busy(item)?5:6):visited.has(item.id)?1:busy(item)?2:item.status==='idle'?3:4;
  // `visited` marks the recent-visit rows so the palette can preselect the previous one, and nothing else.
  return items.map((item,index)=>({item,index,tier:tier(item),seen:visited.get(item.id)??0}))
    .sort((a,b)=>a.tier-b.tier||(a.tier===1?a.seen-b.seen:0)||a.index-b.index)
    .map(entry=>entry.tier===1?{...entry.item,visited:true}:entry.item);
}

// Most recent first, without repeats, capped so the stored list stays small.
export function rememberVisit(recent,id,limit=10){
  return [id,...(Array.isArray(recent)?recent:[]).filter(other=>other!==id)].slice(0,limit);
}

export function sessionRanking(query,items,options={}){
  return rankItems(query,items,{fields:['label','search','path','detail','group'],weights:SESSION_WEIGHTS,...options});
}

function readiness(hasSession,connected,status){
  if(!hasSession)return {disabled:true,reason:'No session selected'};
  if(!connected)return {disabled:true,reason:'Not connected to this session yet'};
  if(status!=='idle')return {disabled:true,reason:'Available when the session is ready'};
  return {disabled:false,reason:''};
}

// Actions are installation-time Starlark declarations, in the server's priority order.
export function customActions(scripts=[]){
  return scripts.filter(s=>s.enabled&&!s.error).flatMap(s=>(s.hooks||[])
    .filter(h=>h.hook==='action'&&h.action)
    .map(h=>({...h.action,id:s.name+':'+h.action.name,script:s.name,hash:s.hash})));
}
export function actionFormDefaults(action,{projectId=null}={}){
  return Object.fromEntries(Object.entries(action.settings||{}).map(([name,field])=>[name,
    field.default??(field.type==='boolean'?false:field.type==='project'?projectId||'':field.type==='select'?field.options[0]:'')]));
}

// Form fields parameterize a server-side function; no session behavior lives here.
export function setupActionForm({api,el,storage,getProjects,getProviders,getContext,onComplete,onInspect,uuid}){
  const dialog=el('dialog');dialog.id='action-dialog';dialog.setAttribute('aria-labelledby','action-form-title');document.body.append(dialog);
  let busy=false;
  dialog.addEventListener('cancel',event=>{if(busy)event.preventDefault();});
  function open(action,row){
    if(action.context==='pr'&&!row)throw new Error('Select a PR in the GitHub view first.');
    const context=getContext(),defaults=actionFormDefaults(action,context),controls=new Map();
    const form=el('form'),heading=el('h2','',action.label);heading.id='action-form-title';
    const note=el('p','dialog-description',action.context==='pr'?`PR #${row.pr.number}: ${row.pr.title}`:'Enter the values for this action.');
    const error=el('p','error-text'),results=el('ul','action-results');error.setAttribute('role','alert');
    const footer=el('div','dialog-footer'),cancel=el('button','text-button','Cancel'),run=el('button','primary','Run action');cancel.type='button';run.type='submit';
    cancel.onclick=()=>{if(!busy)dialog.close();};footer.append(cancel,run);form.append(heading,note);
    for(const [name,field] of Object.entries(action.settings||{})){
      const label=el('label','',field.label),id='action-field-'+name;label.htmlFor=id;
      let input;
      if(['project','provider','select'].includes(field.type)){
        input=el('select');
        const options=field.type==='project'?getProjects().filter(p=>!p.archived).map(p=>[p.id,p.name]):field.type==='provider'?getProviders().filter(p=>!p.hidden).map(p=>[p.id,p.name]):field.options.map(v=>[v,v]);
        if(field.type!=='select')input.append(new Option(field.required?'Choose…':'None',''));
        for(const [value,text] of options)input.append(new Option(text,value));
        if(defaults[name]&&!options.some(([value])=>value===defaults[name])){const missing=new Option('Unavailable saved choice',defaults[name]);missing.disabled=true;input.append(missing);}
        input.value=defaults[name];
      }else{
        input=el(field.type==='textarea'?'textarea':'input');
        if(field.type==='boolean'){input.type='checkbox';input.checked=defaults[name];}
        else{input.value=defaults[name];input.maxLength=16384;if(field.type==='textarea')input.rows=5;}
      }
      input.id=id;input.name=name;input.required=!!field.required;controls.set(name,{input,field});
      if(field.type==='boolean'){label.prepend(input);form.append(label);}else form.append(label,input);
    }
    form.append(error,results,footer);dialog.replaceChildren(form);
    const pr=row?{...row.pr,host:row.repository.host,owner:row.repository.owner,repo:row.repository.name}:null;
    form.onsubmit=async event=>{
      event.preventDefault();if(busy)return;
      const settings=Object.fromEntries([...controls].map(([name,{input,field}])=>[name,field.type==='boolean'?input.checked:input.value]));
      const input={hash:action.hash,settings,projectId:context.projectId||null,sessionId:context.sessionId||null,pr};
      const signature=JSON.stringify({script:action.script,name:action.name,...input});
      let pending;try{pending=JSON.parse(storage.getItem('agentworks-pending-action')||'null');}catch{}
      if(pending?.signature!==signature)pending={signature,requestId:Date.now()+':'+uuid()};
      storage.setItem('agentworks-pending-action',JSON.stringify(pending));
      busy=true;run.disabled=true;cancel.disabled=true;for(const {input} of controls.values())input.disabled=true;error.textContent='';results.replaceChildren();run.textContent='Running…';
      try{
        const result=await api('/api/scripts/'+encodeURIComponent(action.script)+'/actions/'+encodeURIComponent(action.name)+'/run',{method:'POST',body:JSON.stringify({...input,requestId:pending.requestId})});
        if(result.status==='succeeded'){storage.removeItem('agentworks-pending-action');dialog.close();await onComplete(result);}
        else{
          for(const op of result.operations||[]){
            const item=el('li','',({'create_session':'Created session','attach_pr':'Attached PR','queue_input':'Queued input'})[op.kind]||op.kind);
            if(op.sessionId){const inspect=el('button','text-button',op.result?.title||'Open session');inspect.type='button';inspect.onclick=()=>{dialog.close();onInspect?.(op.sessionId);};item.append(document.createTextNode(' · '),inspect);}
            results.append(item);
          }
          const count=result.operations?.length||0;
          error.textContent=(result.error||'Action failed')+(count?` ${count} operations completed before it stopped. Inspect those results before running again.`:'');
          // An explicit next click is a new invocation; network failures keep the
          // old request ID so a lost response can be recovered without replay.
          if(['failed','expired'].includes(result.status))storage.removeItem('agentworks-pending-action');
          run.textContent=result.status==='interrupted'?'Invocation unfinished':'Run again';
          if(result.status==='interrupted')run.dataset.interrupted='true';
          await onComplete(result);
        }
      }catch(e){error.textContent=e.message;run.textContent='Retry request';}
      finally{busy=false;for(const {input} of controls.values())input.disabled=false;run.disabled=!!run.dataset.interrupted;cancel.disabled=false;if(run.textContent==='Running…')run.textContent='Run action';}
    };
    dialog.showModal();(controls.values().next().value?.input||run).focus();
  }
  return {open};
}
export function matchesActionHotkey(event,hotkey){
  return !!hotkey&&!event.defaultPrevented&&!event.repeat&&!event.isComposing&&!event.altKey&&event.shiftKey&&
    (event.ctrlKey!==event.metaKey)&&hotkey==='Mod+Shift+'+event.key.toUpperCase();
}

// Existing UI actions and advertised harness commands, each with its current disabled/readiness state.
export function actionItems(state={},handlers={}){
  const {active=null,orchestrator=false,status='starting',connected=false,commands=[],views={}}=state;
  const hasSession=!!active,ready=readiness(hasSession,connected,status);
  const items=[];
  const add=(id,label,group,hint,run,state={})=>items.push({
    id,label,group,hint,search:[label,group,hint].filter(Boolean).join(' '),disabled:false,reason:'',run,...state,
  });
  add('new-session','New session','Create','Open the new session dialog',()=>handlers.newSession?.());
  add('import-session','Resume existing session','Create','Continue a conversation saved on this host',()=>handlers.importSession?.());
  add('new-project','New project','Create','Group related sessions',()=>handlers.newProject?.());
  if(views.files)add('view-files','Project files','Go to','Browse the selected project directory',views.files);
  if(views.automations)add('view-automations','Automations','Go to','Saved repeatable instructions',views.automations);
  add('settings','Settings','Go to','Allowed roots and default models',()=>handlers.settings?.());
  if(handlers.githubSettings)add('github-settings','GitHub settings','Go to','GitHub accounts, connections and polling intervals',handlers.githubSettings);
  if(hasSession){
    if(!orchestrator&&handlers.diff)add('session-diff','Session diff','Current session','Inspect unstaged, staged, branch or commit changes',handlers.diff);
    if(!orchestrator&&handlers.sessionFiles)add('session-files','Session files','Current session','Browse this session’s directory beside the chat',handlers.sessionFiles);
    if(handlers.lifecycle)add('session-actions','Session actions','Current session','Rename, archive, suspend or delete history',handlers.lifecycle);
    if(!orchestrator&&handlers.forkSession)add('session-fork','Fork session','Current session','Carry this conversation into a new session, agent or worktree',handlers.forkSession);
    if(!orchestrator&&handlers.pairSession)add('session-pair','Pair session','Current session','Attach a different model/harness in this same directory',handlers.pairSession,
      active.pair?{disabled:true,reason:'This session is already paired'}:active.archived?{disabled:true,reason:'Unarchive the session first'}:{});
    // The Session actions and Session options menus, entry for entry.
    if(handlers.rename)add('session-rename','Rename session','Current session','Change the name shown for this session',handlers.rename);
    if(!orchestrator&&handlers.sessionGithubSettings)add('session-github-settings','Session GitHub settings','Current session','Repository account, attached pull requests and issues',handlers.sessionGithubSettings);
    if(handlers.sessionSettings)add('session-settings','Session settings','Current session','Timeouts for this session’s turns',handlers.sessionSettings);
    if(!orchestrator&&handlers.archive)add('session-archive',active.archived?'Unarchive session':'Archive session','Current session',active.archived?'Restore the session; resume it to start the harness':'Stop the harness and terminal; history and scrollback remain',handlers.archive,
      !active.archived&&['running','waiting','cancelling'].includes(status)?{disabled:true,reason:'Wait for this turn to finish'}:{});
    if(handlers.suspend)add('session-suspend','Suspend harness','Current session','Release the harness; history and workspace remain',handlers.suspend,
      !connected?{disabled:true,reason:'Not connected to this session yet'}:['suspended','closed'].includes(status)?{disabled:true,reason:'Already suspended'}:{});
    if(handlers.restart)add('session-restart','Restart harness','Current session','Fresh harness process with the current shell environment; the conversation continues',handlers.restart,
      !connected?{disabled:true,reason:'Not connected to this session yet'}:!['idle','suspended','error'].includes(status)?{disabled:true,reason:'Wait for the turn to finish'}:{});
    // Directory changes reopen the harness, so they share its between-turns availability.
    const reopen=active.archived?{disabled:true,reason:'Unarchive the session first'}:!connected?{disabled:true,reason:'Not connected to this session yet'}:!['idle','suspended','error'].includes(status)?{disabled:true,reason:'Wait for the turn to finish'}:{};
    const extra=active.providerCapabilities&&typeof active.providerCapabilities==='object'&&!active.providerCapabilities.additionalDirectories?{disabled:true,reason:'This harness does not support additional directories'}:null;
    if(!orchestrator&&handlers.changeDirectory)add('session-directory','Change directory','Current session','Move this session to another folder; the conversation continues there',handlers.changeDirectory,reopen);
    if(!orchestrator&&handlers.addDirectory)add('session-add-directory','Add directory','Current session','Let the agent also work in another folder; the working directory stays the same',handlers.addDirectory,extra||reopen);
    if(!orchestrator&&handlers.additionalDirectories)add('session-additional-directories','Additional directories','Current session','Review or remove the extra folders this session can work in',handlers.additionalDirectories,extra||reopen);
    if(handlers.editProject&&active.projectId)add('project-edit','Edit project','Current session','Name, default location and communication role of this session’s project',handlers.editProject);
    add('session-agents','Agents and inbox','Current session','Access, messages and control activity',()=>handlers.agents?.());
    add('session-workspace','Workspace info','Current session','Directory, branch and commit',()=>handlers.workspaceInfo?.());
    if(['suspended','error'].includes(status))
      add('session-resume','Resume session','Current session','Ask the harness to resume its saved context',
        ()=>handlers.resume?.(),connected?{}:{disabled:true,reason:'Not connected to this session yet'});
    const stopping=connected&&['running','waiting'].includes(status);
    add('session-stop','Stop turn','Current session','Interrupt the running turn',()=>handlers.stop?.(),
      stopping?{}:status==='cancelling'?{disabled:true,reason:'Already cancelling'}
        :['running','waiting'].includes(status)?{disabled:true,reason:'Not connected to this session yet'}
          :{disabled:true,reason:'No turn is running'});
    if(state.usageAvailable)
      add('session-usage','Usage','Current session','Ask this harness for reported usage',()=>handlers.usage?.(),ready);
    if(!orchestrator)add('session-delete','Delete session','Current session','Stops the agent; files and branches remain',()=>handlers.deleteSession?.());
    if(!orchestrator&&handlers.deleteEverywhere&&active.providerCapabilities?.delete)
      add('session-delete-everywhere','Delete everywhere','Current session','Also delete the harness’s own saved history',handlers.deleteEverywhere);
  }
  for(const action of state.customActions||[]){
    const needsPr=action.context==='pr'&&!state.selectedPr;
    add('custom:'+action.id,action.label,'Workflows',[action.hotkey,action.script].filter(Boolean).join(' · '),()=>handlers.customAction?.(action,state.selectedPr),
      needsPr?{disabled:true,reason:'Select a PR in the GitHub view first'}:{});
  }
  for(const command of commands||[]){
    const text=commandText(command);
    items.push({id:'command:'+text,label:text,group:'Harness commands',hint:command.description||'Advertised by this harness',
      search:[text,command.description].filter(Boolean).join(' '),command:text,run:()=>handlers.insertCommand?.(text),...ready});
  }
  return items;
}

// Palette dialog: Ctrl/Cmd+K actions, Ctrl/Cmd+P sessions, Escape closes, arrows move the active option.
export function setupPalettes({$,state=()=>({}),handlers={},selectSession,labels={},hosts=[],projects=[],sessions=[],onOpen,fallbackFocus}={}){
  const dialog=$('palette-dialog'),input=$('palette-input'),list=$('palette-list'),status=$('palette-status');
  if(!dialog||!input||!list)return null;
  input.maxLength=QUERY_LIMIT;
  const tabs=[$('palette-mode-actions'),$('palette-mode-sessions')].filter(Boolean);
  const archivedRow=$('palette-archived-row'),archivedSwitch=$('palette-archived'),archivedCount=$('palette-archived-count');
  const placeholders={actions:'Search actions and harness commands…',sessions:'Search session titles, projects, hosts or directories…'};
  let mode='actions',ranked=[],active=0,restoreFocus=null,cleaned=true,keepFocus=false;
  const list0=()=>state().sessions||sessions,hosts0=()=>state().hosts||hosts,projects0=()=>state().projects||projects;

  function build(){
    const current=state();
    return mode==='sessions'?sessionItems(list0(),{labels,hosts:hosts0(),projects:projects0(),activeId:current.active?.id,includeArchived:!!archivedSwitch?.checked,recent:current.recent}):actionItems(current,handlers);
  }
  function highlighted(parent,text,positions){
    const source=String(text??''),set=positions&&positions.length?new Set(positions):null;
    if(!set){parent.textContent=source;return;}
    let cursor=0;
    source.split('').forEach((char,index)=>{
      if(!set.has(index))return;
      if(index>cursor)parent.append(document.createTextNode(source.slice(cursor,index)));
      const mark=document.createElement('mark');mark.textContent=char;parent.append(mark);
      cursor=index+1;
    });
    if(cursor<source.length)parent.append(document.createTextNode(source.slice(cursor)));
  }
  function render(){
    const query=input.value.trim();
    ranked=mode==='sessions'?sessionRanking(query,build()):rankItems(query,build());
    active=ranked.length?Math.max(0,Math.min(active,ranked.length-1)):0;
    list.replaceChildren();
    if(!ranked.length){
      const empty=document.createElement('p');empty.className='palette-empty';
      empty.textContent=query?'No matches for this search.':'Nothing to show yet.';list.append(empty);
    }
    ranked.forEach((item,index)=>{
      const option=document.createElement('div');
      option.className='palette-option'+(item.disabled?' disabled':'');
      option.id='palette-option-'+index;option.dataset.index=String(index);
      option.setAttribute('role','option');
      option.setAttribute('aria-selected',String(index===active));
      if(item.disabled)option.setAttribute('aria-disabled','true');
      const label=document.createElement('span');label.className='palette-option-label';
      highlighted(label,item.label,item.matches?.label);
      const group=document.createElement('span');group.className='palette-option-group';group.textContent=item.group||'';
      option.append(label,group);
      if(item.detail){
        const detail=document.createElement('span');detail.className='palette-option-detail';
        highlighted(detail,item.detail,item.matches?.detail);
        option.append(detail);
      }
      if(item.disabled&&item.reason){
        const reason=document.createElement('span');reason.className='palette-option-reason';reason.textContent=item.reason;
        option.append(reason);
      }
      if(item.hint){
        option.title=item.hint;
        // Kept for assistive technology and the hover title; the visible line already carries the context.
        const hint=document.createElement('span');hint.className='sr-only';hint.textContent=item.hint;
        option.append(hint);
      }
      option.addEventListener('click',()=>{active=index;activate();});
      option.addEventListener('mousemove',()=>{if(active===index)return;active=index;paint();});
      list.append(option);
    });
    const chosen=ranked[active];
    status.textContent=ranked.length?ranked.length+(ranked.length===1?' result':' results')+(chosen?.disabled?' · selected entry unavailable':''):'No results';
    paint();
  }
  // With nothing typed, the session list highlights the session visited before this one, so Ctrl/Cmd+P then
  // Enter flips back to it. Without such a visit the highlight stays on the current session.
  function startPosition(){
    if(mode!=='sessions'||input.value.trim()||!ranked[0]?.current||!ranked[1]?.visited)return;
    active=1;paint();
  }
  function paint(){
    const options=list.querySelectorAll('[role=option]');
    for(const option of options)option.setAttribute('aria-selected',String(Number(option.dataset.index)===active));
    const current=options[active];
    if(!current){input.removeAttribute('aria-activedescendant');return;}
    input.setAttribute('aria-activedescendant',current.id);
    current.scrollIntoView({block:'nearest'});
  }
  function move(step){
    if(!ranked.length)return;
    active=(active+step+ranked.length)%ranked.length;
    paint();
  }
  function activate(){
    const item=ranked[active];
    if(!item)return;
    if(item.disabled){status.textContent=item.reason||'This entry is unavailable right now.';return;}
    // The chosen action owns focus afterwards, so the palette must not pull it back when it closes.
    close(true);
    if(item.session)selectSession?.(item.session);
    else item.run?.();
  }
  function show(next='actions'){
    if(document.querySelector('dialog[open]:not(#palette-dialog)'))return false;
    mode=next;input.value='';active=0;cleaned=false;keepFocus=false;restoreFocus=document.activeElement;
    for(const tab of tabs)tab.setAttribute('aria-pressed',String(tab.id==='palette-mode-'+mode));
    $('palette-title').textContent=mode==='sessions'?'Switch session':'Command palette';
    input.placeholder=placeholders[mode];
    // The archived switch belongs to the session list and starts off on every open.
    if(archivedSwitch)archivedSwitch.checked=false;
    if(archivedRow){
      const archived=(list0()||[]).filter(session=>session.archived).length;
      archivedRow.hidden=mode!=='sessions';
      if(archivedCount)archivedCount.textContent=archived?`(${archived})`:'';
      if(archivedSwitch)archivedSwitch.disabled=!archived;
    }
    if(!dialog.open)dialog.showModal();
    render();startPosition();input.focus();onOpen?.(mode);
    return true;
  }
  // Run now as well as from the dialog's own close event: the event is queued, and a palette reopened
  // before it fires must not inherit the previous run's state or lose its focus.
  function cleanup(){
    if(cleaned)return;
    cleaned=true;
    ranked=[];active=0;input.removeAttribute('aria-activedescendant');
    const previous=restoreFocus,preserve=keepFocus;
    restoreFocus=null;keepFocus=false;
    if(preserve)return;
    const usable=node=>node&&node.isConnected&&node!==document.body&&typeof node.focus==='function';
    const target=usable(previous)?previous:(usable(fallbackFocus?.())?fallbackFocus():null);
    target?.focus();
  }
  function close(preserve=false){
    keepFocus=preserve;
    if(dialog.open)dialog.close();
    cleanup();
  }
  function toggle(next){dialog.open&&mode===next?close():show(next);}

  // The dialog's close event is queued, so cleanup also runs synchronously in close(). A close event that
  // arrives while the palette is open again belongs to an earlier open and must not touch the new state.
  dialog.addEventListener('close',()=>{if(!dialog.open)cleanup();});
  $('dismiss-palette').onclick=()=>close();
  for(const tab of tabs)tab.onclick=()=>show(tab.id==='palette-mode-sessions'?'sessions':'actions');
  input.addEventListener('input',()=>{active=0;render();});
  // Flipping the switch keeps the query and hands the keyboard back to the search box.
  archivedSwitch?.addEventListener('change',()=>{active=0;render();startPosition();input.focus();});
  input.addEventListener('keydown',event=>{
    if(event.isComposing)return;
    // Only vertical keys are claimed: horizontal keys, Home/End and Tab keep their normal text-editing and
    // focus-traversal meaning inside the search box and the dialog.
    switch(event.key){
      case 'ArrowDown':event.preventDefault();move(1);break;
      case 'ArrowUp':event.preventDefault();move(-1);break;
      case 'PageDown':event.preventDefault();move(8);break;
      case 'PageUp':event.preventDefault();move(-8);break;
      case 'Enter':event.preventDefault();activate();break;
      case 'Escape':event.preventDefault();close();break;
      default:break;
    }
  });
  $('palette-open')?.addEventListener('click',()=>show('actions'));
  $('palette-search')?.addEventListener('click',()=>show('actions'));
  document.addEventListener('keydown',event=>{
    if(event.isComposing||event.altKey||event.shiftKey||event.defaultPrevented)return;
    if(!event.ctrlKey&&!event.metaKey)return;
    const key=event.key.toLowerCase();
    if(key!=='k'&&key!=='p')return;
    // Another modal owns the keyboard; never steal Ctrl/Cmd+K or Ctrl/Cmd+P from it.
    if(document.querySelector('dialog[open]:not(#palette-dialog)'))return;
    event.preventDefault();
    toggle(key==='k'?'actions':'sessions');
  });
  return {show,close,mode:()=>mode,isOpen:()=>dialog.open};
}
