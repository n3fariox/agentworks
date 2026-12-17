// Human-only workspace controls. Discovery never starts a harness.
export function setupWorktreeControls({$,api,onChange}) {
  const defaults={defaultMode:'directory',requireWorktree:false};
  const names={directory:'Use project directory',newWorktree:'Create new worktree',existingWorktree:'Use existing worktree'};
  let hostId='local',prefill=null,pairLocked=false;
  let policy={...defaults},policyGeneration=0,listGeneration=0,ready=true,loading=false,policyLoad=Promise.resolve();
  function render(){
    const mode=$('workspace-mode').value;
    document.querySelector('label[for=directory]').textContent=mode==='directory'?'Working directory':'Source directory';
    $('workspace-new-fields').hidden=mode!=='newWorktree';
    $('workspace-existing-fields').hidden=mode!=='existingWorktree';
    $('workspace-mode').querySelector('[value="directory"]').disabled=policy.requireWorktree&&!pairLocked;
    $('workspace-mode').disabled=!ready||pairLocked;
    onChange();
  }
  function clearList(){
    listGeneration++;loading=false;$('discover-worktrees').disabled=false;
    $('existing-worktree').replaceChildren(new Option('Discover and select a linked worktree',''));
    $('worktree-discovery-note').textContent='Main, locked and prunable worktrees cannot be selected.';
  }
  // `preferred` lets a caller suggest a mode (forking suggests its own worktree).
  // Project policy still wins: a required worktree is never downgraded to a directory.
  async function loadPolicy(preferred){
    preferred=preferred||(prefill?'newWorktree':null);
    const gen=++policyGeneration,id=$('create-project').value;
    ready=false;policy={...defaults};$('workspace-mode').value='directory';
    $('worktree-branch').value=prefill?.branch||'';$('worktree-base').value=prefill?.baseRef||'';clearList();
    $('workspace-policy-note').textContent=id?'Loading project workspace policy…':'Default: Use project directory';render();
    try{
      const result=id?await api(`/api/projects/${encodeURIComponent(id)}/workspace-policy`):defaults;
      if(gen!==policyGeneration)return;
      policy=result;ready=true;
      $('workspace-mode').value=pairLocked?'directory':preferred&&names[preferred]&&!(policy.requireWorktree&&preferred==='directory')?preferred:policy.defaultMode;
      $('workspace-policy-note').textContent=pairLocked?'Pair sessions share the parent session’s directory.':`Project default: ${names[policy.defaultMode]}${policy.requireWorktree?' · Isolated worktree required':''}`;render();
    }catch(error){if(gen===policyGeneration){$('workspace-policy-note').textContent=`Cannot load workspace policy: ${error.message}`;render();}}
  }
  function projectChanged(preferred=null){policyLoad=loadPolicy(preferred);return policyLoad;}
  $('workspace-mode').onchange=render;
  $('directory').addEventListener('input',()=>{clearList();render();});
  $('existing-worktree').onchange=render;
  $('discover-worktrees').onclick=async()=>{
    clearList();const gen=listGeneration,cwd=$('directory').value;
    loading=true;$('discover-worktrees').disabled=true;$('worktree-discovery-note').textContent='Discovering worktrees…';render();
    try{
      const result=await api('/api/worktrees/list',{method:'POST',body:JSON.stringify({cwd,...(hostId!=='local'?{hostId}:{})})});
      if(gen!==listGeneration)return;
      for(const tree of result.worktrees){
        const reason=tree.isMain?'main checkout':tree.prunable?'prunable':tree.locked?'locked':'';
        const option=new Option(`${tree.branch||'Detached HEAD'} · ${tree.path}${reason?' · '+reason:''}`,tree.path);
        option.disabled=!!reason;$('existing-worktree').append(option);
      }
      $('worktree-discovery-note').textContent=result.worktrees.length?'Select an eligible linked worktree.':'No worktrees found inside allowed roots.';
    }catch(error){if(gen===listGeneration)$('worktree-discovery-note').textContent=error.message;}
    finally{if(gen===listGeneration){loading=false;$('discover-worktrees').disabled=false;render();}}
  };
  return {
    projectChanged,
    setPairLocked(value){pairLocked=!!value;render();},
    setPrefill(value){prefill=value;},
    setHost(value){
      hostId=value||'local';
      clearList();render();
    },
    // Resolves once the current project policy has settled, so a caller that fills
    // in fields afterwards cannot race the mode it suggested.
    settled:()=>policyLoad,
    blocked:()=>!ready||loading||($('workspace-mode').value==='existingWorktree'&&!$('existing-worktree').value),
    submission(){
      if(this.blocked())throw new Error('Load the project policy and select an eligible workspace first.');
      const mode=$('workspace-mode').value,workspace={mode};let cwd=$('directory').value;
      if(mode==='newWorktree'){
        if($('worktree-branch').value.trim())workspace.branch=$('worktree-branch').value.trim();
        if($('worktree-base').value.trim())workspace.baseRef=$('worktree-base').value.trim();
        if(prefill?.pullRequest&&workspace.baseRef===prefill.pullRequest.headSha)workspace.pullRequest=prefill.pullRequest;
      }
      if(mode==='existingWorktree')cwd=$('existing-worktree').value;
      return {cwd,workspace};
    },
  };
}

