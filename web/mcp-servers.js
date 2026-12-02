import {infoTip,labelWithInfo} from './info-tips.js';
// Central MCP configuration. Credential values stay in the service environment.
export function setupMcpServers({$,api,el,getProjects}) {
  const root=$('mcp-server-controls');let servers=[],editing=null;
  const labels={prompt:'Prompt',allow:'Always allow',deny:'Deny'};
  const button=(text,run)=>{const b=el('button','settings-action',text);b.type='button';b.onclick=run;return b;};
  async function persist(next){const result=await api('/api/mcp/servers',{method:'PUT',body:JSON.stringify({servers:next})});servers=result.servers;editing=null;render();}
  function render(discover=false){
    root.replaceChildren(el('legend','','MCP servers · Main host'));
    const intro=el('div','section-info-row');intro.append(el('span','','Central MCP tools'),infoTip('Configure servers once and share their tools with selected projects. Commands and filesystem tools run on the main Agentworks host. Tool permissions default to Prompt.','MCP servers details'));root.append(intro);
    const error=el('div','error-text');error.setAttribute('role','alert');
    for(const server of servers){
      const card=el('div','mcp-server-card');card.append(el('strong','',server.name),el('p','field-note',`${server.type==='http'?server.url:server.command} · ${server.enabled?'Enabled':'Disabled'} · ${server.projectIds.length} project(s) · ${(server.permissionRules||[]).length} permission rule(s)`));
      const actions=el('div','settings-actions');
      actions.append(button('Edit',()=>{editing=server.name;render();}),button('Tools & permissions',()=>{editing=server.name;render(true);}),button(server.enabled?'Disable':'Enable',async()=>{try{await persist(servers.map(s=>s.name===server.name?{...s,enabled:!s.enabled}:s));}catch(e){error.textContent=e.message;}}),button('Remove',async()=>{try{await persist(servers.filter(s=>s.name!==server.name));}catch(e){error.textContent=e.message;}}));
      card.append(actions);root.append(card);
    }
    if(!servers.length)root.append(el('p','field-note','No upstream MCP servers configured.'));
    root.append(error);
    if(editing===null){root.append(button('＋ Add MCP server',()=>{editing='';render();}));return;}
    const saved=servers.find(s=>s.name===editing),form=el('div','mcp-server-editor');
    const field=(label,value='',tag='input')=>{const wrap=el('label','',label),input=el(tag);input.value=value;input.setAttribute('aria-label',label);wrap.append(input);form.append(wrap);return input;};
    const name=field('Server name',saved?.name||'');name.readOnly=!!saved;name.placeholder='e.g. documentation';
    const type=field('Connection','','select');type.append(new Option('HTTP endpoint','http'),new Option('Local command','stdio'));type.value=saved?.type||'http';
    const url=field('MCP endpoint URL',saved?.url||'');url.placeholder='https://example.com/mcp';
    const command=field('Executable path',saved?.command||'');command.placeholder='/absolute/path/to/server';
    const args=field('Arguments · one per line',(saved?.args||[]).join('\n'),'textarea');
    const cwd=field('Working directory · optional',saved?.cwd||'');
    const credLabel=el('label','','Credential mappings · one NAME=SERVICE_VARIABLE per line'),credentials=el('textarea');credLabel.htmlFor='mcp-credentials';credentials.id='mcp-credentials';credentials.value=Object.entries(saved?.headersFromEnv||saved?.envFromEnv||{}).map(([k,v])=>`${k}=${v}`).join('\n');credentials.setAttribute('aria-label','Credential mappings · one NAME=SERVICE_VARIABLE per line');form.append(labelWithInfo(credLabel,'For HTTP, NAME is a header such as Authorization. For commands, NAME is an environment variable. SERVICE_VARIABLE names a variable in the main service environment; enter its name here, not its secret value.','Credential mapping details'),credentials);
    const projects=el('fieldset');projects.append(el('legend','','Projects allowed to use this server'));
    const checks=[];
    for(const project of getProjects().filter(p=>!p.archived)){
      const label=el('label'),check=el('input');check.type='checkbox';check.value=project.id;check.checked=saved?.projectIds?.includes(project.id)||false;label.append(check,document.createTextNode(' '+project.name));projects.append(label);checks.push(check);
    }
    if(!checks.length)projects.append(el('p','field-note','Create a project first to assign tools.'));
    form.append(projects);
    const permissions=el('fieldset','mcp-permissions');permissions.append(el('legend','','Tool permissions'));
    const permInfo=el('div','section-info-row');permInfo.append(el('span','','First matching regex wins'),infoTip('Regexes match routes such as documentation/search. The first matching rule wins; no match means Prompt. Use ^ and $ for exact matches. Prompt uses the existing permission card and session approvals. Always allow applies to all arguments and future matching tools.','Tool permission rules details'));permissions.append(permInfo);
    const rules=(saved?.permissionRules||[]).map(rule=>({...rule})),ruleList=el('div','mcp-rule-list');
    const previewStatus=el('p','field-note'),previewTable=el('div','mcp-preview');previewStatus.setAttribute('role','status');previewStatus.setAttribute('aria-live','polite');
    let toolNames=null,previewVersion=0,previewTimer;
    function draft(){
      const mapping={};for(const line of credentials.value.split('\n').filter(s=>s.trim())){const i=line.indexOf('=');if(i<1)throw Error('Credential mappings must use NAME=SERVICE_VARIABLE.');const key=line.slice(0,i).trim(),value=line.slice(i+1).trim();if(Object.hasOwn(mapping,key))throw Error('Each credential mapping name must be unique.');mapping[key]=value;}
      return {name:name.value.trim(),enabled:saved?.enabled??true,projectIds:checks.filter(c=>c.checked).map(c=>c.value),permissionRules:rules.map(rule=>({...rule})),type:type.value,...(type.value==='http'?{url:url.value.trim(),headersFromEnv:mapping}:{command:command.value.trim(),args:args.value?args.value.split('\n'):[],cwd:cwd.value.trim()||null,envFromEnv:mapping})};
    }
    function schedulePreview(){
      clearTimeout(previewTimer);previewVersion++;previewStatus.textContent='Updating preview…';previewTable.setAttribute('aria-busy','true');
      previewTimer=setTimeout(()=>updatePreview(),300);
    }
    function renderRules(){
      ruleList.replaceChildren();
      if(!rules.length)ruleList.append(el('p','field-note','No rules. Every tool defaults to Prompt.'));
      rules.forEach((rule,index)=>{
        const row=el('div','mcp-permission-rule'),pattern=el('input'),permission=el('select');row.dataset.rule=String(index);
        pattern.value=rule.pattern;pattern.placeholder=`^${name.value||'server'}/(read_|list_)`;pattern.setAttribute('aria-label',`Rule ${index+1} route regex`);pattern.spellcheck=false;
        permission.setAttribute('aria-label',`Rule ${index+1} permission`);for(const [value,label] of Object.entries(labels))permission.append(new Option(label,value));permission.value=rule.permission;
        pattern.oninput=()=>{rule.pattern=pattern.value;schedulePreview();};permission.onchange=()=>{rule.permission=permission.value;schedulePreview();};
        const up=button('↑',()=>{[rules[index-1],rules[index]]=[rules[index],rules[index-1]];renderRules();schedulePreview();});up.disabled=index===0;up.setAttribute('aria-label',`Move rule ${index+1} up`);
        const down=button('↓',()=>{[rules[index],rules[index+1]]=[rules[index+1],rules[index]];renderRules();schedulePreview();});down.disabled=index===rules.length-1;down.setAttribute('aria-label',`Move rule ${index+1} down`);
        const remove=button('Remove rule',()=>{rules.splice(index,1);renderRules();schedulePreview();});remove.setAttribute('aria-label',`Remove rule ${index+1}`);
        row.append(el('span','mcp-rule-number',String(index+1)),pattern,permission,up,down,remove);ruleList.append(row);
      });
    }
    function addRule(pattern=''){
      if(rules.length>=64){previewStatus.textContent='At most 64 permission rules are supported.';return;}
      if(pattern)rules.unshift({pattern,permission:'prompt'});else rules.push({pattern:'',permission:'prompt'});
      renderRules();schedulePreview();
    }
    function renderPreview(tools){
      previewTable.replaceChildren();
      if(!tools.length){previewTable.append(el('p','field-note','This server exposes no tools.'));return;}
      const table=el('table','mcp-permission-table'),head=el('thead'),headRow=el('tr'),body=el('tbody');
      for(const title of ['Tool route','Permission','Source',''])headRow.append(el('th','',title));head.append(headRow);table.append(head,body);
      for(const tool of tools){
        const row=el('tr'),route=el('td'),decision=el('td'),source=el('td'),action=el('td');route.append(el('code','',tool.route));
        decision.dataset.permission=tool.decision.permission;decision.textContent=labels[tool.decision.permission]+(tool.decision.ruleIndex===null?' (default)':'');
        source.textContent=tool.decision.ruleIndex===null?'No matching rule':`Rule ${tool.decision.ruleIndex+1}`;
        const exact=button('Add exact rule',()=>addRule('^'+tool.route.replace(/[.*+?^${}()|[\]\\]/g,'\\$&')+'$'));exact.setAttribute('aria-label',`Add exact rule for ${tool.route}`);action.append(exact);
        row.append(route,decision,source,action);body.append(row);
      }
      previewTable.append(table);
    }
    async function updatePreview(discoverTools=false){
      clearTimeout(previewTimer);const version=++previewVersion;
      previewStatus.textContent=discoverTools?'Discovering tools…':'Checking rules…';previewTable.setAttribute('aria-busy','true');
      try{
        const result=await api('/api/mcp/preview',{method:'POST',body:JSON.stringify({server:draft(),...(discoverTools?{}:{toolNames:toolNames||[]})})});
        if(version!==previewVersion||!root.contains(form))return;
        if(discoverTools)toolNames=result.tools.map(tool=>tool.name);
        if(toolNames!==null){renderPreview(result.tools);previewStatus.textContent=`${result.tools.length} tool(s). Preview uses the current unsaved rules.${result.enabled?'':' Server is disabled; its tools are unavailable to sessions.'}`;}
        else {previewTable.replaceChildren();previewStatus.textContent='Rules are valid. Discover tools to preview their permissions.';}
      }catch(e){if(version===previewVersion&&root.contains(form)){previewTable.replaceChildren();previewStatus.textContent=e.message;}}
      finally{if(version===previewVersion)previewTable.removeAttribute('aria-busy');}
    }
    const ruleActions=el('div','settings-actions');ruleActions.append(button('Add permission rule',()=>addRule()),button('Discover tools',()=>updatePreview(true)));
    permissions.append(ruleList,ruleActions,previewStatus,previewTable);form.append(permissions);renderRules();previewStatus.textContent='Discover tools to see every route and its permission. Discovery connects to the server without calling any tools.';
    function connectionChanged(){toolNames=null;previewVersion++;clearTimeout(previewTimer);previewTable.replaceChildren();previewStatus.textContent='Connection changed. Discover tools again to refresh the route list.';}
    const toggle=()=>{for(const input of [command,args,cwd])input.parentElement.hidden=type.value!=='stdio';url.parentElement.hidden=type.value!=='http';};type.onchange=()=>{toggle();connectionChanged();};toggle();
    for(const input of [name,url,command,args,cwd,credentials])input.addEventListener('input',connectionChanged);
    const actions=el('div','settings-actions'),save=button('Save MCP server',async()=>{
      save.disabled=true;error.textContent='';
      try{const server=draft();await persist([...servers.filter(s=>s.name!==editing),server]);}
      catch(e){error.textContent=e.message;save.disabled=false;}
    });actions.append(save,button('Cancel',()=>{editing=null;render();}));form.append(actions);root.append(form);
    if(discover){permissions.scrollIntoView({block:'start'});updatePreview(true);}
  }
  return {async load(){try{const result=await api('/api/mcp/servers');servers=result.servers;editing=null;render();}catch(e){root.replaceChildren(el('legend','','MCP servers'),el('p','error-text',e.message));}}};
}
