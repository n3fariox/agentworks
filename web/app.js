import {applyMessage,applyPlan,patchMetadata} from './acp-v2.js';
import {createBackgroundJobs,jobResultLines} from './background-jobs.js';
import {createSubagents} from './subagents.js';
import {setupTerminal} from './terminal.js';
import {setupHermesSettings} from './hermes-settings.js';
import {hostEnrollment} from './host-enrollment.js';
import {appUrl, socketUrl, localState as localStorage, sessionState as sessionStorage} from './hosting.js';
import {setupInboxDelivery} from './inbox-delivery.js';
import {setupDiff} from './diff.js';
import {setupWorktreeControls,setupPolicyEditor,setupGitSettings,setupRepoConfig} from './worktree-controls.js';
import {setupGithub} from './github.js';
import {setupGitContext} from './git-context.js';
import {setupWorktreeOwnership} from './worktree-ownership.js';
import {setupControllers} from './controllers.js';
import {setupImageViewer} from './image-viewer.js';
import {setupChatReferences,renderUserReferences} from './chat-references.js';
import {createWorkspace} from './workspace.js';
import {setupCommunication} from './communication.js';
import {setupPalettes,rememberVisit,customActions,setupActionForm,matchesActionHotkey} from './palettes.js';
import {enhanceMermaid} from './mermaid.js';
import {setupMarkdownComposer} from './markdown-composer.bundle.js';
import {setupDisplayPreferences,languageForPath} from './display-preferences.js';
import {setupWorkLogs,observeTool} from './work-logs.js';
import {applyCompaction,renderCompaction} from './compaction.js';
import {setupUsageStatus, watchSharedQuota, quotaFamily} from './usage-status.js';
import {setupFlyout} from './flyout.js';
import {setupResize,setupPromptResize} from './resize-handle.js';
import {setupSidebarPin} from './sidebar-pin.js';
import {setupSidePanel} from './side-panel.js';
import {setupContextMenu} from './context-menu.js';
import {setupTimeoutControls} from './timeout-controls.js';
import {setupParserScripts} from './parser-scripts.js';
import {setupMcpServers} from './mcp-servers.js';
import {setupSecrets,setupSecretsLock,setupSessionSecrets} from './secrets.js';
import {infoTip,labelWithInfo,setupInfoTips} from './info-tips.js';
import {setupInputQueue,setupPromptRecovery,BUSY,STARTING} from './input-queue.js';
import {setupNotifications} from './notifications.js';
import {setupNotificationTray, isAutoDismissEnabled} from './notification-tray.js';
let notificationTray=null;
function updateNotificationIndicators(alerts=notificationTray?.getAlerts?.()||[]){
  if(isAutoDismissEnabled()&&active?.id&&document.hasFocus()){
    const activeAlerts=alerts.filter(a=>a.sessionId===active.id);
    if(activeAlerts.length){
      notificationTray?.dismissSessionAlerts(active.id);
      return;
    }
  }
  const activeIds=new Set(alerts.map(a=>a.sessionId));
  for(const row of document.querySelectorAll(':is(#sessions,#orchestrator-slot) .session-item[data-session-id]')){
    row.classList.toggle('has-notifications',activeIds.has(row.dataset.sessionId));
  }
  const boldProjectIds=new Set();
  for(const s of sessions){
    // The orchestrator sits in its own slot, not under Ungrouped.
    if(!s.archived&&activeIds.has(s.id)&&s.id!==orchestratorId){
      boldProjectIds.add(s.projectId||'ungrouped');
    }
  }
  for(const heading of document.querySelectorAll('#sessions .tree-heading[data-project-group]')){
    heading.classList.toggle('has-notifications',boldProjectIds.has(heading.dataset.projectGroup));
  }
}
import {setupQuestions} from './questions.js';
import {setupMentions} from './mentions.js';
import {setupTaskMentions} from './task-mentions.js';
import {setupTasks} from './tasks.js';
import {setupAttachments,isLargeUserMessage,textMetrics,formatSize} from './attachments.js';
import {setupModelProviders} from './model-providers.js';
import {setupSessionModelProvider} from './session-model-provider.js';
import {setupModelCatalog} from './model-catalog.js';
import {setupDirectoryPicker,setupProjectDirectory,directoryRow,TRASH_ICON} from './directory-picker.js';
import {setupAdditionalDirectories} from './additional-directories.js';
import {setupCreateSections} from './create-sections.js';
import {setupCreatePlace} from './create-place.js';
const $ = id => document.getElementById(id);
// randomUUID is unavailable on plain HTTP remote origins; getRandomValues is supported.
const uuid = () => globalThis.crypto.randomUUID?.() ?? Array.from(crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join('');
const labels = {goose:'Goose · embedded',harness:'Agentworks harness',demo:'Demo agent',claude:'Claude','claude-rust':'Claude',codex:'Codex','codex-rust':'Codex',opencode:'OpenCode',antigravity:'Antigravity',hermes:'Hermes · System','hermes-managed':'Hermes · Managed'};
// Sessions saved under the retired npm adapter IDs now run the Rust bridges.
const currentProvider=id=>({claude:'claude-rust',codex:'codex-rust'})[id]||id;
const icons = {goose:'◉',harness:'❖',demo:'◈',claude:'✳','claude-rust':'✳',codex:'⌘','codex-rust':'⌘',opencode:'▣',antigravity:'△',hermes:'☿','hermes-managed':'☿'};
// Opt-in harnesses are hidden until switched on; the rest are shown until switched off.
const providerHidden=(provider,settings)=>provider.optIn?!(settings.shownProviders||[]).includes(provider.id):(settings.hiddenProviders||[]).includes(provider.id);
function readStorage(storage,key,fallback){try{return JSON.parse(storage.getItem(key))??fallback;}catch{return fallback;}}
let workspace;
let projects=[],locations=[],hosts=[{id:'local',name:'Local',status:'connected'}],orchestratorId=null;
let sidebarView=localStorage.getItem('agentworks-sidebar-view')==='hosts'?'hosts':'projects';
let collapsedGroups=new Set(readStorage(localStorage,'agentworks-tree-collapsed',[]));
let editingProject=null,savingProject=false;
const drafts=readStorage(sessionStorage,'agentworks-drafts',{});
const scrollPositions=new Map();let restoreScroll=null,pendingInitialScroll=false,pinBottomScheduled=false,pinBottomNeeded=false;
function isAtBottom(area){return !area.hidden&&!$('session-chat').hidden&&area.scrollHeight-area.scrollTop-area.clientHeight<100;}
// Keep the bottom anchored across async Markdown/Mermaid height changes when the reader hasn't scrolled up.
function pinBottomBeforeMutation(body){
  const area=$('messages');
  if(!pinBottomNeeded&&restoreScroll===null&&!notificationTarget&&(!body||body.closest('#messages')===area)&&isAtBottom(area))pinBottomNeeded=true;
  if(pinBottomNeeded&&!pinBottomScheduled){
    pinBottomScheduled=true;
    queueMicrotask(()=>{
      pinBottomScheduled=false;
      if(!pinBottomNeeded)return;
      pinBottomNeeded=false;
      const area=$('messages');
      if(!area.hidden&&!$('session-chat').hidden)area.scrollTo({top:area.scrollHeight,behavior:'instant'});
    });
  }
}
let config, sessions=[], active=null, socket=null, generation=0, connected=false;
// U-07: per-session composer usage statusline. Context and cost come only from this
// session's events; account quota also takes newer reports from sessions sharing its account.
let modelConfig=null;
const sharedQuota=watchSharedQuota(socketUrl('/api/account-quota/events'),()=>usageStatus.render());
const usageStatus=setupUsageStatus({root:$('usage-status'),getProvider:()=>active?.provider,getModel:()=>modelConfig?.currentValue,chip:$('composer-info'),
  getShared:()=>active?sharedQuota.get(active.hostId,quotaFamily(active.provider,active.modelProvider)):null});
const composerMenu=setupFlyout({menu:$('composer-menu'),triggers:[$('composer-more'),$('composer-info')]});
const sessionMenu=setupFlyout({menu:$('session-menu'),triggers:[$('session-more')]});
// Unacknowledged inbound peer messages: a dot on both ⋯ triggers and on Agents & inbox.
function renderUnread(){
  const n=active?.unacknowledged||0,label=n?`${n} unacknowledged message${n===1?'':'s'}`:'';
  for(const id of ['session-more','lifecycle-menu','session-agents'])$(id).classList.toggle('has-unread',n>0);
  $('session-more').setAttribute('aria-label',n?`Session options, ${label}`:'Session options');
  $('lifecycle-menu').querySelector('summary').title=n?`Session actions · ${label}`:'Session actions';
  $('session-agents').title=label;
}
setupResize({handle:$('sidebar-resize'),target:document.querySelector('.layout'),panel:$('sidebar'),variable:'--sidebar-width',key:'agentworks-sidebar-width',min:200,max:560,initial:228});
const sidebarPin=setupSidebarPin({sidebar:$('sidebar'),button:$('sidebar-pin'),trigger:$('nav-sessions')});
setupResize({handle:$('side-panel-resize'),target:$('side-panel'),panel:$('side-panel'),variable:'--side-panel-width',key:'agentworks-side-panel-width',min:300,max:960,initial:420,edge:'left'});
const composerKeyboard=matchMedia('(pointer:coarse), (max-width:800px)');
function updateComposerKeyboard(){
  $('prompt').setAttribute('enterkeyhint',composerKeyboard.matches?'enter':'send');
  $('composer-hint').textContent=composerKeyboard.matches?'Enter for a new line · Tap Send to send':'Enter to send · Shift + Enter for a new line';
}
updateComposerKeyboard();
composerKeyboard.addEventListener('change',()=>{updateComposerKeyboard();renderComposer();});
const promptResize=setupPromptResize($('prompt'));
const markdownComposer=setupMarkdownComposer({area:$('prompt'),host:$('prompt-editor'),toggle:$('composer-source'),storage:localStorage});
const promptRecovery=setupPromptRecovery({area:$('prompt'),storage:sessionStorage,getSession:()=>active?.id,onChange:()=>{$('prompt').dispatchEvent(new Event('input'));}});
let currentUserSeq=null;
let sidePanel=null;
setInterval(()=>usageStatus.render(),60000);
let timeoutControls=null,parserScripts=null,secrets=null,sessionSecrets=null,secretsLock=null;
let messageEntities=new Map(),planEntities=new Map(),seenNotices=new Set();
const DISMISSED_NOTICES_KEY='agentworks-dismissed-notices';
function readDismissedNotices(){try{return new Set(JSON.parse(sessionStorage.getItem(DISMISSED_NOTICES_KEY)||'[]'));}catch{return new Set();}}
function isNoticeDismissed(id){return readDismissedNotices().has(id);}
function markNoticeDismissed(id){try{const next=[...readDismissedNotices(),id].slice(-100);sessionStorage.setItem(DISMISSED_NOTICES_KEY,JSON.stringify(next));}catch{}}
let transcript=[], tools=new Map(), compactions=new Map(), approvals=new Map(), assistant=null, status='starting';
const backgroundJobs=createBackgroundJobs({root:$('background-jobs'),api,getActive:()=>active,isConnected:()=>connected,onChange:()=>scheduleDraw()});
const subagents=createSubagents({storage:localStorage,getSessionId:()=>active?.id,jobResult:job=>[`${job.name||'Background job'} · ${backgroundJobs.label(job.state)}`,...jobResultLines(job)].join('\n'),append:()=>{},tabs:$('session-tabs'),panel:$('subagent-view'),messages:$('messages'),onSelect:view=>{sessionTerminal.select(view);scheduleDraw();},uuid,applyToolUpdate,renderToolActivity,renderMessage:(body,item)=>{if(item.role==='Agent')updateMarkdown(item,body);else body.textContent=item.text;},el});
// L-05 hook: activity indicator and explicit queued inputs (server-owned state).
const questions=setupQuestions({api,uuid:()=>uuid(),storage:localStorage,getActive:()=>active,isConnected:()=>connected,agentName:request=>subagents.name(request?.sessionId)||labels[active?.provider]||'the agent'});
const inputQueue=setupInputQueue({$,api,uuid:()=>uuid(),getActive:()=>active,getStatus:()=>status,toolActive:()=>[...tools.values()].some(t=>['pending','in_progress'].includes(t.status))});
let permissionModes=null,sessionConfig=null;
const mentions=setupMentions({prompt:$('prompt'),list:$('mention-list'),getActive:()=>active,getSessions:()=>sessions,getProjects:()=>projects,getOrchestrator:()=>orchestratorId,canCommunicate:()=>!!active?.communicates});
// Whether the active session may message; the orchestrator is hidden from those that cannot.
async function refreshCommunicates(id){try{const access=await api(`/api/sessions/${id}/agent-access`);if(active?.id===id)active.communicates=!!access.communicate;}catch{}}
const taskMentions=setupTaskMentions({prompt:$('prompt'),list:$('mention-list'),api,getActive:()=>active,getProject:id=>projects.find(p=>p.id===id)});
const projectTasks=setupTasks({api,uuid,getProject:id=>projects.find(p=>p.id===id),decorate:node=>decorateMarkdown(node),onWrite:()=>taskMentions.refresh()});
$('project-tasks').onclick=()=>{if(editingProject)projectTasks.open(editingProject);};
$('session-tasks').onclick=()=>{if(active?.projectId){sessionMenu.close();projectTasks.open(active.projectId);}else toast('Assign this session to a project to view tickets.');};
let replaying=false,workLogs=null,turnEnds=new Map();
// Older transcript pages. `storedEvents` holds the stored events behind the current transcript
// (older pages + snapshot window + live events, unique and ascending by seq) so prepending a
// page re-folds everything: a message or tool stream may straddle a page boundary.
// `older.mode`: 'none' (snapshot is complete), 'more' (server reported truncation) or
// 'begin' (the server confirmed there is nothing earlier).
let storedEvents=[],older={mode:'none',loading:false,error:''},rebuilding=false,itemKey=null,itemCount=0,eventTime=null;
let availableCommands=[], commandsOpen=false;
let discoveryGeneration=0;
let externalSessions=[], externalSelection=null, externalCursor=null, externalGeneration=0, externalLoading=false, externalImporting=false;
let externalFetch=Promise.resolve();
let drawTimer=null, retryTimer=null, reconnectDelay=500, creating=false;
// Last sequenced event applied to this transcript; a reconnect resumes after it.
let eventSeq=null;
const nodes=new Map();
let pendingCreate=readStorage(sessionStorage,'agentworks-pending-create',null);
let workflowActions=[];
// L-08: set only while the new-session dialog is pre-filled from an existing session.
let forkSource=null,pairSource=null,forkGeneration=0,modelPicked=false,roleLibrary=[],slotIntent=false,pendingRole=null;
const modelCatalog=setupModelCatalog(api);
const worktrees=setupWorktreeControls({$,api,onChange:()=>{if(config)providerNote();}});
const createSections=setupCreateSections({$,storage:localStorage});
// A place counts as used when it has a saved or remembered directory or a session.
const createPlace=setupCreatePlace({$,el,used:(hostId,projectId)=>!!(projectDirectoryOn(hostId,projectId)||rememberedDirectory(hostId,projectId)||sessions.some(s=>(s.projectId||null)===projectId&&(s.hostId||'local')===hostId))});
const policyEditor=setupPolicyEditor({$,api});
const directoryPicker=setupDirectoryPicker({$,api});
const additionalDirectories=setupAdditionalDirectories({$,api,picker:directoryPicker,getActive:()=>active,toast:(...a)=>toast(...a),
  host:session=>{const id=session.hostId||'local';return {id,name:hosts.find(h=>h.id===id)?.name||'Local'};}});
const projectDirectory=setupProjectDirectory({$,picker:directoryPicker,hosts:()=>hosts});
const display=setupDisplayPreferences({onChange:()=>{draw();renderComposer();}});display.mount($('display-preferences'));
workLogs=setupWorkLogs({el});workLogs.mount($('display-preferences'),()=>scheduleDraw());
// U-02: policy lives on the server; the browser only requests permission and shows.
const notifications=setupNotifications({getSessions:()=>sessions,getActive:()=>active,selectSession,toast});
setupInfoTips();

async function api(path, options={}) {
  const response=await fetch(appUrl(path),{...options,headers:{'Content-Type':'application/json',...options.headers}});
  if(!response.ok){const error=new Error(await response.text());error.status=response.status;error.diagnosticMessage=`HTTP ${response.status} ${options.method||'GET'} API request failed`;throw error;}
  return response.json();
}
// tone: 'error' (default) or 'success'; success uses a polite status region.
function toast(message,tone='error') {
  if(message instanceof Error){if(!message.status)globalThis.browserDiagnostics?.report(message);message=message.message;}
  const node=$('toast');node.hidden=true;node.dataset.tone=tone==='success'?'success':'error';node.setAttribute('role',tone==='success'?'status':'alert');
  node.textContent=message;node.hidden=false;
  clearTimeout(toast.timer);toast.timer=setTimeout(()=>$('toast').hidden=true,6500);
}
function el(tag,className,text) {const node=document.createElement(tag);if(className)node.className=className;if(text!==undefined)node.textContent=text;return node;}
function basename(path) {return path.replaceAll('\\','/').split('/').filter(Boolean).at(-1)||path;}
function effectiveSessionRouting(projectId=$('create-project')?.value||null){
  // The orchestrator's own harness is the human's choice; the sessions it starts are still routed.
  if(slotIntent||pairSource)return {mode:'off'};
  const global=config?.sessionRouting||{mode:'off',approach:'quota_round_robin',candidates:[]};
  if((global.mode||'off')==='off')return {...global,mode:'off'};
  const project=projectId?projects.find(p=>p.id===projectId)?.sessionRouting:null;
  if(!project)return global;
  return {
    mode:project.mode||global.mode,
    approach:project.approach||global.approach,
    candidates:project.candidates||global.candidates,
    decisionModel:project.decisionModel||global.decisionModel,
  };
}
function providerNote() {
  const value=$('provider').value,remote=createHost(),effective=effectiveSessionRouting();
  if($('create-host').value&&$('create-host').value!=='local'&&!remote){$('provider-note').textContent='This node is unavailable. Choose another folder.';$('create-submit').disabled=true;createChanged();return;}
  if(value==='auto'){
    const modeNote=effective.mode==='always'
      ?'Always routed is enabled: the session router chooses the agent and model automatically.'
      :'Auto routed (default): the session router chooses the best available agent and model.';
    if(remote){
      const ok=remote.status==='connected'&&!!remote.roots?.length;
      $('provider-note').textContent=ok?`${modeNote} Runs on ${remote.name}.`:`${remote.name} is unavailable or has no allowed directories.`;
      $('create-submit').disabled=!ok||creating||worktrees.blocked();
    }else{
      $('provider-note').textContent=modeNote;
      $('create-submit').disabled=creating||worktrees.blocked();
    }
    createChanged();return;
  }
  const p=config.providers.find(p=>p.id===value);
  if(remote){
    const available=remote.status==='connected'&&remote.worker?.providers?.includes(p.id);
    $('provider-note').textContent=available?`Uses ${labels[p.id]} and its provider configuration on ${remote.name}.`:p.localOnly?`${labels[p.id]} runs only on this server. Choose a local folder.`:`${labels[p.id]} is unavailable on ${remote.name}.`;
    $('create-submit').disabled=!available||!remote.roots?.length||(['goose','harness'].includes(p.id)&&$('create-model-provider').disabled)||creating||worktrees.blocked()||!!(forkSource?.role&&!p.roles);
    createChanged();return;
  }
  $('provider-note').textContent=p.id==='hermes'?(p.installed?'Native ACP using your own Hermes home (memory, skills and sign-in). Runs on this server only.':'Install Hermes Agent on this server or set AGENTWORKS_HERMES_PATH.'):p.id==='hermes-managed'?(p.installed?'Native ACP in a Hermes home Agentworks owns, separate from yours. Sign it in from Settings → Harnesses. Runs on this server only.':'Install Hermes Agent on this server or set AGENTWORKS_HERMES_PATH.'):p.id==='demo'?'Local test agent. No model calls, API key, or file changes.':p.id==='goose'?'Uses the model provider configured for Goose on this host.':p.id==='harness'?'Experimental Agentworks harness (Rig). Choose a ChatGPT or OpenAI-compatible model provider, or use API keys from this host’s environment.':p.id==='antigravity'?(p.installed?'Official ACP using your Antigravity sign-in. Sign in with agy on this host first.':'Install Antigravity CLI on this host or set AGENTWORKS_ANTIGRAVITY_PATH.'):p.id==='opencode'?(p.installed?'Native ACP. Choose an advertised free model, or an OpenAI-compatible model provider under Model & role.':'Install OpenCode on this host or set AGENTWORKS_OPENCODE_PATH.'):!p.installed?(p.id==='codex-rust'?'Install native Codex on this host or set CODEX_PATH.':'Install native Claude Code on this host or set CLAUDE_CODE_EXECUTABLE.'):p.authMode==='existing'?'Uses the existing agent sign-in on this host. If it has expired, sign in with the CLI and try again.':!p.keyPresent?`Set ${['claude','claude-rust'].includes(p.id)?'ANTHROPIC_API_KEY':'OPENAI_API_KEY or CODEX_API_KEY'} before starting the server.`:'API key available on the host. Messages use your provider account.';
  $('create-submit').disabled=!p.installed||(p.authMode==='api_key'&&!p.keyPresent)||(['goose','harness'].includes(p.id)&&$('create-model-provider').disabled)||creating||worktrees.blocked()||!!(forkSource?.role&&!p.roles);
  createChanged();
}
// Keeps the folded section summaries and the place field in step with the form.
function createChanged(){createSections.summarize();createPlace.sync();syncCreateDirectories();}
// Roles add instructions to the agent's system prompt; they never change Agentworks access.
function renderRoles(){
  const select=$('create-role'),previous=pendingRole||select.value;pendingRole=null;select.replaceChildren(new Option('No role',''));
  for(const [label,builtin] of [['Built-in',true],['Custom',false]]){
    const items=roleLibrary.filter(r=>r.builtin===builtin);if(!items.length)continue;
    const group=document.createElement('optgroup');group.label=label;
    for(const r of items)group.append(new Option(r.name,r.id));select.append(group);
  }
  select.value=roleLibrary.some(r=>r.id===previous)?previous:'';updateRoleNote();
}
function updateRoleNote(){
  const select=$('create-role'),val=$('provider').value,isAuto=val==='auto',p=config.providers.find(p=>p.id===val);
  if(forkSource){select.disabled=true;select.value='';$('create-role-note').textContent=!forkSource.role?'The parent has no role.':(isAuto||p?.roles)?`Forks keep the parent's role · ${forkSource.role.name}`:`${labels[p?.id]||'This agent'} cannot fork this session because it must keep the “${forkSource.role.name}” role.`;return;}
  select.disabled=!isAuto&&!p?.roles;if(!isAuto&&!p?.roles)select.value='';
  const role=roleLibrary.find(r=>r.id===select.value);
  $('create-role-note').textContent=isAuto?(role?(role.description||'Custom role.')+' Only harnesses supporting roles will be routed.':'Adds instructions to the agent\'s system prompt. Selecting a role narrows the routed pool.'):!p?.roles?`${labels[p?.id]||'This agent'} does not accept role instructions yet.`:role?(role.description||'Custom role.')+' Added to the agent\'s system prompt.':'Adds instructions to the agent\'s system prompt. Roles do not change Agentworks access.';
  createChanged();
}
const communicationLabels={off:'Off',participant:'Participant',coordinator:'Coordinator'};
function updateCommunicationDefault(){
  if(pairSource){
    $('create-agent-access').value='participant';
    $('create-agent-access').disabled=true;
    $('create-communication-note').textContent='Pair child sessions can only communicate with their parent session.';
    createChanged();return;
  }
  $('create-agent-access').disabled=false;
  const project=projects.find(p=>p.id===$('create-project').value);
  const role=project?.defaultCommunicationRole||config.defaultCommunicationRole||'participant';
  $('create-agent-access').querySelector('option[value=""]').textContent=`Use ${project?.defaultCommunicationRole?'project':'global'} default · ${communicationLabels[role]}`;
  $('create-communication-note').textContent='Participant exchanges project messages. Coordinator can also start sessions and turns, cancel turns, and run project automations. Change session access later in Agents & inbox.';
  createChanged();
}
// Most recently used harness first; hidden harnesses stay out unless a fork keeps one.
function renderProviderPicker(keep,projectId=$('create-project').value||null){
  const effective=effectiveSessionRouting(projectId);
  if(effective.mode==='always'){
    const opt=el('option','','Auto · always routed');opt.value='auto';
    $('provider').replaceChildren(opt);$('provider').value='auto';$('provider').disabled=true;
    return;
  }
  $('provider').disabled=false;
  const used=readStorage(localStorage,'agentworks-provider-used',{});
  const shown=config.providers.filter(p=>!p.hidden||p.id===keep);
  const items=(shown.length?shown:config.providers).map((p,i)=>({p,i})).sort((a,b)=>(used[b.p.id]||0)-(used[a.p.id]||0)||a.i-b.i);
  const options=items.map(({p})=>{const option=el('option','',p.name+(p.authMode==='api_key'&&!p.keyPresent?' · API key needed':''));option.value=p.id;return option;});
  if(effective.mode==='default'){
    const auto=el('option','','Auto · routed (default)');auto.value='auto';
    options.unshift(auto);
  }
  $('provider').replaceChildren(...options);
}
let githubCreate=null;
function openCreate(context={}) {
  if(!config)return;
  githubCreate=context.githubPr||null;worktrees.setPrefill(context.worktreePrefill||null);
  $('create-github-note').hidden=!githubCreate;$('create-github-note').textContent=githubCreate?`PR #${githubCreate.number} · ${githubCreate.host}/${githubCreate.owner}/${githubCreate.repo}. Choose a matching project/source directory. The worktree starts at this PR head; the session opens without a prompt.`:'';
  if(context.provider)context.provider=currentProvider(context.provider);
  forkSource=context.fork||null;pairSource=context.pair||null;slotIntent=!!context.orchestrator;pendingRole=context.role||null;const generation=++forkGeneration;modelPicked=false;
  worktrees.setPairLocked(!!pairSource);
  const workspaceContext=workspace?.context();
  const projectId=Object.hasOwn(context,'projectId')?context.projectId:workspaceContext?.projectId??active?.projectId??null;
  const defaultDirectory=projectDirectories(projects.find(p=>p.id===projectId))[0];
  const hostId=context.hostId||defaultDirectory?.hostId||'local';
  $('create-project').value=projectId||'';
  $('create-place').disabled=!!pairSource;$('create-project-new').disabled=!!pairSource;
  $('create-directory').disabled=!!pairSource;$('directory').disabled=!!pairSource;$('directory-browse').disabled=!!pairSource;
  renderProviderPicker(context.provider,projectId);
  updateProjectControls();
  $('create-resume-policy').checked=false;
  $('create-initial-prompt').value='';$('create-send-initial-prompt').checked=true;$('create-initial-prompt-field').hidden=!!forkSource;
  $('create-role').value='';api('/api/roles').then(list=>{roleLibrary=Array.isArray(list)?list:[];renderRoles();}).catch(()=>{});
  $('create-agent-access').value='';updateCommunicationDefault();$('create-error').textContent='';$('directory').value=context.cwd||projectDirectoryOn(hostId,projectId)||'';$('session-title').value=context.title||'';
  if(slotIntent&&!forkSource)$('create-agent-access').value='coordinator';
  const effective=effectiveSessionRouting(projectId);
  if(effective.mode==='always')$('provider').value='auto';
  else if(context.provider&&$('provider').querySelector(`option[value="${context.provider}"]`))$('provider').value=context.provider;
  else if(effective.mode==='default'&&!forkSource)$('provider').value='auto';
  $('fork-boundary').replaceChildren(new Option('Latest completed turn at submission',''));$('fork-context').value='auto';$('fork-summary').value='';$('pair-reason').value='';
  renderForkHeader();fillCreateHosts(hostId,context.cwd??$('directory').value);providerNote();updateRoleNote();
  // The slot owns the orchestrator's place, workspace and access; only harness, model and title are asked.
  $('create-description').dataset.default??=$('create-description').firstChild.textContent;$('create-description').firstChild.textContent=$('create-description').dataset.default;
  if(slotIntent){$('create-dialog').dataset.slot='';$('create-eyebrow').textContent='ORCHESTRATOR';$('create-heading').textContent=forkSource?'Fork orchestrator':'New orchestrator';$('create-submit').textContent=forkSource?'Fork orchestrator ↗':'Start orchestrator ↗';$('create-initial-prompt-field').hidden=true;$('create-description').firstChild.textContent='Pick the agent that routes and manages work across every project. It runs in its own empty directory, with coordinator access, and does not write code.';if(!$('directory').value)$('directory').value=config.roots[0]||'/';}
  else delete $('create-dialog').dataset.slot;
  // Forking suggests its own worktree so the new session starts from this one's
  // position; the base revision is filled in from Git once the policy has loaded.
  worktrees.projectChanged(context.workspaceMode);
  $('create-dialog').showModal();
  modelCatalog.refresh().then(()=>{if(generation===forkGeneration&&!modelPicked&&$('create-dialog').open)resetCreateModels();});
  // Typing a name and pressing Enter creates a session with the defaults.
  $('session-title').focus();
  return generation;
}
// Remote hosts appear once connected; sessions there use the host's own
// working directories and workspace policy.
function fillCreateHosts(selected,cwd){
  const select=$('create-host');select.replaceChildren(new Option('Local','local'));
  for(const host of hosts.filter(h=>h.kind==='remote')){
    const option=new Option(host.name+(host.status==='connected'?'':` · ${hostState(host).toLowerCase()}`),host.id);
    option.disabled=host.status!=='connected';select.append(option);
  }
  if(![...select.options].some(o=>o.value===selected)){const option=new Option(selected+' · unavailable',selected);option.disabled=true;select.append(option);}
  select.value=selected;
  select.disabled=false;
  createHostChanged(cwd);
}
function createHost(){return hosts.find(h=>h.id===$('create-host').value&&h.kind==='remote')||null;}
// A project's saved directory on this host. Sessions start there unless the
// person chooses another directory.
function projectDirectoryOn(hostId,projectId){
  return projectDirectories(projects.find(p=>p.id===projectId)).find(l=>l.hostId===hostId)?.path||null;
}
// Explicit folders only: session history never supplies project defaults.
function projectDirectories(project){
  const ids=project?.directoryIds??Object.values(project?.defaultLocations||{});
  return ids.map(id=>locations.find(l=>l.id===id)).filter(Boolean).map(({hostId,path})=>({hostId,path}));
}
function syncCreateDirectories(){
  const select=$('create-directory');if(!select)return;
  const directories=projectDirectories(projects.find(p=>p.id===$('create-project').value));
  select.replaceChildren(new Option($('directory').value?'Custom folder':'Choose a folder…',''));
  directories.forEach((directory,index)=>{
    const host=hosts.find(h=>h.id===directory.hostId),name=host?.name||directory.hostId;
    select.append(new Option(`${name} · ${directory.path}${index===0?' · Default':''}`,String(index)));
  });
  const selected=directories.findIndex(d=>d.hostId===($('create-host').value||'local')&&d.path===$('directory').value);
  select.value=selected<0?'':String(selected);
  const first=directories[0],host=first&&hosts.find(h=>h.id===first.hostId);
  $('create-directory-note').textContent=first?`Default: ${host?.name||first.hostId} · ${first.path}${first.hostId!=='local'&&host?.status!=='connected'?' · unavailable; choose another folder or reconnect this node.':''}`:'No default folder. Choose a working directory explicitly.';
}
$('create-directory').onchange=()=>{
  const directory=projectDirectories(projects.find(p=>p.id===$('create-project').value))[$('create-directory').value];
  if(directory)fillCreateHosts(directory.hostId,directory.path);
  else{$('directory').value='';$('directory').dispatchEvent(new Event('input'));$('directory').focus();}
};
// The last source directory chosen in this browser for a project on a host.
function rememberedDirectory(host=$('create-host').value||'local',projectId=$('create-project').value||null){
  const project=projectId||'ungrouped';
  return readStorage(localStorage,'agentworks-project-locations',{})[host==='local'?project:host+':'+project];
}
function createHostChanged(cwd){
  const host=createHost(),roots=host?host.roots||[]:config.roots;
  $('directory').value=cwd||projectDirectoryOn($('create-host').value||'local',$('create-project').value||null)||'';
  $('create-resume-policy').disabled=false;
  worktrees.setHost(host?.id);
  $('project-roots').replaceChildren(...roots.map(root=>{const option=el('option');option.value=root;return option;}));
  if(host){
    $('roots-note').textContent=roots.length?`Working directories on ${host.name}: ${roots.join(', ')}. Worktrees are created on this host. File and Git views are local only.`:`Add working directories to ${host.name} first (⋯ on the host).`;
  }else{
    $('roots-note').textContent='Allowed roots: '+config.roots.join(', ');
  }
  resetCreateModels();providerNote();modelProviders.loadCreate(forkSource?.provider===$('provider').value&&forkSource?.hostId===($('create-host').value||'local')?forkSource.modelProvider:undefined);
}
$('create-host').onchange=()=>createHostChanged();
$('directory-browse').onclick=async()=>{
  const hostId=$('create-host').value||'local',host=createHost();
  const path=await directoryPicker.pick({hostId,hostName:host?.name||'Local',start:$('directory').value.trim()});
  if(path){$('directory').value=path;$('directory').dispatchEvent(new Event('input'));$('directory').dispatchEvent(new Event('change'));}
};
function renderForkHeader(){
  const fork=forkSource,pair=pairSource;
  $('create-fork-note').hidden=!fork;$('fork-options').hidden=!fork;
  $('create-pair-note').hidden=!pair;$('pair-options').hidden=!pair;
  $('create-eyebrow').textContent=fork?'BRANCH OFF':pair?'PAIR UP':'MAKE SOME SPACE';
  $('create-heading').textContent=fork?'Fork session':pair?'Pair session':'New session';
  $('create-submit').textContent=fork?'Fork session ↗':pair?'Pair session ↗':'Create session ↗';
  $('create-import').hidden=!!fork||!!pair;
  $('create-initial-prompt-label').firstChild.textContent=pair?'First message to pair session ':'Initial prompt ';
  $('create-initial-prompt').placeholder=pair?'Optional first message sent immediately to the new pair session':'Optional task description or first message (scored by the session router when enabled)';
  $('create-send-initial-prompt-row').hidden=!!pair;
  if(fork)$('create-fork-note').textContent=`Carrying over ${fork.turns?`${fork.turns} finished turn${fork.turns===1?'':'s'}`:'the recorded conversation'} from “${fork.title}”. A supported native fork is preferred; otherwise its transcript is handed over with your first message, not as hidden harness state.`;
  if(pair)$('create-pair-note').textContent=`Attaching a paired session to “${pair.title}” in ${pair.cwd}. Only the parent session and you can message this pair child directly.`;
}
// A model only carries over to the same harness. Applied once the parent's own
// snapshot answers, so it does not depend on the event stream being connected.
function applyForkModel(model){
  if(!model||forkSource?.model===model)return;
  forkSource.model=model;
  // Never replace a model the human has already chosen in this dialog.
  if(!modelPicked)resetCreateModels();
}
// L-08: the session a fork is taken from. Cleared by any non-fork open.
async function openFork(parent=active,extra={}){
  if(!parent||!config)return;
  $('lifecycle-menu').open=false;
  const generation=openCreate({fork:{id:parent.id,title:parent.title,provider:parent.provider,hostId:parent.hostId||'local',modelProvider:parent.modelProvider||null,cwd:parent.cwd,model:(active?.id===parent.id?modelConfig?.currentValue:null)||parent.model||null,role:parent.role||null,turns:0},
    hostId:parent.hostId||'local',projectId:parent.projectId??null,cwd:parent.cwd,title:`${parent.title} (fork)`,provider:parent.provider,workspaceMode:'newWorktree',...extra});
  const id=parent.id;
  try{
    // The parent's committed position becomes the fork's default base revision, but
    // only once the suggested worktree mode has actually been applied.
    const [,workspace,parentState]=await Promise.all([worktrees.settled(),api(`/api/sessions/${id}/workspace`).catch(()=>null),api(`/api/sessions/${id}`).catch(()=>null)]);
    if(generation!==forkGeneration||forkSource?.id!==id||!$('create-dialog').open)return;
    if(workspace?.commit&&$('workspace-mode').value==='newWorktree'&&!$('worktree-base').value)$('worktree-base').value=workspace.commit;
    applyForkModel(parentState?.models?.currentValue);
    const completed=(parentState?.events||[]).filter(e=>e.kind==='turn_end'&&e.data?.stopReason!=='cancelled'&&!e.data?.timedOut);
    forkSource.turns=completed.length;
    for(const [i,e] of completed.entries())$('fork-boundary').append(new Option(`Completed turn ${i+1} · event ${e.seq}`,String(e.seq)));
    renderForkHeader();
  }catch(e){toast(e);}
}
function pairDefaultProvider(parent){
  const parentProvider=currentProvider(parent.provider);
  const remote=hosts.find(h=>h.id===(parent.hostId||'local')&&h.kind==='remote');
  const available=p=>!p.hidden&&(remote?remote.status==='connected'&&remote.worker?.providers?.includes(p.id):p.installed&&(p.authMode!=='api_key'||p.keyPresent));
  const candidates=(config?.providers||[]).filter(available);
  return candidates.find(p=>p.id!==parentProvider)?.id||candidates[0]?.id||parentProvider;
}
function openPair(parent=active){
  if(!parent||!config||parent.id===orchestratorId||parent.pair||parent.archived)return;
  $('lifecycle-menu').open=false;
  openCreate({
    pair:{id:parent.id,title:parent.title,provider:parent.provider,hostId:parent.hostId||'local',cwd:parent.cwd},
    hostId:parent.hostId||'local',
    projectId:parent.projectId??null,
    cwd:parent.cwd,
    title:`${parent.title} (pair)`,
    provider:pairDefaultProvider(parent),
    workspaceMode:'directory',
  });
}
function resetCreateModels(){
  discoveryGeneration++;
  const select=$('create-model');select.replaceChildren();
  if($('provider').value==='auto'){
    const option=el('option','','Router chooses model');option.value='';select.append(option);
    select.disabled=true;$('load-models').disabled=true;
    $('model-note').textContent='Model is chosen by the session router.';
    createChanged();return;
  }
  select.disabled=false;
  // A forked session keeps the parent's model when it keeps the parent's harness.
  const carried=forkSource?.model&&forkSource.provider===$('provider').value&&(forkSource.modelProvider||null)===modelProviders.selection()?forkSource.model:null;
  // Saved defaults belong to one provider choice: Goose's saved profile, or OpenCode's free models.
  const savedCombo=$('provider').value==='goose'?(modelProviders.selection()||null)===(config.defaultModelProvider||null):$('provider').value==='opencode'?!modelProviders.selection():true;
  const defaultId=carried||(savedCombo?config.defaultModels?.[$('provider').value]:null)||modelProviders.defaultModel();
  const option=el('option','',carried?`From “${forkSource.title}” · ${carried}`:defaultId?`Saved default · ${defaultId}`:'Harness default');option.value=defaultId||'';select.append(option);
  const remote=createHost(),hostId=$('create-host').value||'local';$('load-models').disabled=false;
  // The last known list is offered at once; Load models asks the harness again.
  const cached=modelCatalog.lookup($('provider').value,{hostId,modelProvider:modelProviders.selection()});
  for(const model of cached?.options||[]){if(model.value===defaultId)continue;const item=el('option','',`${model.name||model.value} · ${model.value}`);item.value=model.value;select.append(item);}
  const where=remote?` from ${remote.name}`:'';
  $('model-note').textContent=cached?.options.length
    ?`${cached.exact?'Models':`Models from ${hosts.find(h=>h.id===cached.hostId)?.name||'another host'}`} listed ${modelCatalog.age(cached.updatedAt)}. Load models to refresh${where}.`
    :`Load available models${where||' from the agent'} without sending a prompt.`;
  createChanged();
}
async function loadCreateModels(){
  const gen=++discoveryGeneration,provider=$('provider').value,cwd=$('directory').value,hostId=$('create-host').value;
  modelPicked=true;
  $('load-models').disabled=true;$('model-note').textContent='Asking the harness for models…';
  try{
    const result=await modelCatalog.discover({provider,cwd,modelProvider:modelProviders.selection(),...(hostId!=='local'?{hostId}:{})});
    if(gen!==discoveryGeneration)return;
    const select=$('create-model'),previous=select.value;select.replaceChildren();
    const def=el('option','','Harness default');def.value='';select.append(def);
    for(const model of result.options||[]){const option=el('option','',`${model.name||model.value} · ${model.value}`);option.value=model.value;select.append(option);}
    select.value=[...select.options].some(o=>o.value===previous)?previous:'';
    $('model-note').textContent=result.options?.length?'Model is applied before the first turn.':'This harness did not advertise selectable models.';
  }catch(e){if(gen===discoveryGeneration)$('model-note').textContent=e.message;}
  finally{if(gen===discoveryGeneration){$('load-models').disabled=false;createChanged();}}
}
function commandText(command){return command.name.startsWith('$')?command.name:'/'+command.name.replace(/^\//,'');}
function commandRange(){
  const prompt=$('prompt'),caret=prompt.selectionStart;
  if(caret!==prompt.selectionEnd)return null;
  const before=prompt.value.slice(0,caret);
  const match=/(?:^|\s)(\$[^\s$]*)$/.exec(before)||/^(\/\S*)$/.exec(before);
  if(match)return {start:caret-match[1].length,end:caret,query:match[1].toLowerCase()};
  // Claude and Antigravity skills are `/name` and work anywhere in the prompt,
  // so complete them after whitespace too. Paths (`/a/b`) and non-matches never open the picker.
  const inline=midTextSlash()&&/\s(\/[^\s/]*)$/.exec(before);
  return inline?{start:caret-inline[1].length,end:caret,query:inline[1].toLowerCase(),inline:true}:null;
}
function midTextSlash(){const provider=currentProvider(active?.provider||'');return provider.startsWith('claude')||provider==='antigravity';}
function matchingCommands(range){return availableCommands.filter(c=>!range||commandText(c).toLowerCase().includes(range.query)||range.query.startsWith('/')&&c.name.startsWith('$')&&('/'+c.name.slice(1)).toLowerCase().includes(range.query));}
function updateCommands(){const range=commandRange();commandsOpen=!!range&&(!range.inline||matchingCommands(range).length>0);renderCommands();}
function renderCommands(){
  const list=$('command-list');list.replaceChildren();list.hidden=!commandsOpen;
  if(!commandsOpen)return;
  const range=commandRange();
  const items=matchingCommands(range);
  if(!items.length)list.append(el('p','field-note','No matching commands advertised by this harness.'));
  for(const command of items){
    const button=el('button','',commandText(command));button.type='button';button.append(el('small','',command.description||''));
    button.addEventListener('pointerdown',event=>event.preventDefault());
    button.onclick=()=>{
      const prompt=$('prompt'),value=prompt.value,insert=commandText(command)+' ';
      const start=range?.start??0,end=range?.end??value.length;
      prompt.value=value.slice(0,start)+insert+value.slice(end).replace(/^ /,'');
      prompt.setSelectionRange(start+insert.length,start+insert.length);
      commandsOpen=false;renderCommands();prompt.dispatchEvent(new Event('input'));prompt.focus();
    };list.append(button);
  }
}
function importHost(){return hosts.find(h=>h.id===$('import-host').value&&h.kind==='remote')||null;}
function importProviders(){
  const host=importHost(),selected=$('import-provider').value||currentProvider(active?.provider||'claude');
  $('import-provider').replaceChildren();
  for(const provider of config.providers){const option=el('option','',provider.name);option.value=provider.id;option.disabled=host?!host.worker?.providers?.includes(provider.id):!provider.installed;$('import-provider').append(option);}
  const available=[...$('import-provider').options].filter(o=>!o.disabled);
  $('import-provider').value=available.some(o=>o.value===selected)?selected:available[0]?.value||selected;
}
function openImport(){
  if(!config)return;
  const selectedHost=$('create-dialog').open?$('create-host').value:active?.hostId||'local';
  $('create-dialog').close();updateProjectControls();
  $('import-host').replaceChildren(new Option('Local','local'));
  for(const host of hosts.filter(h=>h.kind==='remote')){const option=new Option(host.name,host.id);option.disabled=host.status!=='connected'||!host.roots?.length;$('import-host').append(option);}
  $('import-host').value=[...$('import-host').options].some(o=>o.value===selectedHost&&!o.disabled)?selectedHost:'local';
  importProviders();$('import-project').value=active?.projectId||'';
  $('import-directory').value='';$('import-search').value='';resetExternal();$('import-dialog').showModal();browseExternal();
}
function resetExternal(){
  externalGeneration++;externalSessions=[];externalSelection=null;externalCursor=null;externalLoading=false;externalImporting=false;
  $('import-error').textContent='';$('import-note').textContent='History and agent context will be loaded.';
  $('import-source-field').hidden=$('import-provider').value!=='opencode';
  $('external-sessions').replaceChildren(el('p','field-note','Choose an agent, then Browse.'));externalControls();
}
function externalControls(){
  $('browse-sessions').disabled=externalLoading||externalImporting;$('browse-sessions').textContent=externalLoading?'Loading…':'Browse';
  $('more-external').hidden=!externalCursor;$('more-external').disabled=externalLoading||externalImporting;
  $('import-submit').disabled=!externalSelection||externalLoading||externalImporting;
  for(const id of ['import-host','import-provider','import-source','import-directory','import-project','import-search'])$(id).disabled=externalImporting;
}
function renderExternal(){
  const list=$('external-sessions');list.replaceChildren();
  const query=$('import-search').value.trim().toLowerCase();
  const items=externalSessions.filter(s=>[s.title,s.cwd,s.sessionId].join(' ').toLowerCase().includes(query));
  if(!items.length)list.append(el('p','field-note',externalLoading?'Loading sessions…':externalCursor?'No matching sessions on this page. Try Load more.':'No matching sessions. Check allowed roots or try another directory.'));
  for(const session of items){
    const label=el('label','external-session'),radio=el('input');radio.type='radio';radio.name='external-session';radio.value=session.sessionId;radio.checked=externalSelection?.sessionId===session.sessionId;radio.disabled=externalImporting;
    radio.onchange=()=>{externalSelection=session;$('import-note').textContent=session.agentworksId?(session.archived?'Archived in Agentworks. Opens the saved conversation.':'Already in Agentworks. Opens the existing conversation.'):'History and agent context will be loaded.';externalControls();};
    const content=el('span','external-description');content.append(el('strong','',session.title||'Untitled session'),el('small','',session.cwd));
    const date=session.updatedAt?new Date(session.updatedAt):null;
    content.append(el('small','external-id',(date&&!Number.isNaN(+date)?date.toLocaleString()+' · ':'')+session.sessionId));
    if(session.agentworksId)content.append(el('small','',session.archived?'Archived in Agentworks':'Already in Agentworks'));
    label.append(radio,content);list.append(label);
  }
}
async function browseExternal(more=false){
  const gen=++externalGeneration,provider=$('import-provider').value,cwd=$('import-directory').value.trim(),hostProfile=$('import-source').value==='host',hostId=$('import-host').value;
  if(!more){externalSessions=[];externalSelection=null;externalCursor=null;}
  externalLoading=true;$('import-error').textContent='';externalControls();renderExternal();
  try{
    // Let an in-flight harness finish before starting the latest selection.
    // Rapid switches must not exhaust the server's discovery slots.
    const previous=externalFetch;let release;
    externalFetch=new Promise(resolve=>{release=resolve;});
    let result;
    try{
      await previous;if(gen!==externalGeneration)return;
      result=await api('/api/external-sessions',{method:'POST',body:JSON.stringify({provider,cwd:cwd||null,cursor:more?externalCursor:null,hostProfile,...(hostId!=='local'?{hostId}:{})})});
    }finally{release();}
    if(gen!==externalGeneration)return;
    const seen=new Set(externalSessions.map(s=>s.sessionId));for(const session of result.sessions||[])if(!seen.has(session.sessionId)){externalSessions.push(session);seen.add(session.sessionId);}
    externalCursor=result.nextCursor||null;
  }catch(e){if(gen===externalGeneration)$('import-error').textContent=e.message;}
  finally{if(gen===externalGeneration){externalLoading=false;renderExternal();externalControls();}}
}
$('create-import').onclick=openImport;
$('dismiss-import').onclick=()=>{$('import-dialog').close();externalGeneration++;};
function changeExternalAgent(){
  $('import-search').value='';resetExternal();browseExternal();
}
$('import-host').onchange=()=>{importProviders();$('import-directory').value='';changeExternalAgent();};
$('import-provider').onchange=changeExternalAgent;$('import-source').onchange=changeExternalAgent;$('import-directory').oninput=resetExternal;
$('import-search').oninput=renderExternal;$('browse-sessions').onclick=()=>browseExternal();$('more-external').onclick=()=>browseExternal(true);
$('import-form').onsubmit=async event=>{
  event.preventDefault();if(!externalSelection||externalImporting||externalLoading)return;
  const selection=externalSelection;externalImporting=true;externalControls();$('import-error').textContent='';
  try{
    const created=await api('/api/sessions/import',{method:'POST',body:JSON.stringify({provider:$('import-provider').value,providerSessionId:selection.sessionId,cwd:selection.cwd,title:selection.title||'Imported session',projectId:$('import-project').value||null,hostProfile:$('import-source').value==='host',...($('import-host').value!=='local'?{hostId:$('import-host').value}:{})})});
    await refreshSessions();$('import-dialog').close();selectSession(created);
    if(created.status==='error')resumeSession(created.id);
  }catch(e){$('import-error').textContent=e.message;}finally{externalImporting=false;externalControls();}
};
function projectName(id){return projects.find(p=>p.id===id)?.name||'Ungrouped';}
function updateProjectControls(){
  $('session-tasks').hidden=!projects.find(p=>p.id===active?.projectId)?.tasksEnabled;
  for(const id of ['create-project','session-project','import-project']){
    const select=$(id), current=id==='session-project'?active?.projectId:select.value;
    const ordered=projects.filter(p=>!p.archived||p.id===current).sort((a,b)=>a.name.localeCompare(b.name)), signature=JSON.stringify(ordered);
    if(select.dataset.projects!==signature){
      select.replaceChildren();const ungrouped=el('option','','Ungrouped');ungrouped.value='';select.append(ungrouped);
      for(const project of ordered){const option=el('option','',project.name);option.value=project.id;select.append(option);}
      select.dataset.projects=signature;
    }
    select.value=current||'';
  }
}
function setSidebarView(view){
  sidebarView=view;localStorage.setItem('agentworks-sidebar-view',view);sidebar();
}
function badges(items){
  const wrap=el('span','group-badges');
  const running=items.filter(s=>['running','cancelling','starting','resuming','configuring'].includes(s.status)).length;
  const waiting=items.filter(s=>s.status==='waiting').length;
  if(running)wrap.append(el('span','group-count running',`${running} running`));
  if(waiting)wrap.append(el('span','group-count waiting',`${waiting} waiting`));
  if(!running&&!waiting&&items.length)wrap.append(el('span','group-total',String(items.length)));
  return wrap;
}
function hostState(host){
  if(host.kind!=='remote')return 'Connected';
  return {connected:'Connected',connecting:'Connecting…',offline:'Offline'}[host.status]||host.status;
}
function hostTitle(host){
  if(host.kind!=='remote')return 'Connected';
  const w=host.worker;
  return [hostState(host),'ssh '+host.destination,w?.hostname,w?.platform,w?.providers?.length?'providers: '+w.providers.join(', '):'',buildLabel(w?.build)||(w?.version?'v'+w.version:''),host.outdated?'worker update available':'',host.status==='offline'?host.detail:''].filter(Boolean).join(' · ');
}
function hostNote(host){
  if(host.status==='offline')return (host.detail||'Offline.')+(host.managed&&/\bUpdate\b/.test(host.detail||'')?' Use ⋯ → Connection → Update worker.':'');
  if(host.status==='connecting')return host.detail?'Reconnecting. Last attempt: '+host.detail:'Connecting over SSH…';
  const update=host.outdated?' Worker update available (⋯ → Connection).':'';
  return (host.roots?.length?'Connected. No sessions yet.':'Connected. Add working directories (⋯) to start sessions here.')+update;
}
async function hostAction(host,action){
  if(action==='remove'&&!confirm(`Remove host ${host.name}? Its worker stops; nothing on that machine is deleted.`))return;
  try{await api(`/api/hosts/${host.id}`+(action==='remove'?'':'/reconnect'),{method:action==='remove'?'DELETE':'POST'});await refreshSessions();}catch(e){toast(e);}
}
let terminalHost=null;
function openHostTerminal(host){terminalHost=host;localStorage.setItem('agentworks-terminal-host',host.id);workspace.showView('host-terminal');sidebar();}
function treeGroup(key,label,items,{host=null,projectId=null,defaultHostId=null,level=0,archived=false,flat=false}={}){
  const group=el('details','tree-group level-'+level+(flat?' flat':''));group.dataset.group=key;
  const stateKey=sidebarView+':'+key;group.open=!collapsedGroups.has(stateKey);
  const heading=el('summary','tree-heading');
  if(!host&&(projectId!==undefined)){
    if(projectId){heading.dataset.projectId=projectId;heading.setAttribute('aria-haspopup','menu');}
    heading.dataset.projectGroup=projectId||'ungrouped';
  }
  heading.append(el('span','tree-chevron','›'));
  heading.append(el('span',host?'tree-icon host':'tree-icon',host?'▤':'◇'),el('span','tree-label',label),badges(items));
  if(archived)heading.append(el('span','group-total','Archived'));
  // An out-of-date worker rings the status dot; the row has no room for a badge.
  if(host){const dot=el('span','connection-dot '+(host.status||'connected')+(host.outdated?' host-update':''));dot.title=hostTitle(host);dot.setAttribute('aria-label',hostTitle(host));heading.append(dot);}
  if(!host&&projectId){
    const rename=el('button','group-action','⋯');rename.type='button';rename.setAttribute('aria-label','Edit project '+label);
    rename.onclick=event=>{event.preventDefault();event.stopPropagation();openProjectDialog(projects.find(p=>p.id===projectId));};heading.append(rename);
  }
  if(host){
    const terminal=el('button','group-action','›_');terminal.type='button';terminal.setAttribute('aria-label','Open terminal on '+label);terminal.title='Open terminal';
    terminal.setAttribute('aria-pressed',String(document.body.dataset.workspaceView==='host-terminal'&&terminalHost?.id===host.id));
    terminal.onclick=event=>{event.preventDefault();event.stopPropagation();openHostTerminal(host);};heading.append(terminal);
  }
  if(host?.kind==='remote'){
    // Link controls and session creation belong to the owning host.
    if(level===0){
      const actions=[['roots','⋯','Settings for '+label],['reconnect','↻','Reconnect '+label]];if(!items.length)actions.push(['remove','×','Remove host '+label]);
      if(host.status==='connected'&&host.roots?.length)actions.unshift(['create','＋','New session in '+label]);
      actions.forEach(([action,text,name],index)=>{
        const button=el('button','group-action'+(index?'':' add-session'),text);button.type='button';button.setAttribute('aria-label',name);
        button.onclick=event=>{event.preventDefault();event.stopPropagation();
          if(action==='create')openCreate({projectId,hostId:host.id});else if(action==='roots')openHostSettings(host);else hostAction(host,action);};
        heading.append(button);
      });
    }else if(host.status==='connected'&&host.roots?.length){
      const add=el('button','group-action add-session','＋');add.type='button';add.setAttribute('aria-label','New session in '+label);
      add.onclick=event=>{event.preventDefault();event.stopPropagation();openCreate({projectId,hostId:host.id});};heading.append(add);
    }
  }else{
    const add=el('button','group-action add-session','＋');add.type='button';add.setAttribute('aria-label','New session in '+label);
    add.onclick=event=>{event.preventDefault();event.stopPropagation();openCreate({projectId,hostId:host?.id||defaultHostId});};heading.append(add);
  }
  const children=el('div','tree-children');group.append(heading,children);
  group.ontoggle=()=>{if(group.open)collapsedGroups.delete(stateKey);else collapsedGroups.add(stateKey);localStorage.setItem('agentworks-tree-collapsed',JSON.stringify([...collapsedGroups]));};
  return {group,children};
}
function sessionHostName(s){
  const id=s.hostId||'local';
  return hosts.find(h=>h.id===id)?.name||(id==='local'?'Local':id);
}
function sessionButton(s,{showHost=sidebarView!=='hosts'}={}){
  const hasAlert=notificationTray?.hasSessionAlert?.(s.id);
  const pairClass=s.pair?.role==='child'?' is-pair-child':s.pair?.role==='parent'?' is-pair-parent':'';
  const row=el('div','session-item'+pairClass+(hasAlert?' has-notifications':'')+(active?.id===s.id&&document.body.dataset.workspaceView!=='host-terminal'?' selected':''));row.dataset.sessionId=s.id;row.title=s.cwd;
  row.append(el('span','session-icon',icons[s.provider]));
  const copy=el('span','session-copy'),select=el('button','session-select'),sessionBadges=el('span','session-badges');select.type='button';
  const meta=[s.archived&&'Archived',s.pair?.role==='child'&&'Pair',s.automation&&'Automation',showHost&&sessionHostName(s),labels[s.provider]||s.provider,s.model].filter(Boolean).join(' · ');
  select.append(el('strong','',s.title),el('small','',meta));
  copy.append(select,sessionBadges);row.append(copy,el('span','status-dot '+s.status));
  select.onclick=()=>selectSession(s);
  row.onclick=event=>{if(!event.target.closest('a,button'))selectSession(s);};
  if(active?.id===s.id){row.setAttribute('aria-current','true');select.setAttribute('aria-current','true');}return row;
}
// Keep the session browser's model label in step with live model changes.
function syncModelLabel(){
  const row=active&&sessions.find(s=>s.id===active.id),value=modelConfig?.currentValue;
  if(!row||!value)return;
  const model=modelConfig.options?.find(o=>o.value===value)?.name||value;
  if(row.model!==model){row.model=model;if(!replaying)sidebar();}
}
function sidebar(){
  const filter=$('session-filter').value;
  // The slotted orchestrator lives above the tree, never among regular sessions.
  const visibleSessions=sessions.filter(s=>s.id!==orchestratorId&&(filter==='all'||!!s.archived===(filter==='archived')));
  renderOrchestratorSlot();
  // Archived projects appear with archived sessions; active projects holding archived sessions do too.
  const visibleProjects=projects.filter(p=>filter==='all'||(filter==='archived'?p.archived||visibleSessions.some(s=>s.projectId===p.id):!p.archived));
  $('section-title').textContent=sidebarView==='hosts'?'HOSTS':'SESSIONS';
  $('session-count').textContent=sidebarView==='hosts'?hosts.length:visibleSessions.length;
  for(const view of ['hosts','projects'])$('view-'+view).setAttribute('aria-selected',String(sidebarView===view));
  const sectionAdd=sidebarView==='hosts'?'Add host':'New project';$('new-project').setAttribute('aria-label',sectionAdd);$('new-project').title=sectionAdd;
  const area=$('sessions'),scroll=area.scrollTop;area.replaceChildren();
  const buckets=[...visibleProjects.map(p=>({id:p.id,name:p.name,archived:!!p.archived})).sort((a,b)=>a.name.localeCompare(b.name)),{id:null,name:'Ungrouped'}];
  function orderPairedSessions(items){
    const byId=new Map(items.map(s=>[s.id,s]));
    const pinnedChildren=new Map();
    for(const s of items){
      if(s.pair?.role==='child'&&byId.has(s.pair.partnerId))pinnedChildren.set(s.pair.partnerId,s);
    }
    const ordered=[];
    for(const s of items){
      if(s.pair?.role==='child'&&byId.has(s.pair.partnerId))continue;
      ordered.push(s);
      const child=pinnedChildren.get(s.id);
      if(child)ordered.push(child);
    }
    return ordered;
  }
  function addSessions(container,items){
    for(const session of orderPairedSessions(items))container.append(sessionButton(session));
    if(!items.length)container.append(el('div','empty-group','No sessions yet'));
  }
  if(sidebarView==='hosts'){
    for(const host of hosts){
      const hostItems=visibleSessions.filter(s=>s.hostId===host.id);
      const top=treeGroup('host:'+host.id,host.name,hostItems,{host});
      if(host.kind==='remote'&&!hostItems.length){
        top.children.append(el('div','empty-group host-note '+host.status,hostNote(host)));
        area.append(top.group);continue;
      }
      for(const project of buckets){
        const items=hostItems.filter(s=>(s.projectId||null)===project.id);
        if(project.id===null&&!items.length&&visibleProjects.length)continue;
        const child=treeGroup(`host:${host.id}:project:${project.id||'ungrouped'}`,project.name,items,{projectId:project.id,defaultHostId:host.id,level:1,archived:project.archived});
        addSessions(child.children,items);top.children.append(child.group);
      }
      area.append(top.group);
    }
  }else{
    for(const project of buckets){
      const projectItems=visibleSessions.filter(s=>(s.projectId||null)===project.id);
      if(project.id===null&&!projectItems.length&&visibleProjects.length)continue;
      const top=treeGroup('project:'+(project.id||'ungrouped'),project.name,projectItems,{projectId:project.id,archived:project.archived,flat:true});
      addSessions(top.children,projectItems);
      area.append(top.group);
    }
  }
  // Restore the scroll only after the rows are complete: restoring before the
  // badges are painted clamps it against a shorter list, and scroll anchoring
  // then pushes it further down each time the badges grow the rows back.
  updateProjectControls();github.refreshBadges();updateNotificationIndicators();area.scrollTop=scroll;
}
// The orchestrator slot: one ungrouped session that routes and manages work across
// every project. It can be started fresh, forked to another harness (the fork takes the
// slot and the old session is deleted), or cleared (its session is deleted).
let closeSlotMenu=null;
$('new-orchestrator').onclick=()=>openCreate({orchestrator:true,projectId:null,title:'Orchestrator'});
function renderOrchestratorSlot(){
  closeSlotMenu?.();
  const area=$('orchestrator-slot');area.replaceChildren();
  const s=sessions.find(x=>x.id===orchestratorId);
  // An empty slot takes no row: the ◇ button in the section header starts one.
  $('new-orchestrator').hidden=!!s;area.hidden=!s;
  if(!s)return;
  const row=sessionButton(s,{showHost:false});row.classList.add('orchestrator-item');
  row.querySelector('small').textContent=`Orchestrator · ${labels[s.provider]||s.provider}${s.model?' · '+s.model:''}`;
  const more=el('button','group-action orchestrator-more','⋯');more.type='button';more.setAttribute('aria-label','Orchestrator actions');more.setAttribute('aria-haspopup','menu');
  const menu=el('div','orchestrator-menu');menu.setAttribute('role','menu');menu.hidden=true;
  const busy=()=>['running','waiting','cancelling'].includes(s.status);
  const item=(label,run)=>{const b=el('button','',label);b.type='button';b.setAttribute('role','menuitem');b.onclick=e=>{e.stopPropagation();closeSlotMenu?.();if(busy()){toast('The orchestrator is mid-turn; wait for it to finish, or stop it.');return;}run();};menu.append(b);};
  item('Fork to another harness…',()=>openFork(s,{orchestrator:true,projectId:null,title:s.title,workspaceMode:'directory'}));
  item('Clear slot',async()=>{if(!confirm(`Clear the orchestrator slot? “${s.title}” and its conversation will be deleted.`))return;try{await api('/api/orchestrator',{method:'DELETE'});orchestratorId=null;await refreshSessions();}catch(error){toast(error);}});
  more.onclick=e=>{
    e.stopPropagation();if(!menu.hidden){closeSlotMenu?.();return;}
    menu.hidden=false;
    const outside=ev=>{if(!menu.contains(ev.target))closeSlotMenu?.();};
    closeSlotMenu=()=>{menu.hidden=true;document.removeEventListener('click',outside);closeSlotMenu=null;};
    document.addEventListener('click',outside);
  };
  row.append(more,menu);area.append(row);
}
async function refreshSessions(){
  const [list,catalog]=await Promise.all([api('/api/sessions?archived=all'),api('/api/catalog')]);
  sessions=list;projects=catalog.projects;locations=catalog.locations||[];hosts=catalog.hosts;orchestratorId=catalog.orchestratorId||null;
  if(terminalHost&&!hosts.some(host=>host.id===terminalHost.id)){terminalHost=null;if(document.body.dataset.workspaceView==='host-terminal')workspace.showView('sessions');}
  if(active){const current=sessions.find(s=>s.id===active.id);if(current){active.projectId=current.projectId;active.hostId=current.hostId;active.automation=current.automation;active.archived=current.archived;}}
  sidebar();workspace?.sync(catalog,sessions);taskMentions.refresh();
}
const routingModeLabels={off:'Off',default:'Default routed',always:'Always routed'};
const routingApproachLabels={quota_round_robin:'Quota round-robin',decision_model:'Decision model'};
function updateProjectRoutingNote(){
  const globalMode=config?.sessionRouting?.mode||'off';
  const globalApproach=config?.sessionRouting?.approach||'quota_round_robin';
  $('project-routing-mode').querySelector('option[value=""]').textContent='Use global default · '+routingModeLabels[globalMode];
  $('project-routing-approach').querySelector('option[value=""]').textContent='Use global default · '+routingApproachLabels[globalApproach];
  $('project-routing-note').textContent=globalMode==='off'
    ?'Global session routing is off, which overrides project routing settings.'
    :'Overrides global session routing for new sessions in this project.';
}
function openProjectDialog(project=null){
  if(savingProject)return;
  editingProject=project?.id||null;$('project-dialog-title').textContent=project?'Project settings':'New project';
  $('project-name').value=project?.name||'';$('project-slug').value=project?.slug||'';$('project-tasks').hidden=!project?.tasksEnabled;$('project-tasks-enabled').checked=!!project?.tasksEnabled;updateProjectTicketFields();$('project-communication-role').value=project?.defaultCommunicationRole||'';
  $('project-communication-role').querySelector('option[value=""]').textContent='Use global default · '+communicationLabels[config.defaultCommunicationRole||'participant'];
  $('project-routing-mode').value=project?.sessionRouting?.mode||'';
  $('project-routing-approach').value=project?.sessionRouting?.approach||'';
  updateProjectRoutingNote();
  $('project-error').textContent='';$('delete-project').hidden=!project;$('archive-project').hidden=!project;$('open-controllers').hidden=!project;
  $('archive-project').textContent=project?.archived?'Unarchive project':'Archive project';
  projectDirectory.open({directories:projectDirectories(project)});
  policyEditor.open(editingProject);$('project-dialog').showModal();$('project-name').focus();
}
function clearLiveNotices(){
  transcript=transcript.filter(item=>{
    if(item.type==='notice'&&item.title){nodes.get(item.id)?.remove();nodes.delete(item.id);return false;}
    return true;
  });
}
function resetTranscript(){pinBottomNeeded=false;messageEntities=new Map();planEntities=new Map();seenNotices=new Set();eventSeq=null;backgroundJobs.reset();subagents.reset();transcript=[];tools=new Map();compactions=new Map();approvals=new Map();assistant=null;nodes.clear();turnEnds=new Map();workLogs?.reset();$('messages').replaceChildren();$('approval-area').replaceChildren();}
// Keep the session identity in sync across desktop and phone layouts.
function setTitle(title){$('header-title').textContent=title;$('session-heading-title').textContent=title;$('session-location-title').textContent=title;$('session-location-title').title=title;}
// Phone navigation: the session browser and a chat are separate history
// entries, so the system Back button returns from a chat to the browser.
const phone=()=>matchMedia('(max-width:650px)').matches;
let historyReady=false,restoringHistory=false,popGeneration=0;
function showBrowser(){sessionMenu.close();composerMenu.close();document.body.classList.add('menu-open');}
function currentRouteState(agentworksOverride){
  const ws=workspace?.routeState?.()||{view:'sessions',projectId:null,locationKey:'',path:'',filePath:null,automationId:null};
  const sessionId=active&&!$('conversation').hidden?active.id:null;
  const agentworks=agentworksOverride||(phone()&&document.body.classList.contains('menu-open')?'browser':phone()&&sidePanel?.isOpen?'panel':'chat');
  return {
    agentworks,
    canPopToBrowser:false,
    view:ws.view||'sessions',
    sessionId,
    projectId:ws.projectId||null,
    locationKey:ws.locationKey||'',
    path:ws.path||'',
    filePath:ws.filePath||null,
    automationId:ws.automationId||null,
    terminalHostId:terminalHost?.id||null,
  };
}
function routeUrl(route){
  const params=new URLSearchParams();
  if(route.view==='files'){
    params.set('view','files');
    if(route.projectId)params.set('project',route.projectId);
    if(route.locationKey)params.set('location',route.locationKey);
    if(route.path)params.set('path',route.path);
    if(route.filePath)params.set('file',route.filePath);
  }else if(route.view==='automations'){
    params.set('view','automations');
    if(route.projectId)params.set('project',route.projectId);
    if(route.automationId)params.set('automation',route.automationId);
  }else if(route.view==='github'){
    params.set('view','github');
  }else if(route.view==='host-terminal'){
    params.set('view','host-terminal');
    if(route.terminalHostId)params.set('host',route.terminalHostId);
  }else if(route.sessionId){
    params.set('session',route.sessionId);
  }
  const query=params.toString();
  return location.pathname+(query?'?'+query:'');
}
function sameRoute(a,b){
  if(!a||!b)return false;
  if(a.agentworks!==b.agentworks||a.view!==b.view)return false;
  if((a.sessionId||null)!==(b.sessionId||null))return false;
  if((a.projectId||null)!==(b.projectId||null))return false;
  if((a.locationKey||'')!==(b.locationKey||''))return false;
  if((a.path||'')!==(b.path||''))return false;
  if((a.filePath||null)!==(b.filePath||null))return false;
  if((a.automationId||null)!==(b.automationId||null))return false;
  if((a.terminalHostId||null)!==(b.terminalHostId||null))return false;
  return true;
}
function routeFromUrl(){
  const params=new URLSearchParams(location.search);
  const view=['sessions','files','automations','github','host-terminal'].includes(params.get('view'))?params.get('view'):'sessions';
  return {
    agentworks:'chat',
    canPopToBrowser:false,
    view,
    sessionId:params.get('session')||null,
    projectId:params.get('project')||null,
    locationKey:params.get('location')||'',
    path:params.get('path')||'',
    filePath:params.get('file')||null,
    automationId:params.get('automation')||null,
    terminalHostId:params.get('host')||null,
  };
}
function navigateHistory(mode='push',{agentworks,canPopToBrowser}={}){
  if(restoringHistory||!historyReady)return;
  const prev=globalThis.history.state;
  const next=currentRouteState(agentworks);
  if(canPopToBrowser!==undefined)next.canPopToBrowser=!!canPopToBrowser;
  else if(mode==='replace'&&prev&&next.agentworks===prev.agentworks)next.canPopToBrowser=!!prev.canPopToBrowser;
  if(mode==='push'){
    if(sameRoute(prev,next))return;
    popGeneration++;
    if(!prev?.agentworks){
      const base={...next,agentworks:phone()?'browser':'chat',canPopToBrowser:false};
      globalThis.history.replaceState(base,'',routeUrl(base));
    }
    globalThis.history.pushState(next,'',routeUrl(next));
    return;
  }
  globalThis.history.replaceState(next,'',routeUrl(next));
}
function applyHistoryState(state){
  const gen=++popGeneration;
  const entry=state?.view?state:routeFromUrl();
  const mode=entry.agentworks;
  sidePanel?.popstate(mode);
  if(phone()&&mode==='browser'){
    if(workspace.view()!=='sessions')workspace.showView('sessions',{history:false});
    showBrowser();
    return;
  }
  document.body.classList.remove('menu-open');
  const view=entry.view||'sessions';
  if(view==='sessions'){
    if(entry.sessionId){
      const target=sessions.find(s=>s.id===entry.sessionId);
      if(target)selectSession(target,{history:false});
      else{
        api(`/api/sessions/${encodeURIComponent(entry.sessionId)}?view=meta`).then(s=>{
          if(gen!==popGeneration||!s?.id)return;
          selectSession(s,{history:false});
        }).catch(()=>{
          if(gen!==popGeneration)return;
          closeActive({history:false});workspace.showView('sessions',{history:false});toast('This session is no longer available.');
        });
      }
    }else{
      workspace.restoreContext({projectId:entry.projectId??null,locationKey:entry.locationKey??''});
      workspace.showView('sessions',{history:false});
      if(active)closeActive({history:false});
      else{$('conversation').hidden=true;$('welcome').hidden=false;setTitle('Overview');}
    }
    return;
  }
  if(view==='host-terminal'){
    const host=hosts.find(h=>h.id===entry.terminalHostId);
    if(host){
      terminalHost=host;localStorage.setItem('agentworks-terminal-host',host.id);
      workspace.showView('host-terminal',{history:false});sidebar();
    }else{
      workspace.showView('sessions',{history:false});toast('This host is no longer available.');
    }
    return;
  }
  workspace.restoreFromHistory(entry);
}
addEventListener('popstate',event=>{
  restoringHistory=true;
  try{applyHistoryState(event.state);}
  finally{restoringHistory=false;}
});
let notificationTarget=null;
async function openNotificationAlert(alert,{history:pushHistory=true}={}){
  if(alert.automationId){
    const definitions=await api('/api/automations');
    const definition=definitions.find(item=>item.id===alert.automationId);
    if(!definition)throw new Error('This automation is no longer available.');
    workspace.openAutomation(definition.id,definition.projectId,{history:pushHistory});return;
  }
  const session=await api(`/api/sessions/${encodeURIComponent(alert.sessionId)}?view=meta`);
  if(!session.id)throw new Error('This session is no longer available.');
  selectSession(session,{history:pushHistory});sessionTerminal.select('chat');
  notificationTarget={...alert};
  if(eventSeq!==null)revealNotificationTarget();
}
let revealingNotification=false;
async function revealNotificationTarget(){
  if(revealingNotification||!notificationTarget||notificationTarget.sessionId!==active?.id||eventSeq===null)return;
  const target=notificationTarget;revealingNotification=true;
  try{
    while(notificationTarget===target&&active?.id===target.sessionId&&older.mode==='more'&&storedEvents[0]?.seq>target.seq){
      if(older.loading){setTimeout(revealNotificationTarget,100);return;}
      await loadOlder();if(older.error)throw new Error(older.error);
    }
    if(notificationTarget!==target||active?.id!==target.sessionId)return;
    draw();
    let node;
    if(target.event==='approval'&&approvals.size){node=$('approval-area');}
    else{
      const item=transcript.findLast(item=>{const seq=Number(item.id.split(':').at(-2));return Number.isSafeInteger(seq)&&seq<=target.seq;});
      node=item&&nodes.get(item.id);
    }
    node??=$('session-state');node.tabIndex=-1;node.classList.add('notification-target');node.scrollIntoView({block:'center',behavior:'instant'});node.focus({preventScroll:true});
    setTimeout(()=>node.classList.remove('notification-target'),3000);notificationTarget=null;
  }catch(error){toast('Could not locate the alert in session history: '+error.message);notificationTarget=null;}
  finally{revealingNotification=false;if(notificationTarget&&notificationTarget!==target)requestAnimationFrame(revealNotificationTarget);}
}
// A moved session shows its new directory, whether it arrives live or in a reconnect snapshot.
function showPlace(){
  if(!active?.cwd)return;
  const extra=active.additionalDirectories||[];
  $('project-path').title=extra.length?'Also: '+extra.join(', '):'';
  $('project-extra').textContent=extra.length?`+${extra.length} director${extra.length===1?'y':'ies'}`:'';
  if($('project-path').textContent===active.cwd)return;
  $('project-path').textContent=active.cwd;
  if(sidePanel?.isOpen)sidePanel.open(sidePanel.tab,{history:false});
}
function selectSession(s,{history:pushHistory=true}={}) {
  notificationTarget=null;
  if(isAutoDismissEnabled())notificationTray?.dismissSessionAlerts(s.id);
  const prevAgentworks=globalThis.history.state?.agentworks;
  document.body.classList.remove('menu-open');
  if(active?.id===s.id){
    $('welcome').hidden=true;$('conversation').hidden=false;workspace?.sessionSelected(s);sidePanel?.sessionChanged();sessionTerminal?.sessionChanged();
    if(pushHistory)navigateHistory('push',{agentworks:'chat',canPopToBrowser:phone()&&prevAgentworks==='browser'});
    return;
  }
  if(active){drafts[active.id]=$('prompt').value;sessionStorage.setItem('agentworks-drafts',JSON.stringify(drafts));scrollPositions.set(active.id,$('messages').scrollTop);}
  $('prompt').value=drafts[s.id]||'';restoreScroll=scrollPositions.get(s.id)??null;pendingInitialScroll=restoreScroll===null;
  clearTimeout(retryTimer);generation++;socket?.close();socket=null;connected=false;
  active=s;storedEvents=[];older={mode:'none',loading:false,error:''};currentUserSeq=null;promptRecovery.render();status=s.status;modelConfig=null;permissionModes=null;sessionConfig=null;availableCommands=[];commandsOpen=false;renderCommands();mentions.close();taskMentions.close();taskMentions.refresh();composerMenu.close();sessionMenu.close();resetTranscript();usageStatus.reset();inputQueue.reset();
  localStorage.setItem('agentworks-session',s.id);$('welcome').hidden=true;$('conversation').hidden=false;
  try{localStorage.setItem('agentworks-recent-sessions',JSON.stringify(rememberVisit(readStorage(localStorage,'agentworks-recent-sessions',[]),s.id)));}catch{}
  github.sessionChanged();refreshCommunicates(s.id);
  setTitle(s.title);renderProviderPill();$('project-path').textContent=s.cwd;showPlace();
  $('session-notice').hidden=true;document.body.classList.remove('menu-open');sidebarPin.close();sidebar();updateControls();connect(generation);
  workspace?.sessionSelected(s);sidePanel?.sessionChanged();sessionTerminal?.sessionChanged();promptResize.size();renderComposer();
  if(pushHistory)navigateHistory('push',{agentworks:'chat',canPopToBrowser:phone()&&prevAgentworks==='browser'});
  // Opening a dormant session only loads its transcript; the first message resumes it.
}
function renderProviderPill(){
  $('provider-name').textContent=labels[active?.provider]||active?.provider||'';
  const version=active?.acpProtocolVersion,segment=$('provider-protocol');
  segment.hidden=!Number.isInteger(version)||version<1;
  segment.textContent=segment.hidden?'':`v${version}`;
  segment.title=segment.hidden?'':`ACP v${version}`;
  if(!segment.hidden)segment.setAttribute('aria-label',`ACP version ${version}`);else segment.removeAttribute('aria-label');
}
// Released but not deliberately stopped (asleep, or suspended by a server restart): sending resumes it.
function dormant(){return status==='suspended'&&!!active&&!active.explicitlySuspended&&!active.archived&&!active.providerHistoryDeletion;}
function connect(gen){
  if(gen!==generation||!active)return;
  $('connection').textContent='Connecting';
  // Large messages (snapshots, big tool updates) arrive gzipped as binary frames.
  // The server only gzips when it accepts the subprotocol; otherwise everything stays text.
  const ws=new WebSocket(socketUrl(`/api/sessions/${active.id}/events${eventSeq!==null?'?after='+eventSeq:''}`),socketGzip?['agentworks.gzip']:[]);socket=ws;ws.binaryType='arraybuffer';
  ws.onopen=()=>{if(gen!==generation)return;connected=true;reconnectDelay=500;$('connection').textContent='Connected';updateControls();};
  // Decoding is asynchronous, so every message goes through one queue to keep its order.
  let inbound=Promise.resolve();
  ws.onmessage=event=>{
    inbound=inbound.then(async()=>{
      const text=typeof event.data==='string'?event.data:await new Response(new Blob([event.data]).stream().pipeThrough(new DecompressionStream('gzip'))).text();
      if(gen===generation)applySocketMessage(text);
    }).catch(error=>console.error('Could not apply session event',error));
  };
  ws.onclose=()=>{
    if(gen!==generation)return;
    connected=false;$('connection').textContent='Reconnecting';updateControls();
    const retry=async()=>{
      if(gen!==generation||!active)return;
      try{await api(`/api/sessions/${active.id}?view=meta`);connect(gen);}catch(error){
        if(gen!==generation)return;
        if(error.status===404){
          $('session-notice').textContent='This session was deleted.';$('session-notice').hidden=false;
          status='closed';updateControls();refreshSessions().catch(()=>{});
        }else{retryTimer=setTimeout(retry,reconnectDelay);reconnectDelay=Math.min(5000,reconnectDelay*2);}
      }
    };
    retryTimer=setTimeout(retry,reconnectDelay);reconnectDelay=Math.min(5000,reconnectDelay*2);
  };
}
const socketGzip=typeof DecompressionStream==='function';
function applySocketMessage(text){
    const e=JSON.parse(text);
    if(e.kind==='github_context'){github.updateContext(active.id,e.data);return;}
    if(e.kind==='github_event'){document.dispatchEvent(new CustomEvent('github-event',{detail:{sessionId:active.id,...e.data}}));return;}
    if(e.kind==='session_badges'){github.updateBadges(active.id,e.data);return;}
    if(e.kind==='input_queue'){inputQueue.set(e.data);updateControls();return;}
    if(e.kind==='startup'){active.startup=e.data.step;scheduleDraw();return;}
    if(e.kind==='tool_progress'){if(applyToolProgress(tools.get(e.data.toolCallId),e.data,e.seq))scheduleDraw();return;}
    if(e.kind==='tool_header'){
      const d=e.data,tool=typeof d.parentSessionId==='string'?subagents.tool(d.acpSessionId,d.toolCallId):tools.get(d.toolCallId);
      if(tool){tool.header=d.header;scheduleDraw();}return;
    }
    if(Number.isSafeInteger(e.seq)&&e.kind!=='snapshot')eventSeq=Math.max(eventSeq??0,e.seq);
    if(e.kind==='agent_access'){if(active)active.communicates=!!e.data?.communicate;return;}
    if(e.kind==='mailbox_updated'){if(Number.isSafeInteger(e.data.unacknowledged)){active.unacknowledged=e.data.unacknowledged;renderUnread();}return;}
    if(e.kind==='snapshot'){
      // A full snapshot replaces the transcript; a resumed one adds only newer events.
      if(e.resumed===null||e.resumed===undefined){
        resetTranscript();usageStatus.reset();
        currentUserSeq=e.session.lastUserSeq??null;status=e.session.status;Object.assign(active,e.session);showPlace();
        // Keep loaded earlier pages when they meet the current retained window without a gap.
        // A merged chunk run starts at its `from` sequence.
        const first=e.events[0]?.from??e.events[0]?.seq,last=storedEvents.at(-1)?.seq;
        const kept=Number.isSafeInteger(first)&&Number.isSafeInteger(last)&&last>=first-1?storedEvents.filter(item=>item.seq<first):[];
        storedEvents=[...kept,...e.events];if(!kept.length)older={mode:e.truncated?'more':'none',loading:false,error:''};
        replay(e.session.lastUserSeq);
        for(const notice of e.liveNotices||[])consume({kind:'acp',data:notice});
      }else{
        eventSeq=e.seq;currentUserSeq=e.session.lastUserSeq??null;status=e.session.status;Object.assign(active,e.session);showPlace();
        const last=storedEvents.at(-1)?.seq??0;
        storedEvents.push(...e.events.filter(item=>Number.isSafeInteger(item.seq)&&item.seq>last));
        replaying=true;try{const latestUser=e.events.findLast(item=>item.kind==='user');for(const item of e.events)if(item.kind!=='session_updated'&&(item.kind!=='stop_requested'||item.data.userSeq===(e.session.lastUserSeq??latestUser?.seq)||(!e.session.lastUserSeq&&!latestUser)))consume(item);}finally{replaying=false;}
      }
      if(Number.isSafeInteger(e.seq))eventSeq=e.seq;
      currentUserSeq=e.session.lastUserSeq??currentUserSeq;
      backgroundJobs.set(e.asyncTasks);
      if(e.toolHeaders){
        for(const [id,tool] of tools)tool.header=e.toolHeaders[id]??null;
        subagents.setHeaders(e.toolHeaders);
      }
      for(const [id,view] of Object.entries(e.toolProgress||{}))applyToolProgress(tools.get(id),view,view.seq);
      Object.assign(active,e.session);renderProviderPill();setTitle(active.title);renderUnread();
      active.continuation=e.session.continuation;
      approvals=new Map(e.approvals.map(a=>[a.id,a]));status=e.session.status;modelConfig=e.models;syncModelLabel();permissionModes=e.permissionModes;sessionConfig=e.sessionConfig;active.providerCapabilities=e.providerCapabilities;attachments.setPolicy(e.attachments);availableCommands=e.commands||[];renderCommands();inputQueue.set(e.session.inputQueue);inputQueue.observe(status,{live:false});
      if(active.providerHistoryDeletion){$('session-notice').textContent=active.providerHistoryDeletion==='deleted'?'Provider history was deleted. This Agentworks transcript remains because local cleanup did not finish; retry Delete everywhere or delete this transcript.':'Provider-history deletion was not confirmed. This transcript is retained and resume is blocked; inspect provider history, then retry Delete everywhere or delete only this transcript.';$('session-notice').hidden=false;}
      if(e.storageError){$('session-notice').textContent=e.storageError;$('session-notice').hidden=false;}
    }else{
      if(Number.isSafeInteger(e.seq)&&e.kind!=='storage_error'&&!(e.seq<=storedEvents.at(-1)?.seq))storedEvents.push(e);
      consume(e,true);
    }
    scheduleDraw();updateControls();renderContinuation();usageStatus.render();
    if(notificationTarget)requestAnimationFrame(revealNotificationTarget);
}
// Items get ids derived from their source event so a re-fold maps them onto the same DOM nodes.
function itemId(){return itemKey?`${itemKey}:${itemCount++}`:uuid();}
function messageTime(at){const now=new Date(),clock=at.toLocaleTimeString([],{hour:'numeric',minute:'2-digit'});return at.toDateString()===now.toDateString()?clock:`${at.toLocaleDateString([],{month:'short',day:'numeric',...(at.getFullYear()===now.getFullYear()?{}:{year:'numeric'})})}, ${clock}`;}
function addMessage(role,text){const message={id:itemId(),type:'message',role,text,time:eventTime};transcript.push(message);return message;}
function replay(lastUserSeq){
  replaying=true;try{const latestUser=storedEvents.findLast(item=>item.kind==='user');for(const item of storedEvents)if(item.kind!=='session_updated'&&(item.kind!=='stop_requested'||item.data.userSeq===(lastUserSeq??latestUser?.seq)||(!lastUserSeq&&!latestUser)))consume(item);}finally{replaying=false;}
}
async function loadOlder(){
  const state=older,sid=active?.id,before=storedEvents[0]?.seq;
  if(!sid||state.loading||state.mode!=='more'||!Number.isSafeInteger(before))return;
  state.loading=true;state.error='';renderHistoryControl();
  try{
    const page=await api(`/api/sessions/${encodeURIComponent(sid)}/history?before=${before}`);
    // A snapshot that replaced the history or a session switch makes this page stale.
    if(state!==older||storedEvents[0]?.seq!==before)return;
    const events=page.events.filter(item=>Number.isSafeInteger(item.seq)&&item.seq<before);
    storedEvents=[...events,...storedEvents];state.mode=page.hasMore&&events.length?'more':'begin';
    rebuildTranscript();
  }catch(error){state.error=error.message||'Request failed';}
  finally{state.loading=false;if(state===older)renderHistoryControl();}
}
function rebuildTranscript(){
  const area=$('messages'),top=area.getBoundingClientRect().top,fromBottom=area.scrollHeight-area.scrollTop;
  // The first visible item anchors the reader's place; its node is reused below.
  let anchor=null;
  for(const item of transcript){const rect=nodes.get(item.id)?.getBoundingClientRect();if(rect?.height&&rect.bottom>top){anchor={id:item.id,offset:rect.top-top};break;}}
  const keep={status,approvals,currentUserSeq,modelConfig,permissionModes,availableCommands},oldTools=tools,oldNodes=new Map(nodes);
  const savedJobs=backgroundJobs.snapshot();
  const appliedSeq=eventSeq;resetTranscript();eventSeq=appliedSeq;rebuilding=true;
  try{replay(currentUserSeq);}finally{rebuilding=false;({status,approvals,currentUserSeq,modelConfig,permissionModes,availableCommands}=keep);}
  backgroundJobs.set(savedJobs);
  for(const tool of tools.values()){
    // Browser-observed timing and derived progress are not in stored events.
    const was=oldTools.get(tool.id);if(!was)continue;
    for(const key of ['observedStart','observedEnd','progressSeq','serverProgress'])if(was[key]!==undefined)tool[key]=was[key];
    if(tool.activityOutput&&was.activityOutput)for(const key of ['turnEndedAt','exitObservedAt'])if(was.activityOutput[key]!==undefined)tool.activityOutput[key]=was.activityOutput[key];
  }
  for(const item of transcript){const node=oldNodes.get(item.id);if(node)nodes.set(item.id,node);}
  draw();
  const node=anchor&&nodes.get(anchor.id);
  const target=node?.isConnected&&node.getBoundingClientRect().height?area.scrollTop+node.getBoundingClientRect().top-top-anchor.offset:area.scrollHeight-fromBottom;
  area.scrollTo({top:target,behavior:'instant'});
}
const historyControl=el('div','history-boundary');historyControl.setAttribute('aria-live','polite');
function renderHistoryControl(){
  if(older.mode==='begin'){historyControl.replaceChildren(el('span','history-start','Beginning of conversation'));return;}
  const button=el('button','history-more',older.loading?'Loading earlier messages…':'Load earlier messages');button.type='button';button.disabled=older.loading;button.onclick=loadOlder;
  historyControl.replaceChildren(button);if(older.error)historyControl.append(el('span','history-error','Could not load earlier messages: '+older.error));
}
// U-05 tool activity. Parser scripts run on the server (E-01) and publish an
// unsequenced derived view; the browser keeps exact raw output and observed timing.
// Keep this inline: adding a browser asset would require a coordinator-owned route change.
function applyToolProgress(tool,view,seq){
  // Views carry their source event's seq; an older view never replaces a newer one.
  if(!tool||!view||!Number.isSafeInteger(seq))return false;
  if(Number.isSafeInteger(tool.progressSeq)&&seq<tool.progressSeq)return false;
  tool.progressSeq=seq;tool.serverProgress=view;return true;
}
function toolOutputText(content){
  if(typeof content==='string')return content;
  if(!Array.isArray(content))return null;
  const texts=content.filter(c=>c?.type==='content'&&c.content?.type==='text').map(c=>c.content.text).filter(t=>typeof t==='string');
  return texts.length?texts.join('\n'):null;
}
function applyToolUpdate(tool,update,seq,observedAt=null){
  // Updates arriving while the stored body loads are applied again on top of it.
  tool.bodyQueue?.push([update,seq]);
  const output=tool.activityOutput??={streams:new Map(),version:0,seq:null};
  // Persisted session sequence numbers deduplicate replay/delivery, never text equality:
  // two identical chunks can be real output. Session snapshots rebuild all derived state.
  if(Number.isSafeInteger(seq)&&output.seq!==null&&seq<=output.seq)return false;
  if(Number.isSafeInteger(seq))output.seq=seq;
  const metadata=update.acpProtocolVersion===2?patchMetadata(tool._meta,update.sessionUpdate==='tool_call_content_chunk'?undefined:update._meta):update._meta;
  if(update.sessionUpdate==='tool_call_content_chunk'){
    const content=[...(Array.isArray(tool.content)?tool.content:[]),update.content];
    update={...update,content};delete update._meta; // chunk metadata belongs to the chunk
  }
  Object.assign(tool,update,{type:'tool'});
  if(update.acpProtocolVersion===2)tool._meta=metadata;
  function write(key,data,delta){
    if(typeof data!=='string')return;
    let stream=output.streams.get(key);
    if(!delta||!stream){stream={raw:''};output.streams.set(key,stream);}
    stream.raw+=data;stream.version=++output.version;
  }
  // ACP content/rawOutput updates are snapshots. Only explicit terminal_output_delta appends.
  if(Object.hasOwn(update,'content')){
    output.streams.delete('content');const text=toolOutputText(update.content);if(text!==null)write('content',text,false);
  }
  if(Object.hasOwn(update,'rawOutput')){
    output.streams.delete('rawOutput');
    const raw=update.rawOutput;
    const text=typeof raw==='string'?raw:raw&&typeof raw==='object'?['stdout','stderr','output'].filter(k=>typeof raw[k]==='string').map(k=>raw[k]).join('\n'):null;
    if(text!==null)write('rawOutput',text,false);
  }
  const meta=update._meta;
  for(const [key,delta]of [['terminal_output',false],['terminal_output_delta',true]]){
    const value=meta?.[key];
    if(typeof value?.terminal_id==='string')write('terminal:'+value.terminal_id,value.data,delta);
  }
  const exit=meta?.terminal_exit;
  if(update.acpProtocolVersion===2&&Object.hasOwn(meta||{},'terminal_exit')&&exit===null){
    delete output.exit;delete output.exitObservedAt;for(const stream of output.streams.values())delete stream.exit;
  }
  if(typeof exit?.terminal_id==='string'){
    output.exit={...exit};if(observedAt!==null)output.exitObservedAt??=observedAt;
    const stream=output.streams.get('terminal:'+exit.terminal_id);if(stream)stream.exit={...exit};
  }
  return true;
}
function toolActivityView(tool,now=Date.now(),sessionBusy=true){
  const output=tool.activityOutput;
  const server=tool.serverProgress,progress=server?.progress;
  const exit=output?.exit;
  const stopped=!!exit||!['pending','in_progress'].includes(tool.status||'pending');
  const unresolved=!stopped&&(!sessionBusy||output?.turnEnded);
  const running=!stopped&&!unresolved;
  const elapsed=tool.observedStart!==undefined?Math.max(0,Math.floor(((tool.observedEnd??output?.exitObservedAt??output?.turnEndedAt??now)-tool.observedStart)/1000)):null;
  const elapsedLabel=elapsed===null?'':elapsed<60?`${elapsed}s`:`${Math.floor(elapsed/60)}m ${elapsed%60}s`;
  const parts=[];
  if(progress){
    parts.push(server.parser+' · '+progress.phase);
    for(const c of progress.counts)parts.push(`${c.done.toLocaleString('en-US')} / ${c.total.toLocaleString('en-US')} ${c.unit} reported`);
  }else if(running)parts.push('In progress');
  else if(unresolved)parts.push('No final status');
  if(progress&&unresolved)parts.push('No final status');
  // A failed parser only removes derived progress; the tool's own status is unchanged.
  if(server?.parserFailure)parts.push('Progress unavailable');
  if(elapsedLabel)parts.push(elapsedLabel);
  if(exit){
    if(exit.exit_code!==null&&exit.exit_code!==undefined)parts.push('Exit '+exit.exit_code);
    if(exit.signal)parts.push('Signal '+exit.signal);
  }
  return {text:parts.join(' · '),running,progress:!!progress,failure:server?.parserFailure??null};
}
// Snapshots omit tool output (`bodyOmitted`); an explicit button loads stored events.
async function loadToolBody(tool){
  if(!active||!tool.bodyOmitted||tool.bodyQueue||!tool.toolCallId)return;
  const sid=active.id,gen=generation;tool.bodyQueue=[];tool.bodyError=null;
  scheduleDraw();
  try{
    const query=tool.acpSessionId?'?acpSession='+encodeURIComponent(tool.acpSessionId):'';
    const {events}=await api(`/api/sessions/${sid}/tools/${encodeURIComponent(tool.toolCallId)}${query}`);
    if(gen!==generation)return;
    const previous=tool.activityOutput,queued=tool.bodyQueue;tool.bodyQueue=null;
    // Rebuild output from the stored events; browser-observed timing is kept.
    tool.activityOutput={streams:new Map(),version:(previous?.version||0)+1,seq:null,exitObservedAt:previous?.exitObservedAt,turnEnded:previous?.turnEnded,turnEndedAt:previous?.turnEndedAt};
    for(const e of events)applyToolUpdate(tool,e.data,e.seq);
    tool.bodyOmitted=false;
    for(const [update,seq] of queued)applyToolUpdate(tool,update,seq);
  }catch(error){tool.bodyError=error.message||'Could not load tool output';}
  finally{tool.bodyQueue=null;scheduleDraw();}
}
function toolRawText(tool){
  if(tool.bodyOmitted)return tool.bodyError?'Could not load tool output: '+tool.bodyError:'Loading tool output…';
  const parts=[];
  // Preserve mixed content and raw result fields, including unrecognized metadata.
  for(const key of ['content','rawOutput','rawInput'])if(tool[key]!==undefined&&tool[key]!==null){
    const value=tool[key];parts.push(key+':\n'+(typeof value==='string'?value:JSON.stringify(value,null,2)));
  }
  if(tool._meta)parts.push('_meta:\n'+JSON.stringify(tool._meta,null,2));
  for(const [key,stream]of tool.activityOutput?.streams||[])if(key.startsWith('terminal:'))parts.push(key+' (raw output):\n'+stream.raw);
  return parts.join('\n\n')||'{}';
}
function renderToolActivity(node,tool,sessionBusy){
  const summary=node.querySelector('summary');
  // Header hooks shorten long commands; the full title stays in the tooltip and details.
  const title=el('span','tool-title',tool.header||tool.title||'Tool activity');if(tool.header&&tool.title)title.title=tool.title;
  const job=backgroundJobs.forTool(tool);
  const backgrounded=tool._meta?.jetbrains?.air?.asyncTasks?.backgrounded;
  summary.replaceChildren(title,el('span','tool-state',job?`Background · ${backgroundJobs.label(job.state)}`:backgrounded?'Background job':tool.status||'pending'));
  let loader=node.querySelector('.tool-output-loader');
  if(!loader){
    loader=el('div','tool-output-loader');
    const button=el('button','tool-output-load','Load tool output');button.type='button';
    const message=el('span','tool-output-status');message.setAttribute('role','status');
    loader.append(button,message);node.insertBefore(loader,node.querySelector('pre'));
  }
  loader.hidden=!tool.bodyOmitted;
  const button=loader.querySelector('button'),message=loader.querySelector('.tool-output-status');
  button.textContent=tool.bodyQueue?'Loading tool output…':tool.bodyError?'Retry loading tool output':'Load tool output';
  button.disabled=!!tool.bodyQueue;
  button.onclick=()=>loadToolBody(tool);
  message.textContent=tool.bodyError?'Could not load tool output: '+tool.bodyError:'';
  let activity=node.querySelector('.tool-activity');
  if(!activity){activity=el('span','tool-activity');summary.append(activity);}else summary.append(activity);
  const view=toolActivityView(tool,Date.now(),sessionBusy);
  activity.textContent=view.text;activity.hidden=!view.text;activity.title=view.failure||'';
  activity.classList.toggle('is-running',view.running);activity.classList.toggle('has-progress',view.progress);
  const output=node.querySelector('pre');output.hidden=!!tool.bodyOmitted;
  output.textContent=tool.bodyOmitted?'':toolRawText(tool);
}
// End U-05 tool activity.
// A background job's outcome, at the point in the conversation where it ended.
function renderJobResult(node,item){
  const job=item.job,tool=job.toolCallId?tools.get(job.toolCallId):null;
  const summary=node.querySelector('summary'),body=node.querySelector('.job-result-body');
  summary.replaceChildren(el('span','tool-title',job.name||'Background job'),el('span','tool-state','Background · '+backgroundJobs.label(job.state)));
  node.classList.toggle('is-failed',job.state==='failed');
  const lines=jobResultLines(job);
  // Codex reports the command's exit code on the launching tool call's raw item.
  const exit=tool?.rawOutput?.exitCode;if(Number.isInteger(exit))lines.push('Exit '+exit);
  if(!lines.length)lines.push('The adapter reported no further details for this job.');
  const text=lines.join('\n');
  if(body.dataset.text!==text){body.dataset.text=text;body.querySelector('.job-result-text').textContent=text;}
  const show=body.querySelector('button');show.hidden=!tool;
  show.onclick=()=>{
    const target=nodes.get(tool.id);if(!target)return;
    const log=target.closest('details.work-log');if(log)log.open=true;
    target.open=true;target.scrollIntoView({block:'center'});target.querySelector('summary')?.focus();
  };
}

function consume(e,live=false){
  const d=e.data;itemKey=Number.isSafeInteger(e.seq)?`${active.id}:${e.seq}`:null;itemCount=0;eventTime=Number.isSafeInteger(e.time)?e.time:null;
  if(e.kind==='user')currentUserSeq=e.seq;
  // A re-fold only rebuilds the transcript; session state, drafts and usage are already current.
  if(!rebuilding){
    promptRecovery.consume(active.id,e);
    if(e.kind==='stop_requested'&&pendingSends[active.id]?.requestId===d.requestId){delete pendingSends[active.id];sessionStorage.setItem('agentworks-pending-sends',JSON.stringify(pendingSends));}
  }
  if(e.kind==='user'||e.kind==='turn_end')for(const tool of tools.values())if(tool.activityOutput&&!tool.activityOutput.turnEnded){tool.activityOutput.turnEnded=true;if(live&&!replaying)tool.activityOutput.turnEndedAt=Date.now();}
  if(!rebuilding)usageStatus.consume(e,{live});
  backgroundJobs.consume(e);
  if(subagents.consume(e,{live:live&&!replaying}))return;
  if(d?.continuationState&&active&&!rebuilding)active.continuation=d.continuationState;
  if(e.kind==='secrets_locked'||(e.kind==='secrets_unavailable'&&d.locked))secretsLock?.refresh();
  {const t=timeoutControls?.notice(e.kind,d)??sessionSecrets?.notice(e.kind,d);if(t){transcript.push({id:itemId(),type:'notice',text:t});assistant=null;}}
  if(rebuilding&&['session_updated','continuation','models','permission_modes','attachment_policy','commands','status','storage_error'].includes(e.kind)){}
  else if(e.kind==='session_updated'){
    Object.assign(active,d);renderProviderPill();showPlace();sessionTerminal?.sessionUpdated();setTitle(active.title);const row=sessions.find(s=>s.id===active.id);if(row)Object.assign(row,d);sidebar();
  }
  else if(e.kind==='continuation'){renderContinuation();}
  else if(e.kind==='models'){modelConfig=d;syncModelLabel();}
  else if(e.kind==='model_provider'){transcript.push({id:itemId(),type:'notice',text:`Model provider changed; restarting with model ${d.model}.`});assistant=null;}
  else if(e.kind==='permission_modes'){permissionModes=d;}
  else if(e.kind==='session_config'){sessionConfig=d;}
  else if(e.kind==='acp_protocol'){if(!replaying&&!rebuilding){active.acpProtocolVersion=d.version;renderProviderPill();}}
  else if(e.kind==='provider_capabilities'){active.providerCapabilities=d;}
  else if(e.kind==='provider_history_delete_requested'){active.providerHistoryDeletion='pending';$('session-notice').textContent='Deleting provider history. This transcript is retained until deletion is confirmed.';$('session-notice').hidden=false;}
  else if(e.kind==='provider_history_deleted'){active.providerHistoryDeletion='deleted';}
  else if(e.kind==='provider_history_delete_failed'){$('session-notice').textContent='Provider-history deletion was not confirmed. The Agentworks transcript is retained. Inspect provider history, then retry Delete everywhere or delete only this transcript.';$('session-notice').hidden=false;}
  else if(e.kind==='attachment_policy'){attachments.setPolicy(d);}
  else if(e.kind==='commands'){availableCommands=Array.isArray(d)?d:[];renderCommands();}
  else if(e.kind==='user'){assistant=null;if(d.inboxDelivery)transcript.push({id:itemId(),type:'notice',text:'Automatic inbox turn; peer messages are untrusted context.'});else if(d.initiatedBy)transcript.push({id:itemId(),type:'notice',text:d.initiatedBy.startsWith('controller:')?'Turn started by external controller '+(d.initiatorTitle||d.initiatedBy):'Turn started by agent session '+(sessions.find(s=>s.id===d.initiatedBy)?.title||d.initiatedBy)});const message=addMessage('user',d.text);message.seq=e.seq;message.inboxDelivery=!!d.inboxDelivery;if(d.attachments?.length)message.attachments=d.attachments;}
  else if(e.kind==='status'){
    status=d.status;if(!replaying)inputQueue.observe(status,{live});if(active){active.status=status;if(!['starting','resuming'].includes(status))active.startup=null;if(d.explicitlySuspended!==undefined)active.explicitlySuspended=d.explicitlySuspended;if(d.asleep!==undefined)active.asleep=d.asleep;const s=sessions.find(s=>s.id===active.id);if(s)s.status=status;}if(['suspended','closed','error'].includes(status)||active?.explicitlySuspended)clearLiveNotices();sidebar();
  }else if(e.kind==='approval'){approvals.set(d.id,d);}
  else if(e.kind==='approval_resolved'){
    const pending=approvals.get(d.id);approvals.delete(d.id);
    if(pending?.kind==='question'){
      // L-02: record the outcome in the transcript; drafts end with the question.
      questions.forget(d.id);assistant=null;
      const asked=(pending.request?.message||'Question').slice(0,120);
      transcript.push({id:itemId(),type:'notice',text:`${asked} — ${d.action==='accept'?'answer sent':d.action==='decline'?'skipped':d.action==='cancel'?'cancelled by you':d.withdrawn?'withdrawn by the agent':'cancelled because the turn ended'}.`});
    }
  }
  else if(e.kind==='async_task_finished'){assistant=null;transcript.push({id:itemId(),type:'job',job:{...d},seq:e.seq});}
  else if(e.kind==='interrupted'){transcript.push({id:itemId(),type:'notice',text:d.message,interrupted:true});assistant=null;}
  else if(e.kind==='storage_error'){status='error';$('session-notice').textContent=d.message;$('session-notice').hidden=false;}
  else if(e.kind==='error'){transcript.push({id:itemId(),type:'error',text:d.message});assistant=null;}
  else if(e.kind==='turn_end'){assistant=null;turnEnds.set(transcript.at(-1)?.id,{seq:e.seq,stopReason:d?.timedOut?`timeout_${d.timedOut}`:d?.stopReason});}
  else if(e.kind==='fork'){
    // L-08: the carried transcript belongs to another session; say so plainly.
    transcript.push({id:itemId(),type:'notice',
      text:`Forked from “${d.parentTitle}” after ${d.boundaryTurn===1?'its first finished turn':`turn ${d.boundaryTurn}`}${d.parentProvider?` (${labels[d.parentProvider]||d.parentProvider})`:''}. The conversation below is recorded history. Context handoff uses the chosen native or fresh-session method.`});
    assistant=null;
  }
  else if(e.kind==='directory_changed'){assistant=null;transcript.push({id:itemId(),type:'notice',text:`Working directory changed from ${d.from} to ${d.to}. The agent is told with its next message.`});}
  else if(e.kind==='additional_directories_changed'){assistant=null;transcript.push({id:itemId(),type:'notice',text:d.directories.length?`Additional directories: ${d.directories.join(', ')}. The agent is told with its next message.`:'Additional directories removed. The agent is told with its next message.'});}
  else if(e.kind==='additional_directories_ignored'){assistant=null;transcript.push({id:itemId(),type:'notice',text:`This harness does not support additional directories, so it was started without ${d.directories.join(', ')}.`});}
  else if(e.kind==='fork_mode'){assistant=null;transcript.push({id:itemId(),type:'notice',text:d.mode==='native'?'Provider native fork created at the recorded boundary.':`${d.detail}${d.truncated?' Available source history is truncated.':''}`});}
  else if(e.kind==='pair_attached'){assistant=null;const reason=d.reason?` Reason: ${d.reason.replace(/[.!?]$/,'')}.`:'';transcript.push({id:itemId(),type:'notice',text:`Paired with “${d.partnerTitle}” (${labels[d.provider]||d.provider}${d.model?' · '+d.model:''}) in ${d.cwd}.${reason} It will be told on your next message.`});}
  else if(e.kind==='carried_context'){assistant=null;transcript.push({id:itemId(),type:'notice',text:'Context handoff dispatched with this message; interrupted delivery requires inspection.'});}
  else if(e.kind==='acp'){
    if(d.acpProtocolVersion===2&&['user_message','agent_message','agent_thought','user_message_chunk','agent_message_chunk','agent_thought_chunk'].includes(d.sessionUpdate)){
      let localText;
      const item=applyMessage(messageEntities,d,kind=>{
        const role=kind==='user_message'?'user':'assistant';
        if(kind==='agent_thought')return {text:''}; // retained without exposing private reasoning
        if(role==='user'){
          const optimistic=[...transcript].reverse().find(item=>item.role==='user'&&!item.providerMessageId);
          if(optimistic){localText=optimistic.text;return optimistic;}
        }
        const item=addMessage(role,'');item.seq=e.seq;if(role==='user'){item.replayed=true;item.time=null;}return item;
      });
      if(item&&localText!==undefined)item.text=localText;
      if(item&&d.sessionUpdate.startsWith('agent_message'))assistant=item;
      return;
    }
    if(['plan_update','plan_removed'].includes(d.sessionUpdate)){
      applyPlan(planEntities,d,()=>{const item={id:itemId(),type:'plan',text:''};transcript.push(item);return item;},item=>{transcript=transcript.filter(value=>value!==item);});return;
    }
    switch(d.sessionUpdate){
      case 'user_message_chunk':{
        assistant=null;if(d.content?.type==='text'){
          const last=transcript.at(-1);
          if(last?.replayed&&last.role==='user'&&last.providerMessageId===d.messageId)last.text+=d.content.text;
          else{const message=addMessage('user',d.content.text);message.replayed=true;message.time=null;message.providerMessageId=d.messageId;message.seq=e.seq;}
        }break;
      }
      case 'agent_message_chunk':{
        if(d.content?.type==='text'){
          if(!assistant||(d.messageId&&assistant.providerMessageId&&d.messageId!==assistant.providerMessageId))assistant=addMessage('assistant','');assistant.providerMessageId=d.messageId;assistant.referenceCwd=d.forkSourceCwd;assistant.text+=d.content.text;
        }else if(d.content?.type==='image'){
          transcript.push({id:itemId(),type:'image',content:d.content});assistant=null;
        }else if(d.content?.type==='resource_link'){
          assistant=null;addMessage('assistant',`[${d.content.name||'Open file'}](${d.content.uri})`).referenceCwd=d.forkSourceCwd;
        }break;
      }
      case 'tool_call':{
        assistant=null;let tool=tools.get(d.toolCallId);if(!tool){tool={id:d.toolCallId,type:'tool'};tools.set(d.toolCallId,tool);transcript.push(tool);}if(applyToolUpdate(tool,d,e.seq,live&&!replaying?Date.now():null))observeTool(tool,{live:live&&!replaying});break;
      }
      case 'tool_call_content_chunk':
      case 'tool_call_update':{
        let tool=tools.get(d.toolCallId);
        if(!tool){tool={id:d.toolCallId,type:'tool',title:'Tool activity'};tools.set(d.toolCallId,tool);transcript.push(tool);}if(applyToolUpdate(tool,d,e.seq,live&&!replaying?Date.now():null))observeTool(tool,{live:live&&!replaying});break;
      }
      case 'compaction_update':case 'compaction_summary_chunk':{
        assistant=null;let item=compactions.get(d.compactionId);
        if(!item){item={id:'compaction-'+d.compactionId,type:'compaction',meta:{}};compactions.set(d.compactionId,item);transcript.push(item);}
        applyCompaction(item,d);break;
      }
      case 'plan':{
        const text=(d.entries||[]).map(p=>`- ${p.status==='completed'?'✓':'○'} ${p.content}`).join('\n');
        transcript.push({id:itemId(),type:'plan',text});break;
      }
      case 'notice':{
        if(['suspended','closed','error'].includes(status)||active?.explicitlySuspended)break;
        const noticeId=typeof d._noticeId==='string'?d._noticeId:null;
        if(noticeId&&(seenNotices.has(noticeId)||isNoticeDismissed(noticeId)))break;
        if(typeof d.title==='string'&&d.title){
          if(noticeId)seenNotices.add(noticeId);
          assistant=null;
          const description=typeof d.description==='string'&&d.description.trim()?d.description:null;
          transcript.push({id:itemId(),type:'notice',noticeId,severity:typeof d.severity==='string'?d.severity:'info',title:d.title,description,text:description?`${d.title}\n${description}`:d.title});
        }break;
      }
      default:break;
    }
  }
}
async function resumeSession(id){
  try{await api(`/api/sessions/${id}/resume`,{method:'POST',body:'{}'});}catch(e){toast(e);}
}
// Additional settings come from the adapter, including unknown select categories.
function renderSessionConfig(){
  const root=$('session-config-fields');
  const options=(sessionConfig?.configOptions||[]).filter(o=>['select','boolean'].includes(o.type)&&o.id!==modelConfig?.configId&&o.id!==permissionModes?.configId&&!(active?.modelProvider&&o.id==='provider'));
  const signature=JSON.stringify(options);
  if(root.dataset.config!==signature){
    root.replaceChildren();root.dataset.config=signature;
    for(const option of options){
      const label=el('label','session-config-field');label.append(el('span','',option.name||option.id));
      if(option.description)label.title=option.description;
      let control;
      if(option.type==='boolean'){
        control=el('input');control.type='checkbox';control.checked=option.currentValue===true;
      }else{
        control=el('select');
        for(const choice of option.options||[]){
          if(Array.isArray(choice.options)){
            const group=el('optgroup');group.label=choice.name||choice.group;
            for(const item of choice.options){const node=el('option','',item.name||item.value);node.value=item.value;group.append(node);}control.append(group);
          }else{const node=el('option','',choice.name||choice.value);node.value=choice.value;control.append(node);}
        }
        control.value=option.currentValue;
      }
      control.setAttribute('aria-label',option.name||option.id);
      control.onchange=async()=>{
        const id=active?.id;if(!id)return;
        control.disabled=true;
        try{await api(`/api/sessions/${id}/configuration`,{method:'POST',body:JSON.stringify({configId:option.id,value:option.type==='boolean'?control.checked:control.value})});}
        catch(error){toast(error);delete root.dataset.config;updateControls();}
      };
      label.append(control);root.append(label);
    }
  }
  $('session-config-options').hidden=!options.length;
  for(const control of root.querySelectorAll('select,input'))control.disabled=!connected||status!=='idle';
}

function updateControls(){
  globalThis.browserDiagnostics?.context({build:config?.build||'',session:active?.id||'',host:active?.hostId||'',provider:active?.provider||'',view:active?'session':'overview',status,connection:connected?'connected':'disconnected'});
  backgroundJobs.render();questions.refresh();
  $('archive-session').textContent=active?.archived?'Unarchive session':'Archive session';
  $('archive-session').disabled=!active?.archived&&['running','waiting','cancelling'].includes(status);
  $('suspend-session').disabled=!connected||status==='suspended'||status==='closed';
  $('restart-session').disabled=!connected||!['idle','suspended','error'].includes(status)||!!active?.providerHistoryDeletion;
  $('change-directory').disabled=!connected||!['idle','suspended','error'].includes(status)||!!active?.providerHistoryDeletion||!!active?.archived;
  $('additional-directories').disabled=$('change-directory').disabled||!supportsAdditional();
  $('resume-session').hidden=!['suspended','error'].includes(status);
  $('resume-session').disabled=!connected||!!active?.providerHistoryDeletion;
  $('show-commands').disabled=!connected||status!=='idle';
  const usage=usageCommand();
  $('show-usage').hidden=active?.provider!=='antigravity'&&(!['claude','claude-rust','codex','codex-rust'].includes(active?.provider)||!usage);
  $('show-usage').textContent=active?.provider==='antigravity'?'Refresh quota':'Usage ↗';
  $('show-usage').disabled=!connected||status!=='idle';
  $('delete-provider-history').hidden=!active?.providerCapabilities?.delete;
  // The slotted orchestrator is managed only through its slot.
  const slotted=!!active&&active.id===orchestratorId;
  for(const id of ['fork-session','pair-session','change-directory','additional-directories','archive-session','close-session','session-project','session-files','session-diff'])$(id).hidden=slotted;
  $('pair-session').disabled=slotted||!!active?.pair||!!active?.archived;
  $('pair-session').title=active?.pair?'This session already has a paired session':active?.archived?'Unarchive this session before pairing it':'';
  const partner=active?.pair?.partnerId?sessions.find(s=>s.id===active.pair.partnerId):null;
  $('pair-partner').hidden=!partner;
  if(partner){
    $('pair-partner').textContent=`⇄ ${partner.title}`;
    $('pair-partner').title=`Switch to paired ${active.pair.role==='parent'?'child':'parent'} session: ${partner.title}`;
  }
  $('session-project').previousElementSibling.hidden=slotted;
  if(slotted)$('delete-provider-history').hidden=true;
  renderSessionConfig();sessionModelProvider.update();
  const modePicker=$('permission-mode-picker');modePicker.hidden=!permissionModes?.options?.length;
  const modeSignature=JSON.stringify(permissionModes);
  if(modePicker.dataset.config!==modeSignature){
    modePicker.replaceChildren(...(permissionModes?.options||[]).map(o=>{const option=document.createElement('option');option.value=o.value;option.textContent=o.name||o.value;return option;}));
    modePicker.value=permissionModes?.currentValue||'';modePicker.dataset.config=modeSignature;
  }
  modePicker.disabled=!connected||status!=='idle';
  $('permission-mode-note').textContent=permissionModes?.defaultFallback||'';
  $('permission-mode-note').hidden=!permissionModes?.defaultFallback;
  const picker=$('model-picker');picker.hidden=!modelConfig?.options?.length;
  if(!picker.hidden){
    const signature=JSON.stringify(modelConfig);
    if(picker.dataset.config!==signature){
      picker.replaceChildren();
      for(const option of modelConfig.options){const node=el('option','',option.name||option.value);node.value=option.value;picker.append(node);}
      picker.value=modelConfig.currentValue;picker.dataset.config=signature;
    }
    picker.disabled=!connected||status!=='idle';
  }
  const busy=['running','waiting','cancelling'].includes(status);
  $('session-state').textContent=status==='waiting'?([...approvals.values()].some(a=>a.kind==='question')?'Needs your answer':'Needs your approval'):status==='idle'?'Ready':status==='suspended'&&active?.asleep?'Asleep':status[0]?.toUpperCase()+status.slice(1);
  // Busy and starting sessions keep the composer usable so input can be queued without losing the draft.
  const asleep=dormant(),starting=STARTING.includes(status),queues=busy||starting;
  $('prompt').disabled=!connected||!(status==='idle'||queues||asleep);$('send').disabled=!connected||status==='cancelling'||!(status==='idle'||queues||asleep);
  $('send').setAttribute('aria-label',queues?'Queue message':'Send message');$('send').textContent=queues?'＋':'↑';$('send').title=starting?'Queue to send once the session is ready':busy?'Queue to send after this turn ends':'';
  inputQueue.render();inputQueue.renderActivity();$('stop').hidden=!busy&&!['starting','resuming','configuring'].includes(status)&&!active?.continuation?.enabled;$('stop').disabled=!connected||status==='cancelling';
  attachments.render();
  $('prompt').placeholder=starting?`${status==='starting'?'Starting':'Resuming'} your agent… type to queue a message`:status==='waiting'?'Respond to the permission request above…':busy?'Your agent is working… type to queue a follow-up':status==='error'?'Session unavailable. Use Resume session to try again.':asleep?(active.asleep?'Asleep. Send a message to wake it.':'Suspended. Send a message to resume it.'):'What would you like to work on?';
  if(subagents.viewingChild())$('prompt').placeholder=busy?'Queue a message for the main agent…':'Message the main agent…';
  renderComposer();
}
function scheduleDraw(){if(!drawTimer)drawTimer=setTimeout(()=>{drawTimer=null;draw();},70);}
function fileUrl(path,download=false){return appUrl(`/api/sessions/${active.id}/file?path=${encodeURIComponent(path)}${download?'&download=true':''}`);}
const imageViewer=setupImageViewer($('messages'));
const attachments=setupAttachments({appUrl,el,toast,uuid,getSession:()=>active,canAttach:()=>!!active&&!$('prompt').disabled&&!STARTING.includes(status),button:$('attach'),input:$('attach-input'),list:$('attachment-list'),dropTarget:$('composer'),enhanceBlocks:display.enhance,languageForPath});
const decorateMarkdown=setupChatReferences({getSession:()=>active,getSessions:()=>sessions,openSession:async id=>{
  try{const target=sessions.find(s=>s.id===id)||(await api('/api/sessions/'+encodeURIComponent(id))).session;selectSession(target);}
  catch(e){globalThis.browserDiagnostics?.report(e);toast('Cannot open session: '+e.message);}
},openTask:(projectId,number)=>projectTasks.open(projectId,number),openFile:(session,path,line,trigger)=>workspace?.openLogFile(session,path,line,trigger),fileUrl,imageViewer});
// chat.user formatting is known per session after its first reply: off skips
// further requests for this page load, and on asks once per user message.
const userFormatting=new Map();
async function formatUserLines(sessionId,text){
  let state=userFormatting.get(sessionId);
  if(state instanceof Promise){await state;state=userFormatting.get(sessionId);}
  if(state==='off')return null;
  const request=api(`/api/sessions/${sessionId}/user-format`,{method:'POST',body:JSON.stringify({text})}).then(r=>r.lines||null);
  if(state===undefined)userFormatting.set(sessionId,request.then(lines=>userFormatting.set(sessionId,lines?'on':'off'),()=>userFormatting.delete(sessionId)));
  return request;
}
// Plain-text mode keeps session links and sanitized chat.user formatter output.
function paintUserLines(body,text,lines){
  body.replaceChildren();
  text.split('\n').forEach((line,i)=>{
    if(i)body.append('\n');
    if(lines?.[i]==null){const literal=document.createElement('span');renderUserReferences(literal,line);body.append(...literal.childNodes);return;}
    const block=/^<(p|ul|ol|pre|h[1-6]|blockquote|table|hr)\b/.test(lines[i]);
    const formatted=el(block?'div':'span','user-formatted');formatted.innerHTML=lines[i];body.append(formatted);
  });
}
function renderUserMessage(message,body){
  if(body.closest('.user-message-fold:not([open])'))return;
  if(display.preferences().userMarkdown==='on'){updateUserMarkdown(message,body);return;}
  body.classList.remove('markdown');
  if(body.dataset.format!=='plain'){delete body.dataset.source;body.dataset.format='plain';}
  if(body.dataset.source!==message.text){
    body.dataset.source=message.text;paintUserLines(body,message.text,message.userLines);
    const id=active?.id;
    if(id&&message.userLines===undefined&&!message.userFormatPending){
      message.userFormatPending=true;
      formatUserLines(id,message.text).then(lines=>{
        message.userLines=lines;
        if(lines&&body.dataset.source===message.text&&body.dataset.format==='plain'){pinBottomBeforeMutation(body);paintUserLines(body,message.text,lines);decorateMarkdown(body);}
      }).catch(()=>{}).finally(()=>{message.userFormatPending=false;});
    }
  }
  decorateMarkdown(body);
}
// Capture both the source and display mode so delayed responses cannot overwrite
// a newer draft or a switch back to plain text.
function updateUserMarkdown(message,body){
  const format='user-markdown';
  if(body.dataset.source===message.text&&body.dataset.format===format)return;
  body.dataset.source=message.text;body.dataset.format=format;
  body.classList.remove('markdown');body.textContent=message.text;
  clearTimeout(message.markdownTimer);
  const text=message.text,sessionId=active?.id;
  message.markdownTimer=setTimeout(async()=>{
    message.markdownTimer=null;
    try{
      const result=await renderMarkdown({text,user:true,...(sessionId?{sessionId}:{})});
      if(body.dataset.source!==text||body.dataset.format!==format||active?.id!==sessionId)return;
      pinBottomBeforeMutation(body);
      message.html=result.html;body.innerHTML=result.html;body.classList.add('markdown');decorateReplyBlocks(body,result);decorateMarkdown(body,message.referenceCwd?message.referenceCwd.replace(/\/$/,'')+'/':'');enhanceMermaid(body,result.mermaidClass,apply=>{pinBottomBeforeMutation(body);apply();});display.enhance(body,message.id);
    }catch{/* The original text stays readable if rendering is unavailable. */}
  },0);
}
// Messages rendered in the same tick share one request: opening a transcript renders
// every message, and over a slow link one round trip each dominates the load.
const markdownQueue=[];let markdownFlush=null;
const MARKDOWN_BATCH_ITEMS=200,MARKDOWN_BATCH_BYTES=96*1024,utf8=new TextEncoder();
// Each message's render timer fires as its own task, spread over a long draw, so
// the queue waits briefly for the rest of them; that is small beside a round trip.
const MARKDOWN_COALESCE_MS=20;
function renderMarkdown(request){
  return new Promise((resolve,reject)=>{markdownQueue.push({request:{...request,replyBlocks:true},resolve,reject});markdownFlush??=setTimeout(flushMarkdown,MARKDOWN_COALESCE_MS);});
}
function flushMarkdown(){
  markdownFlush=null;const pending=markdownQueue.splice(0);
  while(pending.length){
    // Stay under the server's 128 KiB request body limit, counted in UTF-8 bytes
    // (`{"items":[...]}` plus a comma per item); an oversized message goes alone.
    const batch=[];let bytes=12;
    while(pending.length&&batch.length<MARKDOWN_BATCH_ITEMS){
      const size=utf8.encode(JSON.stringify(pending.at(-1).request)).byteLength+1;
      if(batch.length&&bytes+size>MARKDOWN_BATCH_BYTES)break;
      bytes+=size;batch.push(pending.pop());
    }
    api('/api/markdown/batch',{method:'POST',body:JSON.stringify({items:batch.map(b=>b.request)})}).then(
      response=>batch.forEach((b,i)=>response?.results?.[i]?b.resolve(response.results[i]):b.reject(new Error('Markdown result missing'))),
      error=>batch.forEach(b=>b.reject(error)));
  }
}
// Attach source strings only to wrappers authenticated by the renderer's random
// class. Keep this on the DOM so a streaming update cannot change an open quote.
function decorateReplyBlocks(body,result){
  if(!/^awreply-awmermaid-[a-f0-9]{16}$/.test(result.replyClass||'')||!Array.isArray(result.blocks))return;
  result.blocks.forEach((source,index)=>{
    const block=body.querySelector('.'+result.replyClass+'-'+index);
    if(!block||typeof source!=='string'||!source)return;
    const item=block.tagName==='LI';
    block.replyMarkdown=source;block.classList.add(item?'markdown-reply-item':'markdown-reply-block');
    block.tabIndex=0;block.title='Right-click or long-press to quote this '+(item?'list item':'block');
  });
}
// Copy visible cell text as a Markdown table with padded, readable columns.
function formatTableForCopy(table){
  const rows=[...table.rows].map(row=>[...row.cells].map(cell=>
    (cell.innerText||cell.textContent).replace(/\s+/g,' ').trim().replace(/\|/g,'\\|')
  ));
  if(!rows.length)return '';
  const columns=Math.max(...rows.map(row=>row.length));
  const align=Array.from({length:columns},(_,i)=>table.rows[0].cells[i]?.align||table.rows[0].cells[i]?.style.textAlign||'');
  const width=text=>[...text].length;
  const widths=align.map((alignment,i)=>Math.max(3+(alignment==='center'?2:alignment?1:0),...rows.map(row=>width(row[i]||''))));
  const line=row=>'| '+widths.map((size,i)=>{
    const text=row[i]||'',space=size-width(text);
    const left=align[i]==='right'?space:align[i]==='center'?Math.floor(space/2):0;
    return ' '.repeat(left)+text+' '.repeat(space-left);
  }).join(' | ')+' |';
  const separator='| '+widths.map((size,i)=>{
    const left=['left','center'].includes(align[i]),right=['right','center'].includes(align[i]);
    return (left?':':'')+'-'.repeat(size-Number(left)-Number(right))+(right?':':'');
  }).join(' | ')+' |';
  return [line(rows[0]),separator,...rows.slice(1).map(line)].join('\n');
}
function quoteInReply(text){
  const quote=text.split('\n').map(line=>'> '+line).join('\n');
  const prompt=$('prompt');prompt.value=(prompt.value?prompt.value+'\n\n':'')+quote+'\n\n';
  prompt.dispatchEvent(new Event('input'));prompt.focus();
}
function updateMarkdown(message,body){
  if(body.dataset.source===message.text)return;
  body.dataset.source=message.text;
  if(!message.html)body.textContent=message.text;
  if(message.markdownPending)return;
  if(message.markdownTimer)return;
  message.markdownTimer=setTimeout(async()=>{
    message.markdownTimer=null;
    const text=message.text;message.markdownPending=true;
    try{
      // Agent messages name their session so its chat.agent formatters apply; inbox deliveries don't.
      const result=await renderMarkdown({text,...(message.inboxDelivery||!active?{}:{sessionId:active.id})});
      pinBottomBeforeMutation(body);
      message.html=result.html;body.innerHTML=result.html;body.classList.add('markdown');decorateReplyBlocks(body,result);decorateMarkdown(body,message.referenceCwd?message.referenceCwd.replace(/\/$/,'')+'/':'');enhanceMermaid(body,result.mermaidClass,apply=>{pinBottomBeforeMutation(body);apply();});display.enhance(body,message.id);
    }catch{body.textContent=message.text;}finally{
      message.markdownPending=false;
      if(text!==message.text){delete body.dataset.source;updateMarkdown(message,body);}
    }
  },BUSY.includes(status)?250:0);
}
function renderComposer(){
  markdownComposer.sync({markdown:display.preferences().userMarkdown==='on',sessionId:active?.id});
}

// What startup is doing now (“Creating worktree…”), until the agent is ready.
function drawStartup(area){
  const empty=area.querySelector('.session-empty'),starting=['starting','resuming'].includes(status);
  if(empty)empty.querySelector('h3').textContent=starting?'Preparing your workspace':'Ready when you are';
  let hint=area.querySelector('.startup-hint');
  if(!starting||!active.startup){hint?.remove();return;}
  if(!hint){hint=el('div','startup-hint');hint.setAttribute('role','status');}
  hint.textContent=active.startup+'…';
  const heading=empty?.querySelector('h3');
  if(heading){if(heading.nextSibling!==hint)heading.after(hint);}else if(hint!==area.lastChild)area.append(hint);
}
function draw(){
  if(!active)return;
  renderComposer();
  backgroundJobs.render();
  const area=$('messages'),visible=!area.hidden&&!$('session-chat').hidden;const atBottom=visible&&area.scrollHeight-area.scrollTop-area.clientHeight<100;
  const empty=area.querySelector('.session-empty');if(transcript.length)empty?.remove();
  if(older.mode==='none')historyControl.remove();else if(area.firstChild!==historyControl){renderHistoryControl();area.prepend(historyControl);}
  if(!transcript.length&&!empty){
    const wrap=el('div','session-empty');wrap.append(el('div','empty-symbol',icons[active.provider]),el('h3'),el('p','',active.provider==='demo'?'Try “hello”, “approval”, or “slow”. This demo uses no API credits.':'Send a message to start working in this project.'));area.append(wrap);
  }
  drawStartup(area);
  for(const item of transcript){
    let node=nodes.get(item.id);
    if(!node){
      if(item.type==='message'){
        node=el('article','message '+(item.inboxDelivery?'agentworks':item.role));node.dataset.messageId=item.id;node.tabIndex=0;node.append(el('div','avatar',item.inboxDelivery?'A':item.role==='user'?'Y':icons[active.provider]));
        const content=el('div','message-content'),label=el('div','message-label',item.inboxDelivery?'Agentworks':item.role==='user'?'You':labels[active.provider]);
        // Event time, not provider time; older stored events carry none.
        if(item.time){const at=new Date(item.time),time=el('time','message-time',messageTime(at));time.dateTime=at.toISOString();time.title=at.toLocaleString();label.append(time);}
        const body=el('div','message-body');
        if(item.role==='user'&&!item.inboxDelivery&&isLargeUserMessage(item.text)){
          const {lines,bytes}=textMetrics(item.text);
          const fold=el('details','user-message-fold'),summary=el('summary','user-message-summary');
          summary.append(el('span','user-fold-icon','¶'),el('span','user-fold-label','Large message'),el('span','user-fold-meta',`${lines} lines · ${formatSize(bytes)}`),el('span','user-fold-action'));
          summary.querySelector('.user-fold-icon').setAttribute('aria-hidden','true');
          summary.querySelector('.user-fold-action').setAttribute('aria-hidden','true');
          body.textContent=item.text;
          fold.append(summary,body);
          fold.addEventListener('toggle',()=>{if(fold.open)renderUserMessage(item,body);});
          content.append(label,fold);
        }else content.append(label,body);
        node.append(content);
      }else if(item.type==='tool'){
        node=el('details','tool-card');node.append(el('summary'),el('pre'));
      }else if(item.type==='job'){
        node=el('details','tool-card job-result');const body=el('div','job-result-body'),show=el('button','text-button','Show launching tool call');show.type='button';
        body.append(el('div','job-result-text'),show);node.append(el('summary'),body);
      }else if(item.type==='image'){
        node=el('div','message');const image=el('img','agent-image');
        if(/^image\/(png|jpeg|gif|webp)$/.test(item.content.mimeType)&&item.content.data.length<14*1024*1024){image.src=`data:${item.content.mimeType};base64,${item.content.data}`;image.alt='Image from agent';imageViewer.decorate(image);node.append(image);}else node.textContent='Unsupported image format';
      }else if(item.type==='compaction'){
        node=el('details','compaction-card');node.append(el('summary'),el('div','compaction-summary'));
        // Nothing to expand without a summary.
        node.querySelector('summary').onclick=event=>{if(!item.summary)event.preventDefault();};
      }else if(item.type==='notice'&&item.title){
        const severity=['info','warning','error'].includes(item.severity)?item.severity:'info';
        const dismiss=el('button','notice-dismiss','×');
        dismiss.type='button';dismiss.setAttribute('aria-label','Dismiss notice');dismiss.title='Dismiss until session restarts';
        dismiss.onclick=event=>{
          event.preventDefault();event.stopPropagation();
          if(item.noticeId)markNoticeDismissed(item.noticeId);
          transcript=transcript.filter(v=>v!==item);
          nodes.delete(item.id);node.remove();draw();
        };
        if(item.description?.includes('\n')){
          node=el('details',`notice-card notice-${severity}`);
          const summary=el('summary','notice-summary');
          summary.append(el('span','notice-title',item.title),dismiss);
          node.append(summary,el('div','notice-description',item.description));
        }else{
          node=el('div',`notice-card notice-${severity}`);
          const header=el('div','notice-header');
          header.append(el('div','notice-title',item.title),dismiss);
          node.append(header);
          if(item.description)node.append(el('div','notice-description',item.description));
        }
      }else node=el('div',item.type==='error'?'error-card':'notice-card',item.text);
      nodes.set(item.id,node);area.append(node);
    }else if(!node.isConnected)area.append(node);
    if(item.type==='message'){
      const body=node.querySelector('.message-body');
      if(item.role==='user'&&!item.inboxDelivery){renderUserMessage(item,body);if(item.attachments&&!node.querySelector('.message-attachments')){const sent=el('div','message-attachments');attachments.renderSent(sent,active.id,item.attachments);for(const img of sent.querySelectorAll('img'))imageViewer.decorate(img);(body.closest('.user-message-fold')||body).after(sent);}}else updateMarkdown(item,body);
    }else if(item.type==='tool'){
      renderToolActivity(node,item,['running','waiting','cancelling'].includes(status));
    }else if(item.type==='job')renderJobResult(node,item);
    else if(item.type==='compaction')renderCompaction(node,item);
  }
  subagents.sync(['running','waiting','cancelling'].includes(status));
  const pending=$('approval-area');for(const node of [...pending.children])if(!node.classList.contains('question'))node.remove();
  workLogs.apply(area,transcript,nodes,{sessionIdle:['idle','closed','suspended','error'].includes(status),scope:active.id,turnEnds});
  questions.sync(pending,[...approvals].filter(([,a])=>a.kind==='question'));
  for(const [id,{kind,request}]of approvals){
    if(kind==='question')continue;
    const card=el('div','approval');card.append(el('h4','',subagents.name(request.sessionId)?`Permission requested · ${subagents.name(request.sessionId)}`:'Permission requested'),el('p','',request.toolCall?.title||'An agent needs your decision'));
    if(request.toolCall?.rawInput)card.append(el('pre','',JSON.stringify(request.toolCall.rawInput,null,2)));
    for(const option of request.options||[]){
      const button=el('button',option.kind.startsWith('reject')?'reject':'',option.name);button.disabled=!connected;
      button.onclick=async()=>{
        button.disabled=true;
        try{await api(`/api/sessions/${active.id}/approvals/${id}`,{method:'POST',body:JSON.stringify({optionId:option.optionId})});}
        catch(e){toast(e);button.disabled=false;}
      };card.append(button);
    }pending.append(card);
  }
  const loaded=transcript.length>0||eventSeq!==null;
  if(restoreScroll!==null&&visible&&loaded){area.scrollTo({top:restoreScroll,behavior:'instant'});restoreScroll=null;}
  else if(visible&&!notificationTarget&&((pendingInitialScroll&&loaded)||atBottom)){area.scrollTo({top:area.scrollHeight,behavior:'instant'});if(loaded)pendingInitialScroll=false;}
}
$('new-session').onclick=()=>openCreate();$('welcome-new').onclick=()=>openCreate();
$('view-hosts').onclick=()=>setSidebarView('hosts');$('view-projects').onclick=()=>setSidebarView('projects');
$('new-project').onclick=()=>sidebarView==='hosts'?openHostDialog():openProjectDialog();$('create-project-new').onclick=()=>openProjectDialog();
// Host settings follow the Settings dialog: categories, sections, one Save.
let editingHost=null,editingHostView=null;
const selectHostSettings=setupSettingsTabs($('host-settings-dialog'));
function openHostSettings(host,category='general'){
  editingHost=host.id;editingHostView=host;
  $('host-settings-title').textContent=host.name;
  $('host-settings-description').textContent=`Remote host · ${host.destination}`;
  $('host-edit-name').value=host.name;$('host-edit-destination').value=host.destination;$('host-edit-command').value=host.command||'';
  $('host-edit-command-field').hidden=!!host.managed;$('host-edit-managed').hidden=!host.managed;
  const count=sessions.filter(s=>s.hostId===host.id).length;
  $('remove-host').disabled=count>0;
  $('host-remove-note').textContent=count?`Delete this host’s ${count} session${count===1?'':'s'} before removing it.`:host.managed?'Stops the worker and deletes this server’s SSH key for the host. The worker installation and its public key entry stay on the host.':'Stops the worker. Nothing on the host is deleted.';
  $('host-roots').replaceChildren();for(const root of host.roots||[])addHostRoot(root);if(!host.roots?.length)addHostRoot();
  $('host-environment').replaceChildren();for(const [name,value] of Object.entries(host.environment||{}))addHostVariable(name,value);
  $('host-tools').replaceChildren();renderHostTools(host);renderHostConnection(host);
  $('host-settings-error').textContent='';
  selectHostSettings(category);$('host-settings-dialog').showModal();
  (category==='directories'?$('host-roots').querySelector('input'):category==='general'?$('host-edit-name'):null)?.focus();
}
// Roots are browsed under the host's home directory, so new roots can be found.
function addHostRoot(value=''){
  const host=editingHostView;
  const row=directoryRow(directoryPicker,{value,label:'Working directory',placeholder:'~/projects',onRemove:()=>{if(!$('host-roots').children.length)addHostRoot();},
    browse:{hostId:host?.id,hostName:()=>host?.name,scope:'home',unavailable:()=>host?.status!=='connected'?'Connect this host to browse folders.':!host.worker?.directories?'Update this host’s worker to browse folders.':''}});
  $('host-roots').append(row);return row.querySelector('input');
}
$('add-host-root').onclick=()=>addHostRoot().focus();
// Tool paths are typed here and kept across re-renders after Reconnect.
const HOST_TOOLS=['claude','codex','opencode','antigravity'];
function renderHostTools(host){
  const tools=$('host-tools'),typed=Object.fromEntries([...tools.querySelectorAll('input[data-tool]')].map(input=>[input.dataset.tool,input.value]));
  tools.replaceChildren();
  tools.append(el('p','field-note',`Tools and sign-ins belong to ${host.destination}. Sign in over SSH as that user, then retry the session.`));
  for(const provider of HOST_TOOLS){
    const path=host.worker?.tools?.[provider],item=el('div','host-tool');
    item.append(el('h3','',labels[provider]));
    if(path){
      item.append(el('code','',path));
      if(provider!=='antigravity'){
        const command=provider==='codex'?' login':' auth login',sign=el('div','field-note','Sign in on the host: ');
        sign.append(el('code','',`'${path.replaceAll("'", "'\\''")}'${command}`));item.append(sign);
      }
    }else item.append(el('div','field-note',host.worker?.tools?'Not found by the worker.':host.worker?'Update this worker to discover CLI paths.':'Connect this host to discover CLI paths.'));
    const input=el('input');input.dataset.tool=provider;input.value=typed[provider]??host.tools?.[provider]??'';
    input.placeholder='Search PATH';input.autocomplete='off';input.spellcheck=false;input.maxLength=4096;input.setAttribute('aria-label',`${labels[provider]} path on the host`);
    const field=el('label','host-tool-path','Path on the host');field.append(input);item.append(field);
    tools.append(item);
  }
}
function addHostVariable(name='',value=''){
  const row=el('div','root-item host-variable'),key=el('input'),val=el('input'),remove=el('button','settings-action danger');
  key.value=name;key.placeholder='NAME';key.setAttribute('aria-label','Variable name');key.autocomplete='off';key.spellcheck=false;key.maxLength=128;
  val.value=value;val.placeholder='Value';val.setAttribute('aria-label','Variable value');val.autocomplete='off';val.spellcheck=false;val.maxLength=4096;
  remove.type='button';remove.innerHTML=TRASH_ICON;remove.setAttribute('aria-label','Remove variable');remove.title='Remove variable';remove.onclick=()=>row.remove();
  row.append(key,val,remove);$('host-environment').append(row);return key;
}
$('add-host-variable').onclick=()=>addHostVariable().focus();
function hostEnvironmentEdit(){
  const tools={},environment={};
  for(const input of $('host-tools').querySelectorAll('input[data-tool]'))if(input.value.trim())tools[input.dataset.tool]=input.value.trim();
  for(const row of $('host-environment').querySelectorAll('.host-variable')){
    const [key,val]=row.querySelectorAll('input'),name=key.value.trim();
    if(!name&&!val.value)continue;
    if(!name)throw new Error('Name every environment variable, or remove the empty one.');
    if(name in environment)throw new Error(`${name} is set twice.`);
    environment[name]=val.value;
  }
  return {tools,environment};
}
const sameMap=(a={},b={})=>{const ka=Object.keys(a),kb=Object.keys(b);return ka.length===kb.length&&ka.every(k=>b[k]===a[k]);};
function renderHostConnection(host){
  const box=$('host-connection');box.replaceChildren();
  const w=host.worker,facts=el('dl','host-facts');
  const fact=(term,...value)=>{const dd=el('dd');dd.append(...value);facts.append(el('dt','',term),dd);};
  const status=el('span','host-status');status.append(el('span','connection-dot '+(host.status||'connected')),host.status==='connected'?'Connected':host.status==='connecting'?'Connecting…':'Offline');
  fact('Status',status);
  if(host.status!=='connected'&&host.detail)fact('Last error',el('span','',host.detail));
  fact('SSH destination',el('code','',host.destination));
  const worker=el('span','',w?[buildLabel(w.build)||(w.version&&'v'+w.version),w.platform,w.hostname].filter(Boolean).join(' · ')||'Connected':'Not connected');
  if(host.outdated)worker.append(el('span','update-badge','Update available'));
  fact('Worker',worker);
  fact('This server',buildLabel(config.build)||'Unknown build');
  fact('Installed by',host.managed?'This server, with a dedicated SSH key':'You (existing worker)');
  if(!host.managed)fact('Command',el('code','',host.command));
  box.append(facts);
  const actions=el('div','settings-actions'),result=el('span','host-action-result'),error=el('div','error-text host-action-error');result.setAttribute('role','status');
  const action=(label,run)=>{const button=el('button','settings-action',label);button.type='button';button.onclick=()=>run(button);actions.append(button);return button;};
  // Re-render from the refreshed host so status and worker details stay current.
  const finish=async message=>{await refreshSessions();const fresh=hosts.find(h=>h.id===host.id);if(fresh&&editingHost===host.id){editingHostView=fresh;renderHostConnection(fresh);renderHostTools(fresh);}const live=$('host-connection').querySelector('.host-action-result');if(live)live.textContent=message;};
  action('Reconnect',async button=>{button.disabled=true;error.textContent='';try{await api(`/api/hosts/${host.id}/reconnect`,{method:'POST'});await finish('Reconnecting…');}catch(e){error.textContent=e.message;button.disabled=false;}});
  if(host.managed)action('Update worker',async button=>{
    if(!confirm(`Install this server's worker on ${host.name} and reconnect? Running turns on this host are interrupted; resume them afterwards.`))return;
    for(const b of actions.querySelectorAll('button'))b.disabled=true;error.textContent='';result.textContent='Copying and installing the worker…';
    try{const updated=await api(`/api/hosts/${host.id}/update-worker`,{method:'POST'});await finish('Updated and connected'+(updated.worker?.version?' — v'+updated.worker.version:'')+'.');}
    catch(e){result.textContent='';error.textContent=e.message;for(const b of actions.querySelectorAll('button'))b.disabled=false;}
  });
  actions.append(infoTip(host.managed?'Update worker installs this server’s worker for the host’s OS and CPU beside the current one, then switches to it and reconnects. If the install fails, the host keeps its current worker. Reconnecting interrupts running turns on this host.':'This host runs a worker you set up. Update its Agentworks binary on the host, then reconnect.','Connection details'),result);box.append(actions,error);
  if(host.managed&&host.outdated)box.append(el('p','field-note','This host’s worker was built from a different commit than this server.'));
}
$('dismiss-host-settings').onclick=()=>$('host-settings-dialog').close();
$('host-settings-form').onsubmit=async event=>{
  event.preventDefault();$('host-settings-error').textContent='';$('save-host-settings').disabled=true;
  const host=editingHostView,edit={name:$('host-edit-name').value.trim(),destination:$('host-edit-destination').value.trim(),...(host.managed?{}:{command:$('host-edit-command').value.trim()})};
  const relink=edit.destination!==host.destination||(!host.managed&&edit.command!==(host.command||''));
  let environment;
  try{environment=hostEnvironmentEdit();}catch(error){selectHostSettings('tools');$('host-settings-error').textContent=error.message;$('save-host-settings').disabled=false;return;}
  const changedEnvironment=!sameMap(environment.tools,host.tools)||!sameMap(environment.environment,host.environment);
  if(changedEnvironment&&!relink&&!confirm(`Reconnect ${host.name} to apply the new tool paths and environment? Running turns on this host are interrupted; resume them afterwards.`)){$('save-host-settings').disabled=false;return;}
  if(relink&&!confirm(`Reconnect ${host.name} with the new connection settings? Running turns on this host are interrupted; resume them afterwards.`)){$('save-host-settings').disabled=false;return;}
  let step='general';
  try{
    if(edit.name!==host.name||relink)await api(`/api/hosts/${host.id}`,{method:'PATCH',body:JSON.stringify(edit)});
    step='directories';
    const roots=[...$('host-roots').querySelectorAll('input')].map(input=>input.value.trim()).filter(Boolean);
    await api(`/api/hosts/${host.id}/roots`,{method:'PUT',body:JSON.stringify({roots})});
    step='tools';
    if(changedEnvironment)await api(`/api/hosts/${host.id}/environment`,{method:'PUT',body:JSON.stringify(environment)});
    $('host-settings-dialog').close();await refreshSessions();
  }catch(error){selectHostSettings(step);$('host-settings-error').textContent=error.message;await refreshSessions();}finally{$('save-host-settings').disabled=false;}
};
$('remove-host').onclick=async()=>{
  const host=editingHostView;if(!host||!confirm(`Remove host ${host.name}? Its worker stops; nothing on that machine is deleted.`))return;
  $('remove-host').disabled=true;$('host-settings-error').textContent='';
  try{await api(`/api/hosts/${host.id}`,{method:'DELETE'});$('host-settings-dialog').close();await refreshSessions();}
  catch(error){$('host-settings-error').textContent=error.message;$('remove-host').disabled=false;}
};
// `0.1.376` → `v0.1.376`; the last digit is the commit count.
function buildLabel(build){return build?'v'+build:'';}
const enrollment=hostEnrollment({$,api,refresh:refreshSessions,directories:host=>{
  $('host-dialog').close();openHostSettings(host,'directories');
}});
function openHostDialog(){enrollment.open();}
$('dismiss-project').onclick=()=>{if(!savingProject)$('project-dialog').close();};
function updateProjectTicketFields(){$('project-slug').disabled=savingProject||!$('project-tasks-enabled').checked;}
$('project-tasks-enabled').onchange=updateProjectTicketFields;
$('project-dialog').addEventListener('cancel',event=>{if(savingProject)event.preventDefault();});
function syncCreateRoutingForProject(projectId){
  const prev=$('provider').value,effective=effectiveSessionRouting(projectId);
  renderProviderPicker(forkSource?.provider||pairSource?.provider||prev,projectId);
  if(effective.mode==='always')$('provider').value='auto';
  else if(effective.mode==='default'&&!forkSource&&(prev==='auto'||!$('provider').querySelector(`option[value="${prev}"]`)))$('provider').value='auto';
  else if($('provider').querySelector(`option[value="${prev}"]`))$('provider').value=prev;
  if($('provider').value!==prev){resetCreateModels();modelProviders.loadCreate();}
  providerNote();updateRoleNote();
}
// Switching projects always moves the directory to the new project's root.
$('create-project').onchange=()=>{const host=createHost(),projectId=$('create-project').value||null;$('directory').value=projectDirectoryOn(host?.id||'local',projectId)||'';$('directory').dispatchEvent(new Event('input'));worktrees.projectChanged();updateCommunicationDefault();syncCreateRoutingForProject(projectId);};
$('project-form').onsubmit=async event=>{
  event.preventDefault();if(savingProject)return;savingProject=true;
  for(const id of ['save-project','project-name','project-tasks-enabled','project-slug','project-directory-add','project-default-mode','project-require-worktree','project-communication-role','project-routing-mode','project-routing-approach','archive-project','delete-project','dismiss-project'])$(id).disabled=true;
  projectDirectory.setDisabled(true);
  $('project-error').textContent='';
  try{
    const policy=policyEditor.value(),directory=projectDirectory.value();
    const existingRouting=editingProject?projects.find(p=>p.id===editingProject)?.sessionRouting:null;
    const rMode=$('project-routing-mode').value||null,rApproach=$('project-routing-approach').value||null;
    const nextRouting=(!rMode&&!rApproach&&!existingRouting?.candidates&&!existingRouting?.decisionModel)
      ?null
      :{...(existingRouting||{}),mode:rMode,approach:rApproach};
    const project=await api(editingProject?`/api/projects/${editingProject}`:'/api/projects',{method:editingProject?'PATCH':'POST',body:JSON.stringify({name:$('project-name').value,tasksEnabled:$('project-tasks-enabled').checked,...($('project-tasks-enabled').checked&&$('project-slug').value?{slug:$('project-slug').value}:{}),defaultCommunicationRole:$('project-communication-role').value||null,sessionRouting:nextRouting,...(directory!==undefined?{directories:directory}:{})})});
    editingProject=project.id;projects=projects.filter(p=>p.id!==project.id).concat(project);updateProjectControls();taskMentions.refresh();$('project-tasks').hidden=!project.tasksEnabled;projectDirectory.commit();$('delete-project').hidden=false;$('archive-project').hidden=false;
    try{await api(`/api/projects/${project.id}/workspace-policy`,{method:'PUT',body:JSON.stringify(policy)});}
    catch(error){throw new Error(`Project name saved. Workspace policy was not saved: ${error.message}. Retry Save project.`);}
    await refreshSessions();if($('create-dialog').open){$('create-project').value=project.id;const first=projectDirectories(project)[0];fillCreateHosts(first?.hostId||'local',first?.path||'');$('directory').dispatchEvent(new Event('input'));worktrees.projectChanged();updateCommunicationDefault();syncCreateRoutingForProject(project.id);}$('project-dialog').close();
  }catch(error){$('project-error').textContent=error.message;}finally{savingProject=false;projectDirectory.setDisabled(false);for(const id of ['save-project','project-name','project-tasks-enabled','project-slug','project-directory-add','project-default-mode','project-require-worktree','project-communication-role','project-routing-mode','project-routing-approach','archive-project','delete-project','dismiss-project'])$(id).disabled=false;updateProjectTicketFields();}
};
// Archive and delete apply to the project's sessions too unless the user keeps them in Ungrouped.
let removingProject=null;
function openProjectRemove(action,project=projects.find(p=>p.id===editingProject)){
  if(!project)return;
  const count=sessions.filter(s=>s.projectId===project.id).length;
  removingProject={id:project.id,action,count};
  const verb=action==='delete'?'Delete':'Archive';
  $('project-remove-title').textContent=`${verb} ${project.name}`;$('confirm-project-remove').textContent=`${verb} project`;
  $('project-remove-ungroup').checked=false;$('project-remove-error').textContent='';describeProjectRemove();
  $('project-remove-dialog').showModal();
}
function describeProjectRemove(){
  const {action,count}=removingProject,plural=count===1?'session':'sessions',verb=action==='delete'?'Deletes':'Hides';
  $('project-remove-description').textContent=$('project-remove-ungroup').checked
    ?`${verb} the project. Its ${count} ${plural} move to Ungrouped and keep running.`
    :action==='delete'?`Deletes the project and the saved history of its ${count} ${plural}, stopping any running work. Workspace files and branches remain. This cannot be undone.`
    :`Hides the project and archives its ${count} ${plural}. Archiving stops session terminals and keeps their saved history.`;
  if(action==='delete')$('project-remove-description').textContent+=' All project tickets will be permanently deleted.';
}
$('project-remove-ungroup').onchange=describeProjectRemove;
async function archiveProject(project){
  if(!project)return;
  if(!project.archived)return openProjectRemove('archive',project);
  try{await api(`/api/projects/${project.id}/archive`,{method:'POST',body:JSON.stringify({archived:false})});$('project-dialog').close();await refreshSessions();}catch(error){if($('project-dialog').open)$('project-error').textContent=error.message;else toast(error);}
}
$('archive-project').onclick=()=>archiveProject(projects.find(p=>p.id===editingProject));
$('delete-project').onclick=()=>openProjectRemove('delete');
$('dismiss-project-remove').onclick=()=>$('project-remove-dialog').close();
$('project-remove-form').onsubmit=async event=>{
  event.preventDefault();if(!removingProject)return;
  const {id,action}=removingProject,sessionsMode=$('project-remove-ungroup').checked?'ungroup':'cascade';
  $('confirm-project-remove').disabled=true;
  try{
    if(action==='delete')await api(`/api/projects/${id}?sessions=${sessionsMode}`,{method:'DELETE'});
    else await api(`/api/projects/${id}/archive`,{method:'POST',body:JSON.stringify({archived:true,sessions:sessionsMode})});
    $('project-remove-dialog').close();$('project-dialog').close();removingProject=null;
    await refreshSessions();
    if(active&&!sessions.some(s=>s.id===active.id))closeActive();
  }catch(error){$('project-remove-error').textContent=error.message;}finally{$('confirm-project-remove').disabled=false;}
};
$('session-project').onchange=async event=>{
  try{const updated=await api(`/api/sessions/${active.id}/project`,{method:'POST',body:JSON.stringify({projectId:event.target.value||null})});Object.assign(active,updated);workspace?.sessionSelected(active);await refreshSessions();}
  catch(error){toast(error);updateProjectControls();}
};
$('dismiss-create').onclick=()=>$('create-dialog').close();
$('menu').onclick=()=>document.body.classList.toggle('menu-open');$('session-home').onclick=()=>{if(phone()&&globalThis.history.state?.canPopToBrowser){globalThis.history.back();return;}showBrowser();if(phone())navigateHistory('push',{agentworks:'browser'});};$('session-search').onclick=()=>$('palette-search').click();$('scrim').onclick=()=>document.body.classList.remove('menu-open');
const modelProviders=setupModelProviders({$,api,el,socketUrl,getHosts:()=>hosts,getDefault:()=>config?.defaultModelProvider,selectionChanged:()=>{resetCreateModels();providerNote();}});
const sessionModelProvider=setupSessionModelProvider({$,api,getActive:()=>active,getStatus:()=>connected?status:'disconnected',getModel:()=>modelConfig?.currentValue,modelCatalog,toast});
$('change-model-provider').onclick=()=>sessionModelProvider.open();
$('provider').onchange=()=>{providerNote();resetCreateModels();modelProviders.loadCreate();updateRoleNote();};
$('create-role').onchange=()=>updateRoleNote();
$('directory').onchange=resetCreateModels;
$('load-models').onclick=loadCreateModels;
$('create-model').onchange=()=>{modelPicked=true;};
$('show-commands').onclick=()=>{commandsOpen=!commandsOpen;renderCommands();};
$('show-usage').onclick=async()=>{
  if(!active||status!=='idle')return;
  $('show-usage').disabled=true;
  try{if(active.provider==='antigravity'){await api(`/api/sessions/${active.id}/quota/refresh`,{method:'POST',body:'{}'});}else{await api(`/api/sessions/${active.id}/prompt`,{method:'POST',body:JSON.stringify({text:active.provider.startsWith('claude')?'/usage':'/status',requestId:uuid()})});}}
  catch(e){toast(e);}finally{updateControls();}
};
$('permission-mode-picker').onchange=async event=>{
  if(!active)return;
  const mode=event.target.value;event.target.disabled=true;
  try{await api(`/api/sessions/${active.id}/permission-mode`,{method:'POST',body:JSON.stringify({mode})});}
  catch(error){toast(error);updateControls();}
};
$('model-picker').onchange=async event=>{
  try{await api(`/api/sessions/${active.id}/model`,{method:'POST',body:JSON.stringify({model:event.target.value})});}
  catch(error){toast(error);event.target.value=modelConfig.currentValue;}
};
$('create-dialog').addEventListener('close',()=>{slotIntent=false;pairSource=null;worktrees.setPairLocked(false);$('create-place').disabled=false;$('create-project-new').disabled=false;$('create-directory').disabled=false;$('directory').disabled=false;$('directory-browse').disabled=false;$('create-agent-access').disabled=false;});
$('create-form').onsubmit=async event=>{
  event.preventDefault();if(creating||worktrees.blocked())return;creating=true;providerNote();$('create-error').textContent='';
  const fork=forkSource,pair=pairSource,githubPr=githubCreate,slot=slotIntent;
  try{
    if(slot&&$('provider').value==='auto')throw new Error('Choose a harness for the orchestrator.');
    const source=$('directory').value.trim(),initialText=!fork?$('create-initial-prompt').value:'';
    const sendPrompt=!!(initialText.trim()&&(pair||$('create-send-initial-prompt').checked));
    const payload={resumePolicy:{enabled:$('create-resume-policy').checked},provider:$('provider').value,modelProvider:modelProviders.selection(),...worktrees.submission(),title:$('session-title').value,projectId:$('create-project').value||null,hostId:$('create-host').value,model:$('create-model').value,...(initialText.trim()?(sendPrompt?{prompt:initialText}:{description:initialText}):{}),...(!fork&&$('create-role').value?{role:$('create-role').value}:{}),...(!pair&&$('create-agent-access').value?{agentAccess:{communicate:$('create-agent-access').value!=='off',...Object.fromEntries(['startSessions','promptSessions','cancelSessions','runAutomations'].map(key=>[key,$('create-agent-access').value==='coordinator']))}}:{})};
    if(fork)Object.assign(payload,{boundarySeq:$('fork-boundary').value?Number($('fork-boundary').value):null,context:$('fork-context').value,summary:$('fork-context').value==='summary'?$('fork-summary').value:null});
    if(pair)Object.assign(payload,{reason:$('pair-reason').value.trim()||null});
    const signature=JSON.stringify({source:fork?.id||null,pair:pair?.id||null,payload});
    if(!pendingCreate||pendingCreate.signature!==signature)pendingCreate={signature,requestId:uuid()};
    sessionStorage.setItem('agentworks-pending-create',JSON.stringify(pendingCreate));
    const path=slot?(fork?'/api/orchestrator/fork':'/api/orchestrator'):fork?`/api/sessions/${fork.id}/fork`:pair?`/api/sessions/${pair.id}/pair`:'/api/sessions';
    // The slot only takes the harness, model and title; it owns the directory and access.
    const body=slot?{provider:payload.provider,model:payload.model||null,modelProvider:payload.modelProvider||null,title:payload.title||null,...(fork?{boundarySeq:payload.boundarySeq,context:payload.context,summary:payload.summary}:{})}:pair?{provider:payload.provider,model:payload.model||null,modelProvider:payload.modelProvider||null,title:payload.title||null,cwd:payload.cwd,role:payload.role||null,reason:payload.reason,prompt:payload.prompt||null,resumePolicy:payload.resumePolicy}:payload;
    const response=await api(path,{method:'POST',body:JSON.stringify({...body,requestId:pendingCreate.requestId})});
    const created=slot&&fork?response.session:response;
    if(slot){if(fork){sessions=sessions.filter(s=>s.id!==fork.id);if(response.warning)toast(response.warning);}orchestratorId=created.id;}
    pendingCreate=null;sessionStorage.removeItem('agentworks-pending-create');
    // Remember the chosen source directory, never a worktree created from it.
    if(!slot){const remembered=readStorage(localStorage,'agentworks-project-locations',{});remembered[created.hostId&&created.hostId!=='local'?created.hostId+':'+(created.projectId||'ungrouped'):created.projectId||'ungrouped']=source;try{localStorage.setItem('agentworks-project-locations',JSON.stringify(remembered));}catch{}}
    const used=readStorage(localStorage,'agentworks-provider-used',{});used[created.provider]=Date.now();try{localStorage.setItem('agentworks-provider-used',JSON.stringify(used));}catch{}
    if(githubPr){try{await api(`/api/sessions/${created.id}/github`,{method:'POST',body:JSON.stringify({links:[{host:githubPr.host,owner:githubPr.owner,repo:githubPr.repo,kind:'pullRequest',number:githubPr.number}]})});}catch(error){toast('Session created; could not attach PR: '+error.message);}}
    if(pair){
      const parentRow=sessions.find(s=>s.id===pair.id);
      if(parentRow)parentRow.pair={partnerId:created.id,role:'parent'};
      if(active?.id===pair.id)active.pair={partnerId:created.id,role:'parent'};
    }
    sessions.unshift(created);$('create-dialog').close();selectSession(created);
    if(fork)toast(`Forked from “${fork.title}”. Its recorded history and lineage are preserved; the selected context handoff is applied.`,'success');
    else if(pair)toast(`Paired “${created.title}” with “${pair.title}” in the same directory.`,'success');
    else if(created.routing)toast(`Routed to ${labels[created.provider]||created.provider}${created.routing.model?` · ${created.routing.model}`:''}${created.routing.fallback?' (fallback)':''}`,'success');
  }catch(e){$('create-error').textContent=e.message;}finally{creating=false;providerNote();}
};
// L-05: one stable pending identity per session (survives switches, reloads and lost
// responses) shared by direct send and queueing, so a retry can never send twice.
const pendingSends=readStorage(sessionStorage,'agentworks-pending-sends',{});
function pendingFor(sid,text,attached=[]){
  // Attachment IDs are part of the intended input: a different set is a new request.
  const same=pendingSends[sid]?.text===text&&JSON.stringify(pendingSends[sid].attachments||[])===JSON.stringify(attached);
  if(!same)pendingSends[sid]={text,requestId:uuid(),...(attached.length?{attachments:attached}:{})};
  sessionStorage.setItem('agentworks-pending-sends',JSON.stringify(pendingSends));return pendingSends[sid];
}
// draft is the composer text; submission.text may carry resolved @mentions.
function settle(sid,submission,draft=submission.text){
  const recovered=promptRecovery.recovered(sid,submission.requestId);
  if(!recovered&&active?.id===sid&&$('prompt').value===draft){$('prompt').value='';promptResize.size();renderComposer();}
  if(!recovered&&drafts[sid]===draft)delete drafts[sid];sessionStorage.setItem('agentworks-drafts',JSON.stringify(drafts));
  if(pendingSends[sid]?.requestId===submission.requestId){delete pendingSends[sid];sessionStorage.setItem('agentworks-pending-sends',JSON.stringify(pendingSends));}
}
// Keep the active mobile keyboard attached while Send handles the tap.
// Keyboard activation of the button keeps its normal focus behavior.
$('send').addEventListener('pointerdown',event=>{
  if(composerKeyboard.matches&&event.isPrimary&&event.button===0&&markdownComposer.hasFocus())event.preventDefault();
});
$('composer').onsubmit=async event=>{
  event.preventDefault();const text=$('prompt').value;if(!active)return;
  const sid=active.id,attached=attachments.ids(sid);
  if(attachments.count(sid)){
    if(attachments.uploading(sid)){toast('Wait for attachments to finish uploading');return;}
    if(attachments.failed(sid)){toast('Remove attachments that failed to upload');return;}
    if(!text.trim()){toast('Add a message to send with the attachments');return;}
    // Queued inputs are text-only; attachments are never held for a later turn.
    if(BUSY.includes(status)||STARTING.includes(status)){toast('Attachments can’t be queued. Send once the agent is idle; your draft is kept.');return;}
  }
  if(!text.trim())return;
  // A dormant session resumes for the prompt on the server.
  const asleep=dormant(),queues=BUSY.includes(status)||STARTING.includes(status);
  if(status==='cancelling'||(!queues&&status!=='idle'&&!asleep))return;
  const submission={...pendingFor(sid,taskMentions.expand(mentions.expand(text)),attached)};
  promptRecovery.submitted(sid,submission,text);
  $('send').disabled=true;
  try{
    if(queues)await inputQueue.enqueue(sid,submission);
    else try{await api(`/api/sessions/${sid}/prompt`,{method:'POST',body:JSON.stringify(submission)});}
    catch(e){
      // Send→Enter race: the session became busy first. Queue the same intended input.
      if(e.status!==409||!/become idle/.test(e.message))throw e;
      if(attached.length)throw new Error('The agent became busy first. Attachments are kept; send again once it is idle.');
      await inputQueue.enqueue(sid,submission);
    }
    settle(sid,submission,text);
    if(attached.length)attachments.clear(sid,attached);
  }catch(e){toast(e);}finally{updateControls();}
};
function updateReferencePicker(){if(taskMentions.wants()){mentions.close();taskMentions.update();}else{taskMentions.close();mentions.update();}}
$('prompt').addEventListener('click',updateReferencePicker);
$('prompt').oninput=()=>{renderComposer();updateReferencePicker();updateCommands();if(active){drafts[active.id]=$('prompt').value;sessionStorage.setItem('agentworks-drafts',JSON.stringify(drafts));}};
$('prompt').addEventListener('click',updateCommands);
$('prompt').addEventListener('keyup',event=>{if(['ArrowLeft','ArrowRight','ArrowUp','ArrowDown','Home','End'].includes(event.key)){updateCommands();if(!['ArrowUp','ArrowDown'].includes(event.key))updateReferencePicker();}});
$('prompt').onkeydown=event=>{if(taskMentions.keydown(event)||mentions.keydown(event))return;if(event.key==='Enter'&&!event.shiftKey&&!event.isComposing&&!composerKeyboard.matches){event.preventDefault();$('composer').requestSubmit();}};
$('resume-session').onclick=()=>{if(active)resumeSession(active.id);};
$('stop').onclick=async()=>{if(!active)return;const sid=active.id,seq=currentUserSeq;$('stop').disabled=true;try{await api(`/api/sessions/${sid}/cancel${seq!=null?'?userSeq='+seq:''}`,{method:'POST',body:'{}'});}catch(e){toast(e);}finally{updateControls();}};
async function deleteSession(session,providerHistory=false){
  if(!session)return;
  const question=providerHistory
    ? `Permanently delete “${session.title}” from Agentworks and its provider’s conversation history? Its harness will stop. Worktree files and branches remain. This cannot be undone.`
    : `Permanently delete “${session.title}” and its Agentworks transcript? Its harness will stop. Provider conversation history remains. Worktree files and branches remain. This cannot be undone.`;
  if(!confirm(question))return;
  const id=session.id;
  try{
    await api(`/api/sessions/${id}${providerHistory?'?providerHistory=true':''}`,{method:'DELETE'});
    if(active?.id===id)closeActive();
    await refreshSessions();
  }catch(e){toast(e);}
}
$('close-session').onclick=()=>deleteSession(active);
$('delete-provider-history').onclick=()=>deleteSession(active,true);
function closeActive({history:historyMode='replace'}={}){generation++;socket?.close();clearTimeout(retryTimer);active=null;restoreScroll=null;pendingInitialScroll=false;pinBottomNeeded=false;github.sessionChanged();localStorage.removeItem('agentworks-session');$('conversation').hidden=true;$('welcome').hidden=false;setTitle('Overview');if(historyMode)navigateHistory(historyMode);}
function applyRoots(){
  $('project-roots').replaceChildren();
  for(const root of config.roots){const option=el('option');option.value=root;$('project-roots').append(option);}
  $('roots-note').textContent='Allowed roots: '+config.roots.join(', ');workspace?.rootsChanged();
}
function rootValues(){return [...$('settings-roots').querySelectorAll('input')].map(input=>input.value.trim());}
function addRoot(value=''){
  const row=directoryRow(directoryPicker,{value,label:'Allowed root directory',removeLabel:'Remove root directory',placeholder:'/home/you/projects',required:true,
    onRemove:()=>{if(!$('settings-roots').children.length)addRoot();},browse:{hostId:'local',hostName:()=>'Local',scope:'home'}});
  $('settings-roots').append(row);return row.querySelector('input');
}
// Keep category contents mounted so switching sections preserves unsaved edits.
// Shared by Settings and Host settings; returns the dialog's category selector.
function setupSettingsTabs(dialog){
  const tabs=[...dialog.querySelectorAll('[data-settings-category]')],narrow=matchMedia('(max-width:900px)');
  function select(category){
    for(const tab of tabs){
      const selected=tab.dataset.settingsCategory===category;
      tab.setAttribute('aria-selected',String(selected));tab.tabIndex=selected?0:-1;
      $(tab.getAttribute('aria-controls')).hidden=!selected;
    }
    dialog.querySelector('.settings-content').scrollTop=0;
  }
  const orientation=()=>dialog.querySelector('[role="tablist"]').setAttribute('aria-orientation',narrow.matches?'horizontal':'vertical');
  orientation();narrow.addEventListener('change',orientation);
  for(const [index,tab] of tabs.entries()){
    tab.onclick=()=>{select(tab.dataset.settingsCategory);tab.scrollIntoView({block:'nearest',inline:'nearest'});};
    tab.onkeydown=event=>{
      const previous=narrow.matches?'ArrowLeft':'ArrowUp',next=narrow.matches?'ArrowRight':'ArrowDown';
      let target;
      if(event.key===previous)target=(index+tabs.length-1)%tabs.length;
      else if(event.key===next)target=(index+1)%tabs.length;
      else if(event.key==='Home')target=0;
      else if(event.key==='End')target=tabs.length-1;
      else return;
      event.preventDefault();tabs[target].click();tabs[target].focus();
    };
  }
  // Native form validation must reveal invalid fields in another category before focusing them.
  dialog.addEventListener('invalid',event=>{
    const panel=event.target.closest('[role="tabpanel"]'),tab=tabs.find(t=>t.getAttribute('aria-controls')===panel?.id);
    if(tab)select(tab.dataset.settingsCategory);
  },true);
  return select;
}
const selectSettingsCategory=setupSettingsTabs($('settings-dialog'));
const gitSettings=setupGitSettings({$});
const repoConfig=setupRepoConfig({$,api});
$('add-root').onclick=()=>addRoot().focus();
let routingModelProfiles=[];
// Model pickers in settings that re-render from the model cache.
const knownModelViews=[];
// One shared datalist per harness/profile pair, so rows don't each carry a copy.
const routingDatalists=new Map();
function routingDatalist(provider,modelProvider){
  const key=provider+'\u0000'+(modelProvider||'');
  let list=routingDatalists.get(key);
  if(!list){list=el('datalist');list.id='routing-models-'+routingDatalists.size;routingDatalists.set(key,list);$('routing-model-lists').append(list);}
  modelCatalog.fillDatalist(list,modelCatalog.lookup(provider,{modelProvider})?.options);
  return list;
}
function updateRoutingDecisionVisibility(){
  $('routing-decision-settings').hidden=$('routing-approach').value!=='decision_model';
  $('routing-decision-url-field').hidden=!!$('routing-decision-provider').value;
}
$('routing-approach').onchange=updateRoutingDecisionVisibility;
$('routing-decision-provider').onchange=updateRoutingDecisionVisibility;
function inferRoutingTier(provider,model){
  const m=(model||'').trim().toLowerCase();
  if(m){
    const tokens=m.split(/[^a-z0-9]+/).filter(Boolean);
    const hasTok=list=>tokens.some(t=>list.some(tok=>t===tok||(t.startsWith(tok)&&/^\d+$/.test(t.slice(tok.length)))));
    if(hasTok(['haiku','hydrogen','flash','mini','nano','lite','quick','luna','spark','small','fast']))return 'fast';
    if(hasTok(['opus','argon','max','ultra','heavy','deep','steady','pro']))return 'deep';
    if(hasTok(['sonnet','neon','sol','codex','medium','standard','balanced','gpt']))return 'balanced';
    return '';
  }
  if(provider==='opencode')return 'fast';
  if(provider==='claude-rust'||provider==='claude'||provider==='codex-rust'||provider==='codex'||provider==='antigravity')return 'balanced';
  return '';
}
// Harnesses switched off under Harnesses, including unsaved switches while settings are open.
function hiddenHarnesses(){
  const switches=[...$('default-model-fields').querySelectorAll('[data-visible]')];
  return new Set(switches.length?switches.filter(s=>s.getAttribute('aria-checked')!=='true').map(s=>s.dataset.visible):config.providers.filter(p=>p.hidden).map(p=>p.id));
}
// Hidden harnesses are never routed to, so they are not offered; a row that already
// names one keeps it, marked, rather than silently changing the saved candidate.
function fillRoutingProviders(select,selected){
  const hidden=hiddenHarnesses();
  select.replaceChildren();
  for(const p of config.providers){
    if(hidden.has(p.id)&&p.id!==selected)continue;
    select.append(new Option(hidden.has(p.id)?`${p.name} · hidden, skipped`:p.name,p.id));
  }
  select.value=selected&&[...select.options].some(o=>o.value===selected)?selected:(select.options[0]?.value||'');
}
function syncRoutingProviders(){
  for(const select of $('routing-candidates').querySelectorAll('.routing-provider')){
    const before=select.value;fillRoutingProviders(select,before);
    if(select.value!==before)select.dispatchEvent(new Event('change'));
  }
}
function addRoutingCandidateRow(candidate={}){
  const row=el('div','routing-candidate-row');
  const provider=el('select');provider.className='routing-provider';provider.setAttribute('aria-label','Agent');
  fillRoutingProviders(provider,candidate.provider&&config.providers.some(p=>p.id===candidate.provider)?candidate.provider:null);
  const mp=el('select');mp.className='routing-model-provider';mp.setAttribute('aria-label','Model provider');mp.append(new Option('Host env',''));
  for(const profile of routingModelProfiles)mp.append(new Option(profile.name,profile.id));
  mp.value=candidate.modelProvider||'';
  const model=el('input');model.className='routing-model';model.placeholder='Default model';model.maxLength=256;model.value=candidate.model||'';model.setAttribute('aria-label','Model');model.autocomplete='off';model.spellcheck=false;
  const tier=el('select');tier.className='routing-tier';tier.setAttribute('aria-label','Model tier');
  const autoTier=new Option('Auto','');
  const tierOption=(label,value,title)=>{const o=new Option(label,value);o.title=title;return o;};
  tier.append(autoTier,tierOption('Fast','fast','Low cost, quick turns'),tierOption('Balanced','balanced','Everyday work'),tierOption('Deep','deep','High cost, hardest problems'));
  tier.title='Model tier: Fast is low cost, Deep is high cost';
  tier.value=candidate.tier||'';
  const notes=el('input');notes.className='routing-notes';notes.placeholder='Optional routing hint (e.g. fast edits)';notes.maxLength=500;notes.value=candidate.notes||'';notes.setAttribute('aria-label','Routing hint');
  // Same power switch as the harness sections; off keeps the candidate but never routes to it.
  const enabled=el('button','harness-power routing-enabled');enabled.type='button';enabled.setAttribute('role','switch');
  enabled.append(el('span','harness-power-knob','⏻'));
  const setEnabled=on=>{enabled.setAttribute('aria-checked',String(on));row.classList.toggle('is-off',!on);};
  enabled.onclick=()=>setEnabled(enabled.getAttribute('aria-checked')!=='true');setEnabled(candidate.enabled!==false);
  const remove=el('button','routing-remove');remove.type='button';remove.title='Remove candidate';
  remove.innerHTML='<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4h8v2"/><path d="M19 6l-1 14H6L5 6"/><path d="M10 11v6M14 11v6"/></svg>';
  remove.onclick=()=>row.remove();
  const syncRow=()=>{
    const goose=provider.value==='goose',name=provider.selectedOptions[0]?.textContent||'candidate';
    enabled.setAttribute('aria-label',`Route to ${name}`);remove.setAttribute('aria-label',`Remove ${name} candidate`);
    mp.hidden=!goose;row.classList.toggle('has-model-provider',goose);
    const profile=goose&&mp.value||null;
    model.setAttribute('list',routingDatalist(provider.value,profile).id);
    const unknown=modelCatalog.unknownModel(model.value.trim(),provider.value,{modelProvider:profile});
    model.classList.toggle('is-unknown',unknown);
    model.title=unknown?'Not in the models this harness last listed. Load models under Harnesses to refresh.':'';
    const inferred=inferRoutingTier(provider.value,model.value);
    autoTier.textContent=inferred?`Auto (${inferred})`:'Auto';
  };
  provider.onchange=syncRow;mp.onchange=syncRow;model.oninput=syncRow;syncRow();knownModelViews.push(syncRow);
  const line=(...children)=>{const div=el('div','routing-candidate-line');div.append(...children);return div;};
  row.append(line(provider,mp,enabled,remove),line(model,tier),notes);
  $('routing-candidates').append(row);
}
$('add-routing-candidate').onclick=()=>addRoutingCandidateRow();
function readRoutingSettings(){
  const candidates=[...$('routing-candidates').querySelectorAll('.routing-candidate-row')].map(row=>{
    const [provider,mp,model,tier,notes]=['.routing-provider','.routing-model-provider','.routing-model','.routing-tier','.routing-notes'].map(c=>row.querySelector(c));
    const enabled=row.querySelector('.routing-enabled').getAttribute('aria-checked')==='true';
    return {
      provider:provider.value,
      ...(provider.value==='goose'&&mp.value?{modelProvider:mp.value}:{}),
      ...(model.value.trim()?{model:model.value.trim()}:{}),
      ...(tier.value?{tier:tier.value}:{}),
      ...(notes.value.trim()?{notes:notes.value.trim()}:{}),
      enabled,
    };
  });
  const rrStrategy=$('routing-rr-strategy').value||'quota_and_sessions';
  const rrQuotaLimit=Number.isInteger($('routing-rr-quota-limit').valueAsNumber)?Math.max(1,Math.min(100,$('routing-rr-quota-limit').valueAsNumber)):99;
  const roundRobin={strategy:rrStrategy,quotaLimitPercent:rrQuotaLimit};
  const protocol=$('routing-decision-protocol').value||'auto';
  const providerId=$('routing-decision-provider').value||null;
  const baseUrl=!providerId&&$('routing-decision-url').value.trim()?$('routing-decision-url').value.trim():null;
  const dmModel=$('routing-decision-model').value.trim()||null;
  const instructions=$('routing-decision-instructions').value.trim()||null;
  const timeout=Number.isInteger($('routing-decision-timeout').valueAsNumber)?$('routing-decision-timeout').valueAsNumber:5000;
  const decisionModel=(protocol!=='auto'||providerId||baseUrl||dmModel||instructions||timeout!==5000)?{
    protocol,
    ...(providerId?{modelProviderId:providerId}:{}),
    ...(baseUrl?{baseUrl}:{}),
    ...(dmModel?{model:dmModel}:{}),
    ...(instructions?{instructions}:{}),
    timeoutMs:timeout,
  }:null;
  return {
    mode:$('routing-mode').value||'off',
    approach:$('routing-approach').value||'quota_round_robin',
    candidates,
    roundRobin,
    ...(decisionModel?{decisionModel}:{}),
  };
}
async function openSettings(){
  const timeoutsReady=timeoutControls.load();
  parserScripts.load();
  secrets.close();secrets.refresh();mcpServers.load();
  notifications.load().then(()=>notifications.mount($('notification-controls'))).catch(error=>notifications.mount($('notification-controls'),error));
  try{
    modelProviders.loadSettings();
    const [settings,mpList]=await Promise.all([api('/api/settings'),api('/api/model-providers').catch(()=>({profiles:[]}))]);
    routingModelProfiles=mpList.profiles||[];
    $('settings-roots').replaceChildren();for(const root of settings.roots)addRoot(root);$('settings-error').textContent='';$('settings-saved').textContent='Save applies global defaults and host settings. Display, notifications, model providers, MCP servers, secrets and parsers save immediately.';
    gitSettings.populate(settings.git);
    $('default-communication-role').value=settings.defaultCommunicationRole||'participant';
    $('max-active-sessions').value=settings.maxActiveSessions;
    $('idle-sleep-hours').value=settings.idleSleepMinutes/60;
    const sr=settings.sessionRouting||{mode:'off',approach:'quota_round_robin',candidates:[]};
    $('routing-mode').value=sr.mode||'off';
    $('routing-approach').value=sr.approach||'quota_round_robin';
    $('routing-rr-strategy').value=sr.roundRobin?.strategy||'quota_and_sessions';
    $('routing-rr-quota-limit').value=sr.roundRobin?.quotaLimitPercent??99;
    const dmSelect=$('routing-decision-provider');
    $('routing-decision-protocol').value=sr.decisionModel?.protocol||'auto';
    dmSelect.replaceChildren(new Option('Custom base URL (no stored key)',''));
    for(const profile of routingModelProfiles.filter(p=>p.kind==='openai-compatible'))dmSelect.append(new Option(`${profile.name} (${profile.defaultModel})`,profile.id));
    dmSelect.value=sr.decisionModel?.modelProviderId&&[...dmSelect.options].some(o=>o.value===sr.decisionModel.modelProviderId)?sr.decisionModel.modelProviderId:'';
    $('routing-decision-url').value=sr.decisionModel?.baseUrl||'';
    $('routing-decision-model').value=sr.decisionModel?.model||'';
    $('routing-decision-timeout').value=sr.decisionModel?.timeoutMs||5000;
    $('routing-decision-instructions').value=sr.decisionModel?.instructions||'';
    $('routing-candidates').replaceChildren();$('routing-model-lists').replaceChildren();routingDatalists.clear();knownModelViews.length=0;
    for(const c of sr.candidates||[])addRoutingCandidateRow(c);
    // Rows and default-model fields render at once; their suggestions fill in
    // when the cached lists arrive.
    modelCatalog.refresh().then(()=>{for(const view of knownModelViews)view();});
    updateRoutingDecisionVisibility();
    const fields=$('default-model-fields');fields.replaceChildren();
    for(const provider of config.providers){
      // The power switch hides a harness from new sessions and collapses its defaults.
      const section=el('section','settings-section harness-settings'),heading=el('div','harness-heading'),title=el('h3','',provider.name),state=el('span','harness-state');
      title.id='harness-title-'+provider.id;section.setAttribute('aria-labelledby',title.id);
      const power=el('button','harness-power');power.type='button';power.setAttribute('role','switch');power.dataset.visible=provider.id;
      power.setAttribute('aria-label',`Show ${provider.name} in the new session picker`);power.append(el('span','harness-power-knob','⏻'));
      const body=el('div','harness-body');
      const setShown=on=>{power.setAttribute('aria-checked',String(on));section.classList.toggle('is-off',!on);body.hidden=!on;state.textContent=on?'':provider.optIn?'Off · opt in to offer in new sessions':'Hidden from new sessions';};
      power.onclick=()=>{setShown(power.getAttribute('aria-checked')!=='true');syncRoutingProviders();};
      heading.append(title,state,power);section.append(heading,body);setShown(!providerHidden(provider,settings));
      if(provider.localOnly)body.append(el('p','field-note','Runs on this server only; remote hosts do not offer it.'));
      hermesSettings.render(provider,body);
      if(provider.id!=='demo'){
        const id='default-model-'+provider.id,label=el('label','','Default model');label.htmlFor=id;
        const input=el('input');input.id=id;input.dataset.provider=provider.id;input.value=settings.defaultModels[provider.id]||'';input.placeholder='Harness default';input.maxLength=256;
        let profileSelect=null;
        if(provider.id==='goose'){
          const profileLabel=el('label','','Default model provider');profileLabel.htmlFor='default-model-provider';
          profileSelect=el('select');profileSelect.id='default-model-provider';
          profileSelect.append(new Option('Host environment configuration',''));
          for(const p of routingModelProfiles)profileSelect.append(new Option(`${p.name} · ${p.defaultModel}`,p.id));
          if(settings.defaultModelProvider&&!routingModelProfiles.some(p=>p.id===settings.defaultModelProvider))profileSelect.append(new Option('Unavailable saved provider',settings.defaultModelProvider));
          profileSelect.value=settings.defaultModelProvider||'';
          body.append(profileLabel,profileSelect);
        }
        const where=()=>({modelProvider:profileSelect?.value||null});
        const list=el('datalist');list.id=id+'-options';input.setAttribute('list',list.id);
        const note=el('div','field-note');note.id=id+'-note';input.setAttribute('aria-describedby',note.id);
        const showKnown=()=>{
          const known=modelCatalog.lookup(provider.id,where());
          modelCatalog.fillDatalist(list,known?.options);
          note.textContent=modelCatalog.unknownModel(input.value.trim(),provider.id,where())
            ?`“${input.value.trim()}” is not in the ${known.options.length} models this harness listed ${modelCatalog.age(known.updatedAt)}.`
            :known?.options.length?`${known.options.length} models listed ${modelCatalog.age(known.updatedAt)}.`:'Load models to choose from the models this harness lists.';
          note.classList.toggle('warning-text',modelCatalog.unknownModel(input.value.trim(),provider.id,where()));
        };
        if(profileSelect)profileSelect.onchange=()=>{
          input.value=profileSelect.value===(settings.defaultModelProvider||'')?settings.defaultModels.goose||'':'';
          input.placeholder=routingModelProfiles.find(p=>p.id===profileSelect.value)?.defaultModel||'Harness default';showKnown();
        };
        input.addEventListener('input',showKnown);knownModelViews.push(showKnown);showKnown();
        const load=el('button','settings-action','Load models');load.type='button';
        load.onclick=async()=>{
          load.disabled=true;load.textContent='Loading…';$('settings-error').textContent='';
          try{
            const cwd=rootValues().find(Boolean)||config.roots[0];
            const result=await modelCatalog.discover({provider:provider.id,cwd,...where()});
            if(!result.options?.length)$('settings-error').textContent='This harness did not advertise selectable models.';
            for(const view of knownModelViews)view();
          }catch(e){$('settings-error').textContent=e.message;}finally{load.disabled=false;load.textContent='Load models';}
        };
        const row=el('div','model-field');row.append(input,load);body.append(label,row,note,list);
      }
      if(provider.id==='goose'){
        const row=el('label','workspace-check'),labels=el('input');labels.type='checkbox';labels.id='goose-tool-labels';labels.checked=!!settings.gooseToolLabels;
        row.append(labels,document.createTextNode(' Generate tool call labels'));
        const wrap=labelWithInfo(row,'Goose asks the session model for a 3–8 word label for each tool call, shown as its card heading when it arrives. Each label is one extra request to that model, with thinking off and no prompt cache. Applies when a Goose harness next starts.','Goose tool label details');
        wrap.classList.add('workspace-check-row');body.append(wrap);
      }
      if(provider.id==='codex-rust'){
        const row=el('label','workspace-check'),v2=el('input');v2.type='checkbox';v2.id='codex-acp-v2';v2.checked=!!settings.codexAcpV2;
        v2.setAttribute('aria-describedby','codex-acp-v2-note');row.append(v2,document.createTextNode(' Use ACP v2 for Codex (Preview)'));
        const note=el('div','field-note','After Save, new and restarted Codex sessions use this choice. Running sessions keep their current protocol.');note.id='codex-acp-v2-note';
        body.append(row,note);
        const modeLabel=el('label','','Default sandbox / permission mode');modeLabel.htmlFor='codex-default-permission-mode';
        const mode=el('select');mode.id='codex-default-permission-mode';
        for(const [value,name] of [['agent-full-access','Full access'],['read-only','Read-only'],['workspace-write','Workspace access'],['agent','Auto review']]){
          const option=el('option','',name);option.value=value;mode.append(option);
        }
        mode.value=settings.codexDefaultPermissionMode||'agent-full-access';
        body.append(labelWithInfo(modeLabel,"Applies only to new Codex sessions. Full access allows unrestricted file and network access in the Codex harness. Existing sessions keep their saved mode. If the adapter does not advertise your choice, its current mode is kept and a note appears in Session options. This does not change Agentworks MCP/controller grants or host controls.","Codex sandbox and permission details"),mode);
      }
      if(provider.id==='claude-rust'){
        const row=el('label','workspace-check'),v2=el('input');v2.type='checkbox';v2.id='claude-acp-v2';v2.checked=!!settings.claudeAcpV2;
        v2.setAttribute('aria-describedby','claude-acp-v2-note');row.append(v2,document.createTextNode(' Use ACP v2 (Preview)'));
        const note=el('div','field-note','After Save, new and restarted Claude sessions use this choice. Running sessions keep their current protocol.');note.id='claude-acp-v2-note';
        body.append(row,note);
        const modeLabel=el('label','','Default permission mode');modeLabel.htmlFor='claude-default-permission-mode';
        const mode=el('select');mode.id='claude-default-permission-mode';
        for(const [value,name] of [['auto','Auto'],['default','Default'],['acceptEdits','Accept edits'],['plan','Plan']]){
          const option=el('option','',name);option.value=value;mode.append(option);
        }
        mode.value=settings.claudeDefaultPermissionMode||'auto';
        body.append(labelWithInfo(modeLabel,"Applies only to new Claude sessions. Auto uses Claude\u2019s normal Auto mode. If the adapter does not advertise your choice, its current permission mode is kept and a note appears in Session options. Reconnected sessions keep their saved mode.","Claude permission details"),mode);
      }
      if(provider.id==='antigravity'){
        const modeLabel=el('label','','Default permission mode');modeLabel.htmlFor='antigravity-default-permission-mode';
        const mode=el('select');mode.id='antigravity-default-permission-mode';
        for(const [value,name] of [['auto','Auto'],['default','Default'],['accept-edits','Accept edits'],['plan','Plan']]){
          const option=el('option','',name);option.value=value;mode.append(option);
        }
        mode.value=settings.antigravityDefaultPermissionMode||'auto';
        body.append(labelWithInfo(modeLabel,"Applies only to new Antigravity sessions. Auto approves edits and safe commands and asks before irreversible actions. If the adapter does not advertise your choice, its current mode is kept and a note appears in Session options. Reconnected sessions keep their saved mode.","Antigravity permission details"),mode);
      }
      fields.append(section);
    }
    syncRoutingProviders();
    await timeoutsReady;
    $('settings-dialog').showModal();
    $('settings-dialog').querySelector('.settings-content').scrollTop=0;
    refreshService();
  }catch(e){toast(e);}
};
$('dismiss-settings').onclick=()=>$('settings-dialog').close();
$('settings-form').onsubmit=async event=>{
  event.preventDefault();$('save-settings').disabled=true;$('settings-error').textContent='';
  try{
    const defaultModels={};for(const input of $('default-model-fields').querySelectorAll('input[data-provider]')){if(input.value.trim())defaultModels[input.dataset.provider]=input.value.trim();}
    const powers=[...$('default-model-fields').querySelectorAll('[data-visible]')],optIn=new Set(config.providers.filter(p=>p.optIn).map(p=>p.id));
    const hiddenProviders=powers.filter(power=>!optIn.has(power.dataset.visible)&&power.getAttribute('aria-checked')!=='true').map(power=>power.dataset.visible);
    const shownProviders=powers.filter(power=>optIn.has(power.dataset.visible)&&power.getAttribute('aria-checked')==='true').map(power=>power.dataset.visible);
    const timeouts=timeoutControls.pendingDefault();
    const settings=await api('/api/settings',{method:'PUT',body:JSON.stringify({git:gitSettings.value(),roots:rootValues().filter(Boolean),defaultModels,defaultModelProvider:$('default-model-provider')?.value||null,claudeDefaultPermissionMode:$('claude-default-permission-mode')?.value,codexDefaultPermissionMode:$('codex-default-permission-mode')?.value,antigravityDefaultPermissionMode:$('antigravity-default-permission-mode')?.value,gooseToolLabels:$('goose-tool-labels')?.checked,claudeAcpV2:$('claude-acp-v2')?.checked,codexAcpV2:$('codex-acp-v2')?.checked,hiddenProviders,shownProviders,defaultCommunicationRole:$('default-communication-role').value,sessionRouting:readRoutingSettings(),maxActiveSessions:Number.isInteger($('max-active-sessions').valueAsNumber)?$('max-active-sessions').valueAsNumber:undefined,idleSleepMinutes:Number.isFinite($('idle-sleep-hours').valueAsNumber)?Math.round($('idle-sleep-hours').valueAsNumber*60):undefined,...(timeouts?{timeouts}:{})})});
    if(timeouts)timeoutControls.acceptDefault(timeouts);
    config.roots=settings.roots;config.defaultModels=settings.defaultModels;config.defaultModelProvider=settings.defaultModelProvider;for(const p of config.providers)p.hidden=providerHidden(p,settings);config.defaultCommunicationRole=settings.defaultCommunicationRole||'participant';config.sessionRouting=settings.sessionRouting;applyRoots();
    $('settings-dialog').close();toast('Settings saved. They apply to new sessions.','success');
  }catch(e){$('settings-error').textContent='Host settings were not saved: '+e.message+' Display preferences are stored separately in this browser.';}finally{$('save-settings').disabled=false;}
};
document.addEventListener('keydown',event=>{if(event.key==='n'&&!event.ctrlKey&&!event.metaKey&&!event.altKey&&!document.activeElement?.isContentEditable&&!['INPUT','TEXTAREA','SELECT'].includes(document.activeElement?.tagName)&&!document.querySelector('dialog[open]')){event.preventDefault();openCreate();}});
const diffView=setupDiff({api,root:$('side-diff'),enhanceBlocks:display.enhance});
sessionSecrets=setupSessionSecrets({$,api,el,getActive:()=>active});
timeoutControls=setupTimeoutControls({$,api,getActive:()=>active,sections:[sessionSecrets]});
parserScripts=setupParserScripts({$,api,el});
secretsLock=setupSecretsLock({$,api,toast,onChange:()=>{if($('settings-dialog').open)secrets.refresh();}});
secrets=setupSecrets({$,api,el,toast,lock:secretsLock});
const mcpServers=setupMcpServers({$,api,el,getProjects:()=>projects});
$('settings-dialog').addEventListener('close',()=>secrets.close());
workspace=createWorkspace({api,toast,labels,uuid,imageViewer,modelCatalog,
  viewChanged(view){
    if(view==='host-terminal'){
      terminalHost=hosts.find(host=>host.id===(terminalHost?.id||localStorage.getItem('agentworks-terminal-host')));
      if(!terminalHost){workspace.showView('sessions',{history:false});return;}
      $('header-title').textContent=terminalHost.name+' · Terminal';$('host-terminal-title').textContent=terminalHost.name+' · Terminal';
      hostTerminal.open();document.body.classList.remove('menu-open');
    }else if(active&&!$('conversation').hidden)setTitle(active.title);else $('header-title').textContent='Overview';
  },navigate(mode){navigateHistory(mode);},
  openBrowser(){
    workspace.showView('sessions',{history:false});
    showBrowser();
    navigateHistory('push',{agentworks:'browser'});
  },getWorkflowActions:()=>workflowActions.filter(a=>a.context==='pr'),
  runWorkflowAction:runWorkflowAction,
  openGithubSession(row){openCreate(prCreateContext(row));
  },getConfig:()=>config,getActive:()=>active,selectSession,openCreate,refreshSessions,enhanceBlocks:display.enhance,openSettings,
  overview(){ $('conversation').hidden=true;$('welcome').hidden=false;localStorage.removeItem('agentworks-session');setTitle('Overview');navigateHistory('push'); },
  openPanel:tab=>sidePanel?.open(tab),
  appendDraft(text){if(!active)return;const current=$('prompt').value;$('prompt').value=current?current+'\n\n'+text:text;drafts[active.id]=$('prompt').value;sessionStorage.setItem('agentworks-drafts',JSON.stringify(drafts));promptResize.size();renderComposer();},
});
const hermesSettings=setupHermesSettings({$,el,api,socketUrl});
const sessionTerminal=setupTerminal({$,api,getActive:()=>active,socketUrl,onSelect:view=>{subagents.select(view);updateControls();scheduleDraw();}});
const hostTerminal=setupTerminal({$:id=>$(id==='session-terminal'?'host-terminal-view':id.replace(/^terminal-/,'host-terminal-')),api,getActive:()=>terminalHost,socketUrl,tabs:false,endpoint:id=>`/api/hosts/${id}/terminal`});
$('host-terminal-back').onclick=()=>{if(phone()){workspace.showView('sessions',{history:false});sidebar();showBrowser();navigateHistory('push',{agentworks:'browser'});}else{workspace.showView('sessions');sidebar();}};

sidePanel=setupSidePanel({panel:$('side-panel'),tabs:{files:$('side-tab-files'),diff:$('side-tab-diff')},triggers:{files:$('session-files'),diff:$('session-diff')},close:$('side-close'),renderers:{files:workspace.sideFiles,diff:diffView},getActive:()=>active,phone});
async function init(){
  config=await api('/api/status');
  globalThis.browserDiagnostics?.context({build:config.build||''});
  $('host-address').textContent=location.host+' · '+(buildLabel(config.build)||'Linux prototype');
  renderProviderPicker();
  applyRoots();
  await refreshSessions();
  try{workflowActions=customActions((await api('/api/scripts')).scripts);}catch(error){toast('Could not load workflow actions: '+error.message);}
  const params=new URLSearchParams(location.search);
  const hasUrlView=['sessions','files','automations','github','host-terminal'].includes(params.get('view'));
  if(params.get('view')==='host-terminal'&&params.get('host')){
    terminalHost=hosts.find(h=>h.id===params.get('host'))||null;
  }
  if(params.has('notificationSession')||params.has('notificationAutomation')){
    try{await openNotificationAlert({sessionId:params.get('notificationSession'),automationId:params.get('notificationAutomation'),seq:Number(params.get('notificationSeq')),event:params.get('notificationEvent')},{history:false});}catch(error){toast('Could not open notification: '+error.message);}
  }else if(params.has('session')){
    const target=sessions.find(s=>s.id===params.get('session'));
    if(target){selectSession(target,{history:false});sessionTerminal.select('chat');}
    if(hasUrlView)workspace.restoreView();
  }else{
    const saved=sessions.find(s=>s.id===localStorage.getItem('agentworks-session'));
    if(saved)selectSession(saved,{history:false});
    workspace.restoreView();
  }
  // The dashboard's Settings link opens the dialog here; drop the flag so a reload doesn't reopen it.
  if(params.has('settings'))openSettings();
  historyReady=true;
  navigateHistory('replace',{agentworks:phone()&&!active&&workspace.view()==='sessions'?'browser':'chat',canPopToBrowser:false});
  setInterval(()=>refreshSessions().catch(()=>{}),5000);
  notifications.start();
  notificationTray=setupNotificationTray({openAlert:openNotificationAlert,onAlertsChange:updateNotificationIndicators,getOrchestrator:()=>orchestratorId});
  window.addEventListener('focus',()=>{if(isAutoDismissEnabled()&&active?.id)notificationTray?.dismissSessionAlerts(active.id);});
}
init().catch(error=>{globalThis.browserDiagnostics?.report(error);toast('Cannot reach the local server: '+error.message);});

const selectAgents=setupSettingsTabs($('agents-dialog'));
setupCommunication({api,getActive:()=>active,getSessions:()=>sessions,selectSession,toast,getOrchestrator:()=>orchestratorId,onOpen:()=>selectAgents('messages')});
setupInboxDelivery({api,getActive:()=>active,toast,uuid});

const github=setupGithub({api,getActive:()=>active});
setupGitContext({api,getActive:()=>active,getHosts:()=>hosts,openRepoConfig:options=>repoConfig.open(options)});
const worktreeOwnership=setupWorktreeOwnership({api,toast,getPartner:s=>s?.pair?.partnerId?sessions.find(x=>x.id===s.pair.partnerId)||null:null});
setupControllers({api,toast,getProject:()=>editingProject});

// A chosen harness command only reaches the composer; nothing here submits a turn.
function insertCommand(text) {
  if(!active)return;
  const current=$('prompt').value;
  $('prompt').value=/^\s*[/\$]\S*$/.test(current)||!current.trim()?text+' ':current.replace(/\s+$/,'')+' '+text+' ';
  $('prompt').dispatchEvent(new Event('input'));
  $('prompt').focus();
}
// Apple keyboards use ⌘ for the same shortcut.
if(/Mac|iPhone|iPad/.test(navigator.platform)){$('palette-shortcut').textContent='⌘K';$('palette-open').title='Command palette (⌘K)';}
function prCreateContext(row){
  const pr=row.pr,repo=row.repository,request={...repo,repo:repo.name,number:pr.number,headSha:pr.headSha};delete request.name;
  const branch=`pr-${pr.number}-${(pr.headBranch||'work').replace(/[^a-zA-Z0-9_/-]/g,'-').slice(0,150)}-${uuid().slice(0,6)}`;
  return {title:`PR #${pr.number}: ${pr.title}`.slice(0,80),workspaceMode:'newWorktree',githubPr:request,worktreePrefill:{branch,baseRef:pr.headSha,pullRequest:request}};
}
const actionForm=setupActionForm({api,el,storage:sessionStorage,uuid,
  getProjects:()=>projects,getProviders:()=>config?.providers||[],
  onInspect:id=>selectSession(sessions.find(s=>s.id===id)||{id}),
  getContext:()=>({projectId:workspace?.context().projectId??active?.projectId??null,sessionId:active?.id||null}),
  async onComplete(result){
    await refreshSessions();
    if(result.status==='succeeded'){
      const created=result.operations?.filter(op=>op.kind==='create_session').at(-1)?.result;
      if(created)selectSession(sessions.find(session=>session.id===created.id)||created);
      toast('Action completed.','success');
    }
  },
});
function runWorkflowAction(action,row){
  try{actionForm.open(action,row);}catch(error){toast(error);}
}
document.addEventListener('scripts-changed',event=>{workflowActions=customActions(event.detail);});
document.addEventListener('keydown',event=>{
  if(document.querySelector('dialog[open]')||event.target.closest?.('input,textarea,select,[contenteditable],.xterm'))return;
  const matches=workflowActions.filter(a=>matchesActionHotkey(event,a.hotkey));
  if(!matches.length)return;
  event.preventDefault();
  if(matches.length>1){toast('Several workflow actions use this hotkey. Choose one in the command palette or change its Starlark definition.');return;}
  runWorkflowAction(matches[0],workspace?.selectedPr());
});
function usageCommand(){return availableCommands.find(c=>c.name===(active?.provider?.startsWith('claude')?'usage':'status'));}
setupPalettes({
  $,labels,selectSession,
  fallbackFocus:()=>active?$('prompt'):null,
  state:()=>({active,recent:readStorage(localStorage,'agentworks-recent-sessions',[]),orchestrator:!!active&&active.id===orchestratorId,status,connected,sessions,projects,hosts,commands:availableCommands,customActions:workflowActions,selectedPr:workspace?.selectedPr(),
    usageAvailable:!!active&&(active.provider==='antigravity'||['claude','claude-rust','codex','codex-rust'].includes(active.provider)&&!!usageCommand()),
    views:{files:()=>$('nav-files').click(),automations:()=>$('nav-automations').click()}}),
  handlers:{
    customAction:runWorkflowAction,
    newSession:()=>openCreate(),
    importSession:()=>openImport(),
    newProject:()=>openProjectDialog(),
    settings:openSettings,
    githubSettings:async()=>{await openSettings();$('settings-tab-github').click();},
    sessionGithubSettings:()=>github.open(),
    agents:()=>{if(active)$('session-agents').click();},
    workspaceInfo:()=>{if(active)$('session-workspace').click();},
    diff:()=>sidePanel.open('diff'),
    sessionFiles:()=>sidePanel.open('files'),
    lifecycle:()=>{if(active){$('lifecycle-menu').open=true;[...$('lifecycle-menu').querySelectorAll('.lifecycle-actions :is(button,select)')].find(c=>c.offsetParent)?.focus();}},
    forkSession:()=>{if(active)openFork();},
    pairSession:()=>{if(active)openPair();},
    rename:()=>{if(active)openRename(active);},
    sessionSettings:()=>{if(active)$('session-settings').click();},
    archive:()=>{if(active)archiveSession(active);},
    suspend:()=>{if(active&&!$('suspend-session').disabled)$('suspend-session').click();},
    restart:()=>{if(active&&!$('restart-session').disabled)$('restart-session').click();},
    changeDirectory:()=>{if(active&&!$('change-directory').disabled)$('change-directory').click();},
    additionalDirectories:()=>{if(active&&!$('additional-directories').disabled)additionalDirectories.open();},
    addDirectory:()=>{if(active&&!$('additional-directories').disabled)additionalDirectories.add();},
    editProject:()=>{const project=projects.find(p=>p.id===active?.projectId);if(project)openProjectDialog(project);},
    deleteEverywhere:()=>{if(active)deleteSession(active,true);},
    resume:()=>{if(active&&connected&&['suspended','error'].includes(status))resumeSession(active.id);},
    stop:()=>{if(active&&connected&&['running','waiting'].includes(status))$('stop').click();},
    usage:()=>{if(active&&connected&&status==='idle')$('show-usage').click();},
    deleteSession:()=>{if(active)$('close-session').click();},
    insertCommand,
  },
});

async function refreshContinuation(){
  const id=active?.id;if(!id)return;
  try{const snapshot=await api(`/api/sessions/${id}`);if(active?.id===id){active.continuation=snapshot.session.continuation;renderContinuation();updateControls();}}catch(e){toast(e);}
}
function renderContinuation(){
  const p=active?.continuation||{};
  const boundKey=active?.id+':'+(p.authorization||0);
  if($('continuation-attempts').dataset.policy!==boundKey){
    $('continuation-attempts').dataset.policy=boundKey;$('continuation-attempts').value=p.maxAttempts||3;
    const d=new Date(p.deadline||Date.now()+86400000);$('continuation-deadline').value=new Date(d.getTime()-d.getTimezoneOffset()*60000).toISOString().slice(0,16);
  }
  $('continuation-enabled').checked=!!p.enabled;
  $('continuation-label').textContent=p.enabled?'On':'Off';composerMenu.setFlag(!!p.enabled);
  const due=p.dueAt?new Date(p.dueAt):null;
  $('continuation-status').textContent=[p.limited?'Paused by usage limit':'',p.reason,due?`Resumes ${due.toLocaleString()} · ${Math.max(0,Math.ceil((p.dueAt-Date.now())/1000))}s remaining`:p.limited?'Reset unknown or timer cancelled — choose a time or resume deliberately':'',`Policy: ${p.origin||'default off'}${p.parent?' · parent '+p.parent:''}`,p.enabled?`${p.attempts}/${p.maxAttempts} attempts · deadline ${new Date(p.deadline).toLocaleString()}`:'',p.source,active?.provider==='opencode'?'OpenCode automatic reset detection unavailable; use manual session controls':'',p.observedAt?'Data observed '+new Date(p.observedAt).toLocaleString():'No provider reset data'].filter(Boolean).join(' · ');
  $('continuation-schedule').disabled=!p.enabled||!p.limited;
  $('continuation-now').disabled=(!p.limited&&readStorage(sessionStorage,'agentworks-manual-continuation',null)?.sid!==active?.id)||!!$('continuation-now').dataset.busy;
}
async function setContinuation(payload){if(!active)return;try{await api(`/api/sessions/${active.id}/continuation`,{method:'PUT',body:JSON.stringify(payload)});await refreshContinuation();}catch(e){toast(e);}}
$('continuation-save-bounds').onclick=()=>{const deadline=new Date($('continuation-deadline').value).getTime(),maxAttempts=Number($('continuation-attempts').value);if(!Number.isFinite(deadline)||!Number.isInteger(maxAttempts)){toast('Choose a valid deadline and attempt count');return;}setContinuation({enabled:true,deadline,maxAttempts});};
$('continuation-enabled').onchange=()=>setContinuation({enabled:$('continuation-enabled').checked});
$('continuation-cancel').onclick=()=>setContinuation({enabled:false});
$('continuation-schedule').onclick=()=>{const due=new Date($('continuation-time').value).getTime();if(!Number.isFinite(due)){toast('Choose a valid local time');return;}setContinuation({enabled:true,manualDueAt:due});};
$('continuation-now').onclick=async()=>{
  if(!active||$('continuation-now').dataset.busy)return;
  const id=active.id,button=$('continuation-now');button.dataset.busy='yes';button.disabled=true;
  let pending=readStorage(sessionStorage,'agentworks-manual-continuation',null);
  if(pending?.sid!==id)pending={sid:id,requestId:uuid(),started:false};
  sessionStorage.setItem('agentworks-manual-continuation',JSON.stringify(pending));
  try{
    if(!pending.started){
      await api(`/api/sessions/${id}/cancel`,{method:'POST',body:'{}'});
      await api(`/api/sessions/${id}/resume`,{method:'POST',body:'{}'});
      for(let i=0;i<300;i++){
        const current=await api(`/api/sessions/${id}`);
        if(current.session.status==='idle')break;
        if(current.session.status==='error')throw new Error('Native resume failed; inspect session error');
        await new Promise(r=>setTimeout(r,250));if(i===299)throw new Error('Native session is not ready');
      }
      pending.started=true;sessionStorage.setItem('agentworks-manual-continuation',JSON.stringify(pending));
    }
    await api(`/api/sessions/${id}/prompt`,{method:'POST',body:JSON.stringify({text:'Inspect current task and tool results, then continue the unfinished assigned task within its saved scope and stop instructions. Do not replay prior commands. If complete, report completion.',requestId:pending.requestId})});
    sessionStorage.removeItem('agentworks-manual-continuation');
  }catch(e){toast(e);}finally{delete button.dataset.busy;renderContinuation();}
};
setInterval(()=>{if(active?.continuation?.dueAt)renderContinuation();},1000);

$('session-filter').value=readStorage(localStorage,'agentworks-session-filter','active');
$('session-filter').onchange=()=>{localStorage.setItem('agentworks-session-filter',JSON.stringify($('session-filter').value));sidebar();};
// The rename dialog edits the session it was opened for; browser menus can
// target sessions other than the active one.
let renameTarget=null;
function openRename(session){
  renameTarget=session;
  $('rename-title').value=session.title;$('rename-error').textContent='';
  $('rename-dialog').showModal();$('rename-title').focus();
}
$('rename-session').onclick=()=>{if(active)openRename(active);};
// Codex keeps its own rollout file per conversation and never shortens it; every
// context compaction appends a checkpoint. Compacting keeps the latest one onward.
const codexProviders=['codex','codex-rust'];
const fileSize=b=>b<1048576?`${Math.max(1,Math.round(b/1024))} KB`:b<1073741824?`${(b/1048576).toFixed(b<10485760?1:0)} MB`:`${(b/1073741824).toFixed(1)} GB`;
let codexTranscript=null;
async function loadCodexTranscript(){
  const button=$('codex-transcript'),session=active;
  if(!session||!codexProviders.includes(session.provider)||session.hostId!=='local'){button.hidden=true;return null;}
  try{
    const info=await api(`/api/sessions/${encodeURIComponent(session.id)}/codex-transcript`);
    if(active!==session)return null;
    button.hidden=!info.available;if(info.available)button.textContent=`Codex transcript · ${fileSize(info.bytes)}…`;
    codexTranscript={sessionId:session.id,...info};return codexTranscript;
  }catch{button.hidden=true;return null;}
}
function renderCodexTranscript(info){
  const n=info.checkpoints;
  $('codex-transcript-size').textContent=`${fileSize(info.bytes)} on disk · ${n} compaction checkpoint${n===1?'':'s'}.`;
  const worthwhile=info.compactedBytes!=null&&info.compactedBytes<info.bytes;
  $('codex-transcript-plan').textContent=info.running?'Suspend the harness first: Codex writes to this file while it runs.'
    :worthwhile?`Compacting keeps the latest checkpoint and what follows: about ${fileSize(info.compactedBytes)}.`
    :info.compactedBytes==null?'Codex has not compacted this conversation yet, so there is nothing to remove.':'The file already starts at its latest checkpoint.';
  $('codex-transcript-compact').disabled=info.running||!worthwhile;
  const backups=info.backups||[],kept=backups.reduce((sum,b)=>sum+b.bytes,0);
  $('codex-transcript-backup').hidden=$('codex-transcript-delete-backup').hidden=!backups.length;
  $('codex-transcript-backup').textContent=backups.length?`The original is kept beside it as a backup (${fileSize(kept)}). Delete it once the session resumes normally.`:'';
}
$('lifecycle-menu').addEventListener('toggle',()=>{if($('lifecycle-menu').open)loadCodexTranscript();});
$('codex-transcript').onclick=async()=>{
  $('lifecycle-menu').open=false;sessionMenu.close();$('codex-transcript-error').textContent='';
  const info=await loadCodexTranscript();if(!info)return;
  renderCodexTranscript(info);$('codex-transcript-dialog').showModal();
};
$('codex-transcript-dismiss').onclick=()=>$('codex-transcript-dialog').close();
async function codexTranscriptAction(path,method,busy){
  const id=codexTranscript?.sessionId;if(!id)return;
  for(const b of $('codex-transcript-dialog').querySelectorAll('button'))b.disabled=true;
  $('codex-transcript-error').textContent='';$('codex-transcript-plan').textContent=busy;
  try{
    const info=await api(`/api/sessions/${encodeURIComponent(id)}/codex-transcript${path}`,{method,body:method==='POST'?'{}':undefined});
    codexTranscript={sessionId:id,...info};
    if(info.result)toast(`Codex transcript compacted: ${fileSize(info.result.before)} → ${fileSize(info.result.after)}`,'success');
    if(active?.id===id)$('codex-transcript').textContent=`Codex transcript · ${fileSize(info.bytes)}…`;
    renderCodexTranscript(info);
  }catch(error){$('codex-transcript-error').textContent=error.message;if(codexTranscript)renderCodexTranscript(codexTranscript);}
  finally{for(const b of $('codex-transcript-dialog').querySelectorAll('button:not(#codex-transcript-compact)'))b.disabled=false;}
}
$('codex-transcript-form').onsubmit=event=>{event.preventDefault();codexTranscriptAction('/compact','POST','Compacting…');};
$('codex-transcript-delete-backup').onclick=()=>codexTranscriptAction('','DELETE','Deleting the backup…');
$('rename-dismiss').onclick=()=>$('rename-dialog').close();
$('rename-form').onsubmit=async event=>{
  event.preventDefault();const id=renameTarget?.id;if(!id)return;
  try{const updated=await api(`/api/sessions/${id}`,{method:'PATCH',body:JSON.stringify({title:$('rename-title').value})});if(active?.id===id){Object.assign(active,updated);setTitle(updated.title);}await refreshSessions();renameTarget=null;$('rename-dialog').close();}catch(e){$('rename-error').textContent=e.message;}
};
async function archiveSession(session){
  if(!session)return;
  const id=session.id;
  try{const updated=await worktreeOwnership.archive(session);if(!updated)return;if(active?.id===id)Object.assign(active,updated);await refreshSessions();updateControls();}catch(e){toast(e);}
}
async function removeRetainedWorktree(session){
  try{if(await worktreeOwnership.removeRetained(session))await refreshSessions();}catch(e){toast(e);}
}
$('archive-session').onclick=()=>archiveSession(active);
$('fork-session').onclick=()=>openFork();
$('pair-session').onclick=()=>openPair();
$('pair-partner').onclick=()=>{const partner=active?.pair?.partnerId?sessions.find(s=>s.id===active.pair.partnerId):null;if(partner)selectSession(partner);};
setupContextMenu({onError:message=>toast(message),resolve(target){
  const selection=window.getSelection(),selectedText=selection?.toString();
  if(selectedText&&target.closest('#messages article.message')){
    const node=target.closest('#messages article.message'),body=node?.querySelector('.message-body');
    const range=selection.rangeCount===1?selection.getRangeAt(0):null;
    if(body&&range&&body.contains(range.startContainer)&&body.contains(range.endContainer)&&selectedText.trim()){
      // Capture before the menu takes focus or a streaming render replaces the DOM.
      return {origin:node,focus:target.closest('.markdown-reply-item,.markdown-reply-block')||node,label:'Selected text actions',actions:[
        {label:'Quote selected text',run:()=>quoteInReply(selectedText)},
        {label:'Copy selected text',run:async()=>{if(!await display.copy(selectedText))throw new Error('Could not copy the selected text.');toast('Selected text copied.','success');}},
      ]};
    }
    return null;
  }
  const githubContext=workspace?.githubContext(target);if(githubContext)return githubContext;
  if(target.closest('a[href]'))return null;
  const row=target.closest('.session-item');
  if(row){
    const session=sessions.find(s=>s.id===row.dataset.sessionId);if(!session)return null;
    return {origin:row,focus:row.querySelector('.session-select')||row,label:`Actions for ${session.title}`,actions:[
      {label:'Fork session…',run:()=>openFork(session)},
      {label:'Pair session…',disabled:!!session.pair||!!session.archived,run:()=>openPair(session)},
      {label:'Rename session…',run:()=>openRename(session)},
      {label:'Session settings…',run:()=>timeoutControls.open(session)},
      ...((session.provider==='goose'&&session.modelProvider)||session.provider==='harness'?[{label:'Change model provider…',disabled:!['idle','error'].includes(sessionActionStatus(session))||!!session.archived||!!session.providerHistoryDeletion,run:()=>sessionModelProvider.open(session)}]:[]),
      {label:'Change directory…',disabled:!canRestartSession(session),run:()=>changeDirectory(session)},
      ...(supportsAdditional(session)?[{label:'Additional directories…',disabled:!canRestartSession(session),run:()=>additionalDirectories.open(session)}]:[]),
      {label:'Restart harness',disabled:!canRestartSession(session),run:()=>sessionLifecycle(session,'restart')},
      ...(['suspended','error'].includes(sessionActionStatus(session))?[{label:'Resume session',disabled:!!session.archived||!!session.providerHistoryDeletion,run:()=>sessionLifecycle(session,'resume')}]:[]),
      {label:'Suspend harness',disabled:['suspended','closed'].includes(sessionActionStatus(session)),run:()=>sessionLifecycle(session,'suspend')},
      {label:session.archived?'Unarchive session':'Archive session',disabled:!session.archived&&['running','waiting','cancelling','busy'].includes(sessionActionStatus(session)),run:()=>archiveSession(session)},
      ...(session.archived&&session.worktree?.owned&&!session.worktree.removed?[{label:'Remove worktree…',danger:true,run:()=>removeRetainedWorktree(session)}]:[]),
      ...(session.providerCapabilities?.delete?[{label:'Delete everywhere…',danger:true,run:()=>deleteSession(session,true)}]:[]),
      {label:'Delete history…',danger:true,run:()=>deleteSession(session)},
    ].filter(action=>session.id!==orchestratorId||!['Fork session…','Pair session…','Change model provider…','Change directory…','Additional directories…','Archive session','Unarchive session','Remove worktree…','Delete everywhere…','Delete history…'].includes(action.label))};
  }
  const heading=target.closest('.tree-heading[data-project-id]');
  if(heading){
    const project=projects.find(p=>p.id===heading.dataset.projectId);if(!project)return null;
    return {origin:heading,label:`Actions for ${project.name}`,actions:[
      {label:'Edit project…',run:()=>openProjectDialog(project)},
      ...(project.tasksEnabled?[{label:'Tasks…',run:()=>projectTasks.open(project.id)}]:[]),
      {label:project.archived?'Unarchive project':'Archive project…',run:()=>archiveProject(project)},
      {label:'Delete project…',danger:true,run:()=>openProjectRemove('delete',project)},
    ]};
  }
  const block=target.closest('.markdown-reply-block'),item=target.closest('.markdown-reply-item');
  if(target.closest('a,button,input,textarea,select,img')||(!block&&target.closest('pre,code')))return null;
  const node=target.closest('#messages article.message');
  const message=node&&transcript.find(m=>m.id===node.dataset.messageId);
  if(!message?.text)return null;
  const table=target.closest('table')||block?.querySelector(':scope > table');
  return {origin:item||block||node,label:item?'List item actions':block?'Markdown block actions':'Message actions',actions:[
    ...(item?.replyMarkdown?[{label:'Quote list item in reply',run:()=>quoteInReply(item.replyMarkdown)}]:[]),
    ...(table?[{label:'Copy formatted',run:async()=>{if(!await display.copy(formatTableForCopy(table)))throw new Error('Could not copy the table. Select its text and copy manually.');toast('Formatted table copied.','success');}}]:[]),
    ...(block?.replyMarkdown?[{label:'Quote block in reply',run:()=>quoteInReply(block.replyMarkdown)}]:[]),
    {label:'Copy message',run:async()=>{if(!await display.copy(message.text))throw new Error('Could not copy the message. Select its text and copy manually.');toast('Message copied.','success');}},
    {label:'Quote in reply',run:()=>quoteInReply(message.text)},
  ]};
}});
function sessionActionStatus(session){return active?.id===session.id?status:session.status;}
function canRestartSession(session){return ['idle','suspended','error'].includes(sessionActionStatus(session))&&!session.archived&&!session.providerHistoryDeletion;}
async function sessionLifecycle(session,action){
  if(!session)return;
  const id=session.id;
  try{
    const updated=await api(`/api/sessions/${id}/${action}`,{method:'POST',body:'{}'});
    if(active?.id===id&&updated?.id===id){Object.assign(active,updated);status=updated.status;updateControls();}
    if(active?.id===id)$('lifecycle-menu').open=false;
    if(action==='restart')toast('Restarting harness…','success');
    await refreshSessions();
  }catch(e){toast(e);}
}
$('suspend-session').onclick=()=>sessionLifecycle(active,'suspend');
$('restart-session').onclick=()=>sessionLifecycle(active,'restart');
$('additional-directories').onclick=()=>{$('lifecycle-menu').open=false;additionalDirectories.open();};
// Unknown until the harness first initializes; the server checks again when it starts.
function supportsAdditional(session=active){const caps=session?.providerCapabilities;return !caps||typeof caps!=='object'||!!caps.additionalDirectories;}
// The conversation stays; the harness reopens it in the chosen folder.
async function changeDirectory(session=active){
  if(!session)return;
  $('lifecycle-menu').open=false;
  const hostId=session.hostId||'local',host=hosts.find(h=>h.id===hostId);
  const path=await directoryPicker.pick({hostId,hostName:host?.name||'Local',start:session.cwd});
  if(!path)return;
  try{
    const result=await api(`/api/sessions/${session.id}/directory`,{method:'POST',body:JSON.stringify({cwd:path})});
    toast(result.unchanged?'Already in that directory':result.restarted?'Moving the session and restarting its harness…':'Directory changed; it applies when the harness resumes','success');
  }catch(e){toast(e);}
};

$('change-directory').onclick=()=>changeDirectory();

$('dismiss-lifecycle').onclick=()=>{$('lifecycle-menu').open=false;$('lifecycle-menu').querySelector('summary').focus();};
$('lifecycle-menu').addEventListener('keydown',event=>{if(event.key==='Escape'){$('dismiss-lifecycle').click();event.stopPropagation();}});
// Toolbar dropdowns close on an outside press; Session actions also closes once an action is chosen.
document.addEventListener('pointerdown',event=>{for(const menu of [$('lifecycle-menu'),$('session-config-options')])if(menu.open&&!menu.contains(event.target))menu.open=false;});
$('lifecycle-menu').querySelector('.lifecycle-actions').addEventListener('click',event=>{if(event.target.closest('button')&&event.target.id!=='dismiss-lifecycle')$('lifecycle-menu').open=false;});

// Polling never submits or replays a restart request. Identity is server-owned and durable.
const serviceSection=document.createElement('fieldset');serviceSection.id='service-controls';
serviceSection.innerHTML=`<legend>Service · all projects</legend><p id="service-status" role="status" aria-live="polite">Loading service status…</p><label for="service-mode">Restart behavior</label><select id="service-mode"><option value="wait">Wait until all work is idle</option><option value="interrupt">Interrupt ALL active sessions</option></select><label for="service-expiry">Drain expiry (seconds, 5–900)</label><input id="service-expiry" type="number" min="5" max="900" value="300"><label for="service-release">Prepared release (blank keeps current executable)</label><input id="service-release" maxlength="128" placeholder="Immutable release basename"><div class="settings-actions"><button type="button" id="service-restart" class="settings-action">Restart service</button><button type="button" id="service-cancel" class="settings-action" hidden>Cancel pending restart</button></div><p id="service-error" class="error-text" role="alert"></p>`;
$('settings-service-slot').replaceWith(serviceSection);
api('/api/auth').then(auth=>{
 if(!auth.user)return;
 const row=document.createElement('p');row.id='auth-status';row.append(`Signed in as ${auth.user}. `);
 const out=document.createElement('button');out.type='button';out.id='sign-out';out.className='settings-action';out.textContent='Sign out';
 out.onclick=async()=>{try{await api('/api/auth/logout',{method:'POST'});}finally{location.reload();}};
 row.append(out);serviceSection.append(row);
}).catch(()=>{});
let servicePending=null,servicePolling=false;
async function refreshService(){
 if(servicePolling||!$('settings-dialog').open)return;servicePolling=true;
 try{
  const s=await api('/api/service/restart');const a=s.activity;servicePending=s.requests.find(r=>['draining','dispatching'].includes(r.phase)||['pending','opening'].includes(r.handoffPhase));
  const latest=s.requests[0];const remaining=servicePending?Math.max(0,Math.ceil((servicePending.expiresAt-Date.now())/1000)):0;
  $('service-status').textContent=`Instance ${s.instanceId.slice(0,8)} · ${s.restartSupported?'Supervised restart available':'Restart unavailable: run as the systemd user service (agentworks service --install)'}. ${a.activeTurns} active turns, ${a.approvals} approvals, ${a.workspacePreparations} workspace preparations, ${a.startingHarnesses} harnesses starting.`+(latest?` Request ${latest.request.requestId}: ${latest.phase} · ${latest.detail}${latest.handoffPhase?' · handoff '+latest.handoffPhase:''}.`:'')+(servicePending?` Drain expires in ${remaining}s.`:'')+(s.managerError?' '+s.managerError:'');
  $('service-restart').disabled=!s.restartSupported||!!servicePending;$('service-cancel').hidden=!servicePending||servicePending.phase==='dispatching';
 }catch(e){$('service-status').textContent='Service disconnected. Waiting to reconnect and read the durable outcome…';}finally{servicePolling=false;}
}
$('service-restart').onclick=async()=>{
 const interrupt=$('service-mode').value==='interrupt';
 if(!confirm(interrupt?'GLOBAL service restart will interrupt active turns and approvals in ALL projects. Restart now?':'GLOBAL service restart will block new work in ALL projects, wait until idle, then disconnect all sessions. Continue?'))return;
 const requestId=uuid();$('service-restart').disabled=true;$('service-error').textContent='';
 try{await api('/api/service/restart',{method:'POST',body:JSON.stringify({requestId,mode:$('service-mode').value,expiresInSeconds:Number($('service-expiry').value),release:$('service-release').value.trim()||null})});}
 catch(e){$('service-error').textContent=e.message+' Check durable status before requesting again.';}await refreshService();
};
$('service-cancel').onclick=async()=>{if(!servicePending)return;try{await api('/api/service/restart/cancel',{method:'POST',body:JSON.stringify({actor:servicePending.actor,requestId:servicePending.request.requestId})});await refreshService();}catch(e){$('service-error').textContent=e.message;}};
setInterval(refreshService,1000);

// Refresh observed elapsed activity without reparsing output or changing transcript state.
setInterval(()=>{if(!active)return;for(const tool of tools.values()){const node=nodes.get(tool.id);if(node){const view=toolActivityView(tool,Date.now(),['running','waiting','cancelling'].includes(status));const activity=node.querySelector('.tool-activity');if(activity&&view.running)activity.textContent=view.text;}}},1000);