export function setupPolicyEditor({$,api}) {
  let generation=0,ready=true;
  function enforce(){
    $('project-default-mode').querySelector('[value="directory"]').disabled=$('project-require-worktree').checked;
    if($('project-require-worktree').checked&&$('project-default-mode').value==='directory')$('project-default-mode').value='newWorktree';
  }
  $('project-require-worktree').onchange=enforce;
  return {
    async open(id){
      const gen=++generation;ready=!id;
      $('project-default-mode').value='directory';$('project-require-worktree').checked=false;enforce();
      $('save-project').disabled=!!id;$('project-default-mode').disabled=!!id;$('project-require-worktree').disabled=!!id;
      if(!id)return;
      try{
        const policy=await api(`/api/projects/${encodeURIComponent(id)}/workspace-policy`);
        if(gen!==generation)return;
        $('project-default-mode').value=policy.defaultMode;$('project-require-worktree').checked=policy.requireWorktree;ready=true;enforce();
      }catch(error){if(gen===generation)$('project-error').textContent=`Cannot load workspace policy: ${error.message}. Close and reopen to retry.`;}
      finally{if(gen===generation){$('save-project').disabled=!ready;$('project-default-mode').disabled=!ready;$('project-require-worktree').disabled=!ready;}}
    },
    value(){if(!ready)throw new Error('Workspace policy has not loaded.');return {defaultMode:$('project-default-mode').value,requireWorktree:$('project-require-worktree').checked};},
  };
}

// Global Git defaults in Settings; per-repository .agentworks/config.toml has its own modal.
export function setupGitSettings({$}) {
  return {
    populate(settings){
      $('git-copy').value=settings?.copy||'plain';
      $('git-share').value=(settings?.share||[]).join('\n');
      $('git-run-hooks').checked=!!settings?.runHooks;
      $('git-local-submodules').checked=settings?.localSubmodules!==false;
    },
    value(){
      return {
        copy:$('git-copy').value,
        share:$('git-share').value.split('\n').map(s=>s.trim()).filter(Boolean),
        runHooks:$('git-run-hooks').checked,
        localSubmodules:$('git-local-submodules').checked,
      };
    },
  };
}

function repoBasename(path) {
  return (path||'').split(/[\\/]/).filter(Boolean).pop()||'Repository';
}

function renderEffectiveItem(label, value, source, inherited) {
  const item=document.createElement('div');item.className='repo-effective-item';
  const small=document.createElement('small');small.textContent=label;
  const strong=document.createElement('strong');strong.textContent=value+' ';
  const tag=document.createElement('span');tag.className=inherited?'repo-source-tag inherited':'repo-source-tag';tag.textContent=source;
  strong.append(tag);item.append(small,strong);
  return item;
}

