import {setupSessionBadges} from './session-badges.js';
import {infoTip,labelWithInfo} from './info-tips.js';
// All GitHub credentials stay on the main host. This module receives only
// connection identities, Git metadata and normalized resource snapshots.
export function setupGithub({api,getActive}) {
  const $=id=>document.getElementById(id),button=$('session-github'),dialog=$('github-dialog');
  let generation=0,view=null,busy=false,settingsGeneration=0,lastLoad=0;
  const browser=setupSessionBadges({api});
  const node=(tag,text,className)=>{const n=document.createElement(tag);if(text!==undefined)n.textContent=text;if(className)n.className=className;return n;};
  function link(text,url){
    const a=node('a',text);try{const parsed=new URL(url);if(parsed.protocol==='https:'&&!parsed.username&&!parsed.password){a.href=parsed.href;a.target='_blank';a.rel='noopener noreferrer';}}catch{}return a;
  }
  const endpoint=()=>`/api/sessions/${encodeURIComponent(getActive().id)}/github`;
  function statusText(data){
    if(data.status==='ready'){
      const prs=data.snapshot.resources.filter(r=>r.kind==='pullRequest');
      const current=prs.filter(r=>r.headMatches);
      if(current.length===1){const pr=current[0];return `PR #${pr.number} · ${pr.draft?'Draft':pr.state.toLowerCase()}`;}
      return prs.length?`${prs.length} pull request${prs.length===1?'':'s'}`:'GitHub';
    }
    return 'GitHub';
  }
  async function load(refresh=false){
    const active=getActive();if(!active)return;
    const gen=++generation;lastLoad=Date.now();busy=true;button.disabled=true;
    if(dialog.open)$('github-status').textContent='Loading GitHub context…';
    try{
      const data=await browser.read(active.id,refresh);
      if(gen!==generation||getActive()?.id!==active.id)return;
      view=data;button.textContent=statusText(data);button.title=data.message||'GitHub repository, pull requests, issues and checks';
      button.dataset.status=data.status;button.hidden=data.status==='no_origin';button.title=data.message||'GitHub repository, pull requests, issues and checks';
      if(dialog.open)render();
    }catch(error){
      if(gen!==generation)return;
      view={status:'unavailable',message:error.message};button.textContent='GitHub';button.hidden=false;if(dialog.open)render();
    }finally{if(gen===generation){busy=false;button.disabled=false;}}
  }
  function render(){
    const content=$('github-resources'),account=$('github-account'),select=$('github-account-select');
    content.replaceChildren();$('github-linked').replaceChildren();select.replaceChildren();account.hidden=true;
    $('github-status').textContent=(view.message||'')+(view.retryAt?` Retry after ${new Date(view.retryAt).toLocaleTimeString()}.`:'');
    $('github-repository').textContent=view.repository?`${view.repository.host}/${view.repository.owner}/${view.repository.name}`:'';
    $('github-identity').textContent=view.connection?`Account: ${view.connection.login} · credentials on main host`:'';
    $('github-link-controls').hidden=!view.repository||!view.connection;
    $('github-freshness').textContent='';
    for(const candidate of view.accounts||[]){const option=node('option',candidate.login);option.value=candidate.login;select.append(option);}
    if(view.connection)select.value=view.connection.login;
    account.hidden=!(view.accounts?.length);
    for(const attached of view.links||[]){
      const row=node('p',`${attached.kind==='issue'?'Issue':'PR'} #${attached.number} `,'field-note');
      const remove=node('button','Detach','text-button');remove.type='button';remove.onclick=()=>saveLinks(view.links.filter(l=>l!==attached));row.append(remove);$('github-linked').append(row);
    }
    if(view.status!=='ready')return;
    const snapshot=view.snapshot;
    $('github-status').textContent=snapshot.resources.length?'':'No pull requests found for this branch. You can attach an issue or PR by number.';
    $('github-freshness').textContent=`Fetched ${new Date(snapshot.fetchedAt).toLocaleString()} · ${view.branch||'Detached HEAD'} · ${view.commit?.slice(0,10)||'No commit'}${snapshot.complete?'':' · Results are incomplete'}`;
    for(const resource of snapshot.resources){
      const card=node('article',undefined,'github-resource');
      card.append(link(`${resource.kind==='issue'?'Issue':'PR'} #${resource.number}: ${resource.title}`,resource.url));
      const state=[resource.draft?'Draft':resource.state,resource.explicit?'Attached to this session':'From this branch'];
      if(resource.kind==='pullRequest')state.push(resource.headMatches?'Matches checkout commit':'PR head differs from checkout');
      card.append(node('p',state.filter(Boolean).join(' · '),'field-note'));
      if(resource.kind==='pullRequest'){
        const reviewState=resource.reviewSummary?.state||resource.reviewDecision||'UNKNOWN',reviewLabel={APPROVED:'Approved',CHANGES_REQUESTED:'Changes requested',REVIEW_REQUIRED:'Awaiting review',NONE:'Not requested',UNKNOWN:'Unknown'}[reviewState]||'Unknown';
        card.append(node('p',`PR head ${resource.headSha?.slice(0,10)||'unknown'} → ${resource.baseBranch||'unknown'} · Reviews: ${reviewLabel}`,'field-note'));
        const checks=resource.checks;
        card.append(node('p',`Checks for PR head: ${checks.state||'unknown'}${checks.complete?'':' · Details incomplete or unavailable'}`,'field-note'));
        const list=node('ul');
        for(const check of checks.items||[]){const item=node('li');item.append(link(check.name||check.context,check.detailsUrl||check.targetUrl));item.append(document.createTextNode(` · ${check.conclusion||check.status||check.state||'unknown'}`));list.append(item);}
        card.append(list);
      }
      content.append(card);
    }
    if(snapshot.resources.filter(r=>r.kind==='pullRequest'&&!r.explicit).length>1){content.prepend(node('p','Several PRs match this branch. Attach the intended PR explicitly.','field-note'));}
  }
  async function saveLinks(links){
    const active=getActive();if(!active)return;const id=active.id;
    try{await api(endpoint(),{method:'POST',body:JSON.stringify({links})});browser.invalidate(id);if(getActive()?.id===id)await load();}
    catch(error){if(getActive()?.id===id)$('github-status').textContent=error.message;}
  }
  function open(){if(!getActive())return;if(!dialog.open)dialog.showModal();if(view)render();else load();}
  button.onclick=open;
  $('dismiss-github').onclick=()=>dialog.close();
  $('github-refresh').onclick=()=>load(true);
  $('github-account-save').onclick=async()=>{
    const active=getActive();if(!active)return;const id=active.id;
    try{await api(endpoint(),{method:'POST',body:JSON.stringify({login:$('github-account-select').value})});browser.invalidate();if(getActive()?.id===id)await load();}
    catch(error){if(getActive()?.id===id)$('github-status').textContent=error.message;}
  };
  $('github-link-add').onclick=()=>{
    const number=Number($('github-link-number').value),kind=$('github-link-kind').value;
    if(!Number.isSafeInteger(number)||number<1){$('github-status').textContent='Enter an issue or PR number.';return;}
    const repo=view.repository,links=(view.links||[]).filter(l=>l.number!==number||l.kind!==kind);
    links.push({host:repo.host,owner:repo.owner,repo:repo.name,kind,number});saveLinks(links);
  };
  $('github-settings').onclick=()=>{dialog.close();$('nav-settings').click();$('settings-tab-github').click();};
  async function loadSettings(refresh=false){
    const gen=++settingsGeneration,rows=$('github-connections');rows.replaceChildren();$('github-connections-status').textContent='Discovering main-host GitHub accounts…';
    try{
      const data=await api(`/api/github/connections${refresh?'?refresh=true':''}`);if(gen!==settingsGeneration)return;
      $('github-connections-status').textContent=data.message||(data.connections.length?'Connections save immediately.':'No signed-in accounts found. Run gh auth login on the main host, then rediscover.');
      const polling=new Map((data.polling||[]).map(p=>[p.host,p.intervalSeconds]));
      for(const host of new Set(data.connections.map(c=>c.host))){
        const row=node('div',undefined,'github-polling-row'),label=node('label',`${host} · polling interval (minutes)`),input=node('input');input.type='number';input.min='1';input.max='60';input.step='1';input.value=String((polling.get(host)||300)/60);input.setAttribute('aria-label',`Polling minutes for ${host}`);label.append(input);
        const save=node('button','Save interval','settings-action'),note=node('span',undefined,'field-note');save.type='button';save.onclick=async()=>{save.disabled=true;try{await api('/api/github/polling',{method:'PUT',body:JSON.stringify({host,intervalSeconds:Number(input.value)*60})});note.textContent='Saved';browser.invalidate();document.dispatchEvent(new Event('github-polling-changed'));view=null;lastLoad=0;}catch(error){note.textContent=error.message;}finally{save.disabled=false;}};
        row.append(label,save,note);rows.append(row);
      }
      if(data.connections.length){
        const tipRow=node('div',undefined,'section-info-row');tipRow.append(node('span','Shared PR polling'),infoTip('Polling intervals are shared by session PR tracking and this GitHub view. Your PR list refreshes while this app tab is visible, including draft-review warnings in the GitHub navigation item.','GitHub polling details'));rows.append(tipRow);
      }
      for(const connection of data.connections){
        const row=node('div',undefined,'github-connection'),label=node('label',undefined,'workspace-check');
        const input=node('input');input.type='checkbox';input.checked=connection.enabled;
        label.append(input,document.createTextNode(`${connection.host} · ${connection.login}`));
        const state=node('p',`${connection.state} · ${connection.apiBase}`,'field-note');
        input.onchange=async()=>{input.disabled=true;try{await api('/api/github/connections',{method:'POST',body:JSON.stringify({host:connection.host,login:connection.login,enabled:input.checked})});state.textContent=input.checked?'Enabled':'Disabled';browser.invalidate();sessionChanged();}catch(error){input.checked=!input.checked;state.textContent=error.message;}finally{input.disabled=false;}};
        const verify=node('button','Verify identity','settings-action');verify.type='button';verify.onclick=async()=>{verify.disabled=true;try{const result=await api('/api/github/verify',{method:'POST',body:JSON.stringify({host:connection.host,login:connection.login,enabled:true})});state.textContent=result.ok?`Verified ${result.login} on ${result.host}`:result.message;}catch(error){state.textContent=error.message;}finally{verify.disabled=false;}};
        row.append(label,state,verify);rows.append(row);
      }
      octobot.connections=data.connections;octobot.keyForm=null;await loadOctobot(gen);
    }catch(error){if(gen===settingsGeneration)$('github-connections-status').textContent=error.message;}
  }
  // Octobot servers save as a whole list; the server validates and restarts streams.
  // keyForm: the server whose key form is open; refreshes wait so typing is not lost.
  const octobot={connections:[],servers:[],timer:0,keyForm:null,editing:false};
  const serverId=server=>JSON.stringify([server.endpoint.toLowerCase(),server.login.toLowerCase()]);
  const time=ms=>new Date(ms).toLocaleTimeString();
  function octobotStatus(status){
    if(status.state==='connected'){const hints=status.changes?` · ${status.changes} hint${status.changes===1?'':'s'}, last at ${time(status.lastChangeAt)}`:' · no hints yet';const failed=status.hintError?` · last hinted PR could not be fetched: ${status.hintError}`:'';return `Connected since ${time(status.connectedAt)}${hints}${failed}`;}
    if(status.state==='connecting')return 'Connecting…';
    if(status.state==='disconnected'){const fix=status.cause==='config'?'Needs attention: ':'';return `${fix}${status.error||'Disconnected'}${status.retryAt?` · retrying at ${time(status.retryAt)}`:''}`;}
    return status.error||'Disabled';
  }
  async function saveOctobot(servers){
    const data=await api('/api/github/octobot',{method:'PUT',body:JSON.stringify({servers})});renderOctobot(data);return data;
  }
  function renderOctobot(data){
    octobot.editing=false;
    octobot.servers=data.servers.map(row=>row.server);
    const rows=$('octobot-servers');rows.replaceChildren();
    for(const [index,{server,status,keyHeld}] of data.servers.entries()){
      const row=node('div',undefined,'github-connection octobot-server'),label=node('label',undefined,'workspace-check'),input=node('input');input.type='checkbox';input.checked=server.enabled;
      label.append(input,document.createTextNode(`${server.endpoint} · ${server.host} · ${server.login}`));
      const state=node('p',octobotStatus(status),'field-note');state.dataset.state=status.state;
      const agent=server.agentSocket||(data.defaultAgent?`default (${data.defaultAgent})`:'none found');
      const socket=node('p',server.storedKey?`Fallback ssh-agent: ${agent}`:`ssh-agent: ${agent}`,'field-note');
      const keyRow=keyControls(server,keyHeld,data,state);
      const socketRow=node('div',undefined,'github-polling-row octobot-agent'),socketLabel=node('label','ssh-agent socket or directory (optional)'),socketInput=node('input');
      socketInput.value=server.agentSocket||'';socketInput.setAttribute('list','octobot-sockets');socketInput.spellcheck=false;socketInput.autocomplete='off';
      socketInput.setAttribute('aria-label',`ssh-agent socket or directory for ${server.endpoint}`);
      socketInput.placeholder=data.defaultAgent?`Default: ${data.defaultAgent}`:'Automatic discovery';socketLabel.append(socketInput);
      const saveSocket=node('button','Save agent','settings-action');saveSocket.type='button';socketRow.append(socketLabel,saveSocket);
      socketInput.oninput=()=>{octobot.editing=true;};
      const pollRow=node('div',undefined,'github-polling-row'),pollLabel=node('label','Poll every (minutes) while connected'),poll=node('input');poll.type='number';poll.min='5';poll.max='240';poll.step='1';poll.value=String(server.pollMinutes||data.defaultPollMinutes);poll.setAttribute('aria-label',`Polling minutes while connected to ${server.endpoint}`);pollLabel.append(poll);
      poll.oninput=()=>{octobot.editing=true;};
      const savePoll=node('button','Save interval','settings-action');savePoll.type='button';pollRow.append(pollLabel,savePoll);
      const edit=list=>async()=>{input.disabled=remove.disabled=savePoll.disabled=saveSocket.disabled=true;try{await saveOctobot(list);loadOctobot(settingsGeneration);}catch(error){input.checked=server.enabled;state.textContent=error.message;}finally{input.disabled=remove.disabled=savePoll.disabled=saveSocket.disabled=false;}};
      saveSocket.onclick=()=>edit(octobot.servers.map((s,i)=>{if(i!==index)return s;const next={...s};delete next.agentSocket;if(socketInput.value.trim())next.agentSocket=socketInput.value.trim();return next;}))();
      savePoll.onclick=()=>edit(octobot.servers.map((s,i)=>i===index?{...s,pollMinutes:Number(poll.value)}:s))();
      input.onchange=()=>edit(octobot.servers.map((s,i)=>i===index?{...s,enabled:input.checked}:s))();
      const remove=node('button','Remove','settings-action danger');remove.type='button';remove.onclick=edit(octobot.servers.filter((_,i)=>i!==index));
      const actions=node('div',undefined,'octobot-actions');
      // After ssh-add, skip the client's backoff (up to a minute).
      if(server.enabled&&['disconnected','connecting'].includes(status.state)){const again=node('button','Reconnect now','settings-action');again.type='button';again.onclick=async()=>{again.disabled=true;try{renderOctobot(await api('/api/github/octobot/reconnect',{method:'POST',body:JSON.stringify({endpoint:server.endpoint,login:server.login})}));}catch(error){state.textContent=error.message;again.disabled=false;}};actions.append(again);}
      actions.append(remove);row.append(label,state,keyRow,socket,socketRow,pollRow,actions);rows.append(row);
    }
    const select=$('octobot-account'),chosen=select.value;select.replaceChildren();
    for(const c of octobot.connections){const option=node('option',`${c.host} · ${c.login}${c.enabled?'':' (disabled)'}`);option.value=JSON.stringify([c.host,c.login]);select.append(option);}
    if([...select.options].some(o=>o.value===chosen))select.value=chosen;
    $('octobot-add').hidden=!octobot.connections.length;
    $('octobot-sockets').replaceChildren(...(data.agentSockets||[]).map(path=>{const option=node('option');option.value=path;return option;}));
    $('octobot-status').textContent=octobot.connections.length?'':'Add a GitHub connection above first.';
  }
  // The stored key: a status line, and a form to store or replace it. The key text and
  // passphrase go to the server once and are cleared from the page afterwards.
  function keyControls(server,keyHeld,data,state){
    const box=node('div',undefined,'octobot-key'),id=serverId(server);
    const line=node('div',undefined,'octobot-actions');
    line.append(node('span',server.storedKey?`SSH key: stored with secrets · ${server.storedKey}${keyHeld?' · in memory':data.secretsLocked?' · unlock secrets to use it':''}`:'Authentication: store an SSH key with secrets or use an ssh-agent below.','field-note'));
    const open=node('button',server.storedKey?'Replace key':'Store key…','settings-action');open.type='button';open.onclick=()=>{octobot.keyForm=id;renderOctobot(data);};line.append(open);
    if(server.storedKey){const drop=node('button','Remove key','settings-action danger');drop.type='button';drop.onclick=async()=>{drop.disabled=true;try{renderOctobot(await api('/api/github/octobot/key',{method:'DELETE',body:JSON.stringify({endpoint:server.endpoint,login:server.login})}));}catch(error){state.textContent=error.message;drop.disabled=false;}};line.append(drop);}
    box.append(line);
    if(octobot.keyForm!==id)return box;
    const form=node('div',undefined,'octobot-key-form'),slug=id.replace(/[^a-z0-9]+/g,'-');
    const keyLabel=node('label','Private key'),text=node('textarea');text.rows=4;text.spellcheck=false;text.autocomplete='off';text.id=`octobot-key-${slug}`;text.placeholder='-----BEGIN OPENSSH PRIVATE KEY-----';keyLabel.htmlFor=text.id;
    const fileLabel=node('label','Or load it from a file'),file=node('input');file.type='file';file.id=`octobot-key-file-${slug}`;fileLabel.htmlFor=file.id;
    file.onchange=async()=>{const chosen=file.files?.[0];if(chosen&&chosen.size<=64*1024)text.value=await chosen.text();file.value='';};
    const passLabel=node('label','Passphrase, if the key has one'),pass=node('input');pass.type='password';pass.autocomplete='off';pass.id=`octobot-key-pass-${slug}`;passLabel.htmlFor=pass.id;
    const passRow=labelWithInfo(passLabel,'The passphrase is asked for once. The key is then kept encrypted with your secrets, so unlocking secrets protects it instead, and no session can use it. Octobot holds it in protected memory until Agentworks stops or you choose Lock now; the ssh-agent remains a fallback.','SSH key passphrase details');
    const status=node('p',undefined,'field-note octobot-key-status');status.setAttribute('role','status');
    const buttons=node('div',undefined,'octobot-actions'),save=node('button','Save key','primary'),cancel=node('button','Cancel','settings-action');save.type=cancel.type='button';
    const clear=()=>{text.value='';pass.value='';};
    cancel.onclick=()=>{clear();octobot.keyForm=null;renderOctobot(data);loadOctobot(settingsGeneration);};
    save.onclick=async()=>{
      if(!text.value.trim()){status.textContent='Paste the private key or load it from a file.';return;}
      save.disabled=true;status.textContent='Saving…';
      try{const next=await api('/api/github/octobot/key',{method:'POST',body:JSON.stringify({endpoint:server.endpoint,login:server.login,key:text.value,passphrase:pass.value})});clear();octobot.keyForm=null;renderOctobot(next);loadOctobot(settingsGeneration);}
      catch(error){pass.value='';status.textContent=error.message;save.disabled=false;}
    };
    buttons.append(save,cancel);form.append(keyLabel,text,fileLabel,file,passRow,pass,buttons,status);box.append(form);
    return box;
  }
  async function loadOctobot(gen){
    clearTimeout(octobot.timer);
    // Keep unsaved key, agent and interval fields while editing; saves resume refreshes.
    if(octobot.keyForm||octobot.editing)return;
    try{const data=await api('/api/github/octobot');if(gen!==settingsGeneration||octobot.keyForm||octobot.editing)return;renderOctobot(data);}
    catch(error){if(gen===settingsGeneration)$('octobot-status').textContent=error.message;}
    // Follow connect/disconnect while the panel is on screen.
    if(octobot.servers.length)octobot.timer=setTimeout(()=>{if(gen===settingsGeneration&&!$('settings-panel-github').hidden&&!document.hidden)loadOctobot(gen);},5000);
  }
  $('octobot-add-button').onclick=async()=>{
    const add=$('octobot-add-button'),endpoint=$('octobot-endpoint').value.trim();
    if(!endpoint){$('octobot-status').textContent='Enter the octobot address.';return;}
    const [host,login]=JSON.parse($('octobot-account').value||'[]');
    add.disabled=true;$('octobot-status').textContent='Saving…';
    try{
      await saveOctobot([...octobot.servers,{endpoint,host,login,enabled:true}]);$('octobot-endpoint').value='';
      await loadOctobot(settingsGeneration);
      $('octobot-status').textContent='Server added. Choose its SSH key or agent below.';
      const keyButton=$('octobot-servers').lastElementChild?.querySelector('.octobot-key button');keyButton?.scrollIntoView({block:'center'});keyButton?.focus({preventScroll:true});
    }
    catch(error){$('octobot-status').textContent=error.message;}finally{add.disabled=false;}
  };
  $('github-discover').onclick=()=>loadSettings(true);
  $('settings-tab-github').addEventListener('click',()=>loadSettings());
  function sessionChanged(){generation++;view=null;busy=false;button.disabled=false;button.hidden=!getActive();button.textContent='GitHub';if(dialog.open)dialog.close();if(getActive())load();}
  setInterval(()=>{if(getActive()&&!document.hidden&&!busy&&(Date.now()-lastLoad>=(view?.pollIntervalMs||300000)||Date.now()>=(view?.nextPollAt||Infinity)))load();},5000);
  function updateContext(id,data){
    browser.update(id,data);
    if(getActive()?.id!==id)return;
    if((view?.tracking?.observedAt??-1)>(data.tracking?.observedAt??-1))return;
    generation++;view=data;busy=false;button.disabled=false;button.textContent=statusText(data);button.dataset.status=data.status;button.hidden=data.status==='no_origin';button.title=data.message||'GitHub repository, pull requests, issues and checks';
    if(dialog.open)render();
  }
  return {open,sessionChanged,refreshBadges:browser.sync,updateBadges:browser.update,updateContext};
}
