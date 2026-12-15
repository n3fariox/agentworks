// Session diff, shown as the Diff tab of the side panel. show(session) loads it
// for that session; hide() drops any in-flight response.
import {languageForPath} from './display-preferences.js';
import {setupResize} from './resize-handle.js';
export function setupDiff({api,root,enhanceBlocks}) {
  root.innerHTML=`<div class="diff-shell">
    <nav id="diff-file-label" class="diff-sidebar" aria-label="Changed files">
      <div id="diff-sidebar-resize" role="separator" aria-orientation="vertical" aria-label="Resize changed files panel" aria-controls="diff-file-label" tabindex="0" title="Drag to resize · double-click to reset"></div>
      <div class="diff-sidebar-head">
        <h3>Changed files</h3>
        <div class="diff-summary"><p id="diff-status" role="status"></p><p id="diff-stats" class="diff-stats" aria-label="Diff statistics"></p></div>
      </div>
      <div class="diff-file-browser">
        <details id="diff-unstaged-group" open><summary id="diff-unstaged-summary">Unstaged <span class="diff-file-count"></span></summary><div id="diff-files"></div><p id="diff-unstaged-note" class="field-note"></p></details>
        <div id="diff-other" aria-label="Workspace files">
          <details id="diff-other-staged" open hidden><summary>Staged <span class="diff-excluded">excluded</span> <span class="diff-file-count"></span></summary><ul></ul><p class="field-note"></p></details>
          <details id="diff-other-unstaged" hidden><summary>Unstaged <span class="diff-excluded">excluded</span> <span class="diff-file-count"></span></summary><ul></ul><p class="field-note"></p></details>
          <details id="diff-other-untracked" hidden><summary>Untracked <span class="diff-excluded">excluded</span> <span class="diff-file-count"></span></summary><ul></ul><p class="field-note"></p></details>
        </div>
      </div>
    </nav>
    <div class="diff-main">
      <div class="diff-header">
        <form id="diff-form" class="diff-controls"><label>Compare<select id="diff-mode"><option value="unstaged">Current changes</option><option value="branch">Branch against base</option><option value="commit">Specific commit</option></select></label>
        <label id="diff-base-label" hidden>Base revision<select id="diff-base-select"></select></label><label id="diff-base-custom-label" hidden>Custom base revision<input id="diff-base" value="main" maxlength="256" spellcheck="false" autocomplete="off"></label>
        <label id="diff-commit-label" hidden>Commit revision<select id="diff-commit-select"></select></label><label id="diff-commit-custom-label" hidden>Custom commit revision<input id="diff-commit" value="HEAD" maxlength="256" spellcheck="false" autocomplete="off"></label><button id="diff-refresh" type="submit" class="diff-refresh" aria-label="Refresh diff" title="Refresh diff"><svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M13.5 8a5.5 5.5 0 1 1-1.4-3.67"/><path d="M13.5 2.5v3h-3"/></svg></button></form>
        <p id="diff-commit-title" class="field-note" hidden></p>
        <div class="diff-meta-bar"><p id="diff-comparison" class="field-note"></p></div>
      </div>
      <div class="diff-details"><p id="diff-handling" class="field-note"></p><details id="diff-context-details"><summary>Workspace context</summary><p id="diff-context" class="field-note"></p></details></div>
      <div class="diff-patch-area"><p id="diff-patch-note" role="status"></p><pre id="diff-patch" tabindex="0" aria-label="Selected file diff"></pre></div>
    </div>
  </div>`;
  const $=id=>document.getElementById(id);
  setupResize({handle:$('diff-sidebar-resize'),target:root.querySelector('.diff-shell'),panel:$('diff-file-label'),variable:'--diff-sidebar-width',key:'agentworks-diff-sidebar-width',min:180,max:760,initial:270});
  let sessionId=null,generation=0,shown=false,selectedFile=null,workingMode='unstaged';
  const collapsed=new Set();
  function revisionOptions(kind,values){
    const select=$(`diff-${kind}-select`),value=$(`diff-${kind}`).value;
    select.replaceChildren(...values.slice(0,10).map(({revision,title})=>{
      const option=document.createElement('option');option.value=revision;option.textContent=title;return option;
    }));
    const custom=document.createElement('option');custom.value='';custom.textContent='Specify revision…';select.append(custom);
    select.value=values.slice(0,10).some(item=>item.revision===value)?value:'';
  }
  revisionOptions('base',[{revision:'main',title:'main'}]);
  revisionOptions('commit',[{revision:'HEAD',title:'HEAD (latest commit)'}]);
  function statBadge(stat,total=false){
    const wrap=document.createElement('span');wrap.className=total?'diff-stat-totals':'diff-file-stats';
    if(!total&&stat.binary){
      const bin=document.createElement('span');bin.className='diff-stat-bin';bin.textContent='bin';
      wrap.title='Binary file';wrap.setAttribute('aria-label','Binary file');wrap.append(bin);return wrap;
    }
    const added=Number(stat.added)||0,removed=Number(stat.removed)||0;
    wrap.title=`${added} line(s) added, ${removed} line(s) removed`;
    wrap.setAttribute('aria-label',`${added} added, ${removed} removed`);
    if(!total&&added===0&&removed===0){
      const zero=document.createElement('span');zero.className='diff-stat-zero';zero.textContent='0';
      wrap.append(zero);return wrap;
    }
    if(total||added>0){const add=document.createElement('span');add.className='diff-stat-add';add.textContent=`+${added}`;wrap.append(add);}
    if(total||removed>0){const del=document.createElement('span');del.className='diff-stat-del';del.textContent=`-${removed}`;wrap.append(del);}
    return wrap;
  }
  function renderFiles(files,fileStats){
    const tree=new Map();
    for(const file of files){
      const parts=file.split('/');let children=tree;
      parts.forEach((name,index)=>{
        if(!children.has(name))children.set(name,{name,path:parts.slice(0,index+1).join('/'),children:new Map(),file:index===parts.length-1?file:null});
        children=children.get(name).children;
      });
    }
    function branch(children){
      const list=document.createElement('ul');
      for(let node of [...children.values()].sort((a,b)=>Number(!!b.children.size)-Number(!!a.children.size)||a.name.localeCompare(b.name))){
        let name=node.name;
        // Compact directory-only chains without losing the exact file path.
        while(node.children.size===1){
          const child=node.children.values().next().value;
          if(!child.children.size)break;
          name+='/'+child.name;node=child;
        }
        const item=document.createElement('li');
        if(node.children.size){
          const folder=document.createElement('details'),label=document.createElement('summary');
          folder.open=!collapsed.has(node.path);label.textContent=name;label.title=node.path;
          folder.addEventListener('toggle',()=>{if(folder.open)collapsed.delete(node.path);else collapsed.add(node.path);});
          folder.append(label,branch(node.children));item.append(folder);
        }else{
          const button=document.createElement('button');button.type='button';button.textContent=node.name;button.title=node.file;button.dataset.path=node.file;
          button.setAttribute('aria-current',String(node.file===selectedFile&&activeMode()!=='staged'));button.onclick=()=>load(node.file,$('diff-mode').value==='unstaged'?'unstaged':undefined);
          const stat=fileStats&&Object.hasOwn(fileStats,node.file)?fileStats[node.file]:null;
          if(stat){
            item.className='diff-file-row';
            const badge=statBadge(stat,false);badge.onclick=button.onclick;
            item.append(button,badge);
          }else{
            item.append(button);
          }
        }
        list.append(item);
      }
      return list;
    }
    $('diff-files').replaceChildren(branch(tree));
  }
  function clear(resetMetadata){ $('diff-files').replaceChildren();$('diff-stats').replaceChildren();const patch=$('diff-patch'),block=patch.closest('.code-block');if(block)block.replaceWith(patch);patch.textContent='';$('diff-patch-note').textContent='';if(resetMetadata){$('diff-comparison').textContent='';$('diff-commit-title').textContent='';$('diff-commit-title').hidden=true;$('diff-handling').textContent='';for(const kind of ['staged','unstaged','untracked'])$(`diff-other-${kind}`).hidden=true;} }
  function activeMode(){return $('diff-mode').value==='unstaged'?workingMode:$('diff-mode').value;}
  function controls(){
    $('diff-base-label').hidden=$('diff-mode').value!=='branch';
    $('diff-commit-label').hidden=$('diff-mode').value!=='commit';
    $('diff-base-custom-label').hidden=$('diff-mode').value!=='branch'||$('diff-base-select').value!=='';
    $('diff-commit-custom-label').hidden=$('diff-mode').value!=='commit'||$('diff-commit-select').value!=='';
    $('diff-commit-title').hidden=$('diff-mode').value!=='commit'||!$('diff-commit-title').textContent;
  }
  function comparisonLabel(data){
    if(data.mode==='unstaged')return 'Index → current worktree (unstaged only)';
    if(data.mode==='staged')return `${data.rootCommit?'Empty tree (no commits yet)':data.from?`HEAD ${data.from}`:'HEAD'} → index (staged only)`;
    if(data.mode==='combined')return `${data.rootCommit?'Empty tree (no commits yet)':`HEAD ${data.from}`} → current worktree (staged + unstaged)`;
    if(data.mode==='branch')return `Merge base ${data.mergeBase} → HEAD ${data.to} (selected base: ${data.base||'main'} = ${data.resolvedBase})`;
    return `${data.rootCommit?'Empty tree':`First parent ${data.from}`} → commit ${data.to}`;
  }
  function workingStats(data,unstaged){
    const parts=[unstaged.stats||(data.mode==='unstaged'?data.stats:null),data.staged?.stats||(data.mode==='staged'?data.stats:null)]
      .filter(stat=>stat&&typeof stat.added==='number'&&typeof stat.removed==='number');
    if(!parts.length)return null;
    return parts.reduce((sum,stat)=>({added:sum.added+stat.added,removed:sum.removed+stat.removed}),{added:0,removed:0});
  }
  async function load(file,mode){
    if(!sessionId)return;
    if(mode)workingMode=mode;
    const current=++generation;selectedFile=file??null;
    const params=new URLSearchParams({mode:activeMode(),base:$('diff-base').value,commit:$('diff-commit').value});
    if(file!==undefined)params.set('file',file);
    clear(file===undefined);$('diff-status').textContent='Loading diff…';
    try{
      const data=await api(`/api/sessions/${encodeURIComponent(sessionId)}/diff?${params}`);
      if(current!==generation||!shown)return;
      const c=data.context;
      $('diff-context').textContent=`Session directory: ${c.cwd}\nWorktree: ${c.worktreeRoot||'Unavailable'}\nBranch: ${c.branch||c.head||'Unavailable'} · HEAD at context inspection: ${c.commit||'No commit'}`;
      if(data.unavailable){$('diff-status').textContent=c.message||data.unavailable;return;}
      const working=$('diff-mode').value==='unstaged';
      const unstaged=data.unstaged||{files:data.mode==='unstaged'?data.files:[]};
      const count=working?new Set([...unstaged.files,...(data.staged?.files||[])]).size:data.files.length;
      $('diff-status').textContent=count?`${count} changed file(s)`:'No changes in this comparison.';
      const stats=working?(count?workingStats(data,unstaged):null):(data.files.length?data.stats:null);
      if(stats&&typeof stats.added==='number'&&typeof stats.removed==='number'){
        const label=document.createElement('span');label.className='diff-stats-label';label.textContent='Stats';
        $('diff-stats').replaceChildren(label,statBadge(stats,true));
      }
      $('diff-comparison').textContent=comparisonLabel(data);
      revisionOptions('base',(data.bases||[]).map(revision=>({revision,title:revision})));
      revisionOptions('commit',data.commits?.length?data.commits.map((commit,index)=>({revision:index===0?'HEAD':commit.id,title:`${commit.id.slice(0,8)} · ${commit.title}`})):[{revision:'HEAD',title:'HEAD (latest commit)'}]);
      // A full hash selected manually may also be in the recent list.
      if(data.mode==='commit'&&$('diff-commit-select').value===''&&data.commits?.some(commit=>commit.id===data.to)&&$('diff-commit').value===data.to){
        $('diff-commit-select').value=data.commits[0].id===data.to?'HEAD':data.to;
      }
      $('diff-commit-title').textContent=data.commitTitle||'';
      controls();
      $('diff-unstaged-summary').hidden=!working;
      if(!working)$('diff-unstaged-group').open=true;
      $('diff-unstaged-summary').querySelector('.diff-file-count').textContent=String(unstaged.files.length);
      $('diff-unstaged-note').textContent=working?(unstaged.unavailable||(unstaged.files.length?'':'None')):'';
      renderFiles(working?unstaged.files:data.files,working?(unstaged.stats?.files||(data.mode==='unstaged'?data.stats?.files:null)):data.stats?.files);
      $('diff-handling').textContent=working?'Select an unstaged or staged file to inspect its changes. Untracked files are listed separately; their contents are excluded. Renames appear as deletion/addition. Submodule contents are excluded.':data.handling;
      for(const kind of ['staged','unstaged','untracked']){
        const group=$(`diff-other-${kind}`),value=data[kind]||{files:[]};
        group.hidden=kind==='unstaged'&&working;
        group.querySelector('.diff-excluded').hidden=working&&kind!=='untracked';
        group.querySelector('.diff-file-count').textContent=String(value.files.length);
        group.querySelector('ul').replaceChildren(...value.files.map(file=>{
          const item=document.createElement('li');item.title=file;
          if(kind==='untracked'){item.textContent=file;}else{
            const button=document.createElement('button');button.type='button';button.textContent=file;button.dataset.path=file;
            button.setAttribute('aria-current',String(selectedFile===file&&activeMode()===kind));
            button.onclick=()=>{$('diff-mode').value='unstaged';controls();load(file,kind);};
            item.append(button);
            const stat=value.stats?.files?.[file];
            if(stat){item.className='diff-file-row';const badge=statBadge(stat);badge.onclick=button.onclick;item.append(badge);}
          }
          return item;
        }));
        group.querySelector('p').textContent=value.unavailable||(value.files.length?'':'None');
      }
      $('diff-patch-note').textContent=data.patchUnavailable?`${data.patchUnavailable}. Preview unavailable (256 KiB maximum; binary contents are not rendered).`:file!==undefined?(data.patch?'':'No patch remains; files may have changed during inspection. Refresh diff.'):count?'Choose a file to read its patch.':'';
      $('diff-patch').textContent=data.patch||'';
      if(data.patch)enhanceBlocks?.(root.querySelector('.diff-patch-area'),`diff:${sessionId}:${activeMode()}:${file}`,{language:languageForPath(file||''),diff:true});
    }catch(error){if(current===generation&&shown)$('diff-status').textContent=error.message;}
  }
  for(const kind of ['base','commit'])$('diff-'+kind+'-select').addEventListener('change',()=>{
    const value=$('diff-'+kind+'-select').value;
    controls();
    if(value){$('diff-'+kind).value=value;load();}else $('diff-'+kind).focus();
  });
  $('diff-mode').addEventListener('change',()=>{workingMode='unstaged';controls();load();});
  $('diff-form').addEventListener('submit',event=>{event.preventDefault();load();});
  return {
    show(session){
      shown=true;
      // Reopening the same session keeps the selected file; a new session starts fresh.
      if(session.id===sessionId&&selectedFile!==null)return load(selectedFile);
      collapsed.clear();
      if(sessionId!==session.id){
        for(const kind of ['staged','unstaged','untracked'])$(`diff-other-${kind}`).open=kind==='staged';
        $('diff-unstaged-group').open=true;workingMode='unstaged';
        $('diff-base').value='main';$('diff-commit').value='HEAD';
        revisionOptions('base',[{revision:'main',title:'main'}]);
        revisionOptions('commit',[{revision:'HEAD',title:'HEAD (latest commit)'}]);
      }
      sessionId=session.id;$('diff-context').textContent=`Session directory: ${session.cwd}`;controls();load();
    },
    hide(){shown=false;generation++;},
  };
}