export function setupRepoConfig({$,api}) {
  const dialog=$('repo-config-dialog');
  let loaded=null,generation=0;
  function renderEffective(result){
    const eff=result.effective||{},wt=result.git?.worktrees||{},hooks=result.git?.hooks||{};
    const enterCount=(hooks.enter||[]).length,exitCount=(hooks.exit||[]).length;
    const hookCount=enterCount||exitCount?`${enterCount} enter, ${exitCount} exit`:'None configured';
    const hookSource=enterCount||exitCount?(eff.runHooks?'this file (enabled globally)':'this file (disabled globally)'):'this file';
    $('repo-config-effective').replaceChildren(
      renderEffectiveItem('New worktree contents',eff.copy||'plain',wt.copy?'this file':'global default',!wt.copy),
      renderEffectiveItem('Shared build directories',(eff.share||[]).join(', ')||'none',Array.isArray(wt.share)?'this file':'global default',!Array.isArray(wt.share)),
      renderEffectiveItem('Local submodules',eff.localSubmodules===false?'Clone from remotes':'From main checkout',wt.local_submodules!=null?'this file':'global default',wt.local_submodules==null),
      renderEffectiveItem('Worktree hooks',hookCount,hookSource,!(enterCount||exitCount)),
    );
  }
  function close(){generation++;loaded=null;if(dialog.open)dialog.close();}
  $('dismiss-repo-config').onclick=close;
  $('cancel-repo-config').onclick=close;
  dialog.addEventListener('close',()=>{generation++;loaded=null;});
  $('repo-config-form').onsubmit=async event=>{
    event.preventDefault();
    if(!loaded)return;
    const selected=loaded,current=generation,text=$('repo-config-text').value;
    $('save-repo-config').disabled=true;$('repo-config-error').textContent='';$('repo-config-status').textContent='Saving repository configuration…';
    try{
      const result=await api('/api/git/config',{method:'POST',body:JSON.stringify({hostId:selected.hostId,cwd:selected.cwd,text,fingerprint:selected.fingerprint})});
      if(current!==generation||!dialog.open)return;
      loaded={...result,hostId:selected.hostId,cwd:selected.cwd};
      renderEffective(result);
      $('repo-config-path').textContent=result.path;
      $('repo-config-status').textContent=`Saved ${result.path}. Applies to newly created session worktrees.`;
    }catch(error){
      if(current===generation&&dialog.open)$('repo-config-error').textContent=error.message;
    }finally{
      if(current===generation)$('save-repo-config').disabled=false;
    }
  };
  return {
    async open({cwd,hostId='local',hostName='Local',repoName=''}){
      const current=++generation;loaded=null;
      $('repo-config-host').textContent=hostName||'Local';
      $('repo-config-name').textContent=repoName||repoBasename(cwd);
      $('repo-config-path').textContent='Loading…';
      $('repo-config-effective').replaceChildren();
      $('repo-config-text').value='';
      $('repo-config-editor').hidden=true;
      $('repo-config-status').textContent='';
      $('repo-config-error').textContent='';
      $('save-repo-config').disabled=true;
      if(!dialog.open)dialog.showModal();
      try{
        const result=await api('/api/git/config',{method:'POST',body:JSON.stringify({hostId,cwd})});
        if(current!==generation||!dialog.open)return;
        loaded={...result,hostId,cwd};
        $('repo-config-name').textContent=repoName||repoBasename(result.repository);
        $('repo-config-path').textContent=result.path;
        $('repo-config-text').value=result.text||'version = 1\n\n[git.worktrees]\ncopy = "prefer-cow"\n';
        $('repo-config-editor').hidden=false;
        renderEffective(result);
        $('repo-config-status').textContent=result.text?'':'No .agentworks/config.toml exists yet. Saving creates it in the main checkout.';
        $('save-repo-config').disabled=false;
      }catch(error){
        if(current===generation&&dialog.open){
          $('repo-config-path').textContent=cwd;
          $('repo-config-error').textContent=error.message;
        }
      }
    },
  };
}
