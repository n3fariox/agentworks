// Separate human controls; messages and MCP tools cannot enable this policy.
import {infoTip,labelWithInfo} from './info-tips.js';
export function setupInboxDelivery({api,getActive,toast,uuid}) {
  const dialog=document.getElementById('agents-dialog');
  const heading=document.createElement('legend');heading.textContent='Automatic inbox turns';
  const panel=document.createElement('fieldset');panel.className='settings-section';panel.id='inbox-delivery-controls';
  const helpText='On by default: new peer messages start turns in this session, with no total-turn cap. Set limits below, or disable it. It stays on until you disable it or a stop time or turn limit you chose runs out; it survives service restarts and follows the session to a new project, directory or native context. When the session cannot take a turn (suspended, archived, disconnected, grant off, needing attention), wakes are held and delivered once it can; Stop and archive drop the queued batch. Mail from a sender that can no longer message here is dropped. A turn interrupted by a restart is never repeated: it stays paused in the ledger for you to inspect. Peer text is untrusted context and cannot extend any of this. Wake batches quote the first 256 characters of each message; full messages stay in the inbox.';
  const introRow=document.createElement('div');introRow.className='section-info-row';
  const introLabel=document.createElement('span');introLabel.textContent='Automatic wake turns on peer messages';
  introRow.append(introLabel,infoTip(helpText,'Automatic inbox turns details'));
  const form=document.createElement('form');form.id='inbox-delivery-form';
  const controls=document.createElement('fieldset');controls.disabled=true;form.append(controls);
  const fields={};
  function field(key,label,tip,type,value,min,max,required=true){
    const labelEl=document.createElement('label');labelEl.textContent=label;labelEl.htmlFor='inbox-'+key;
    const input=document.createElement('input');input.type=type;input.value=value;input.id='inbox-'+key;if(min)input.min=min;if(max)input.max=max;input.required=required;fields[key]=input;
    controls.append(labelWithInfo(labelEl,tip,`${label} details`),input);return input;
  }
  field('maxTurns','Max turns','Maximum total automatic turns (submission attempts, 1–20).','number','1','1','20');
  const unlimited=document.createElement('label');unlimited.className='workspace-check';
  const unlimitedBox=document.createElement('input');unlimitedBox.type='checkbox';unlimitedBox.id='inbox-unlimitedTurns';
  unlimited.append(unlimitedBox,document.createTextNode('Unlimited turns'));
  const unlimitedRow=labelWithInfo(unlimited,'No total-turn cap — keep waking on new messages while authorized.','Unlimited turns details');unlimitedRow.classList.add('workspace-check-row');
  controls.append(unlimitedRow);
  field('deadline','Stop time','Optional cutoff within 24 hours. Leave blank for standing authorization.','datetime-local','','','',false);
  field('cooldownSeconds','Cooldown (seconds)','Minimum debounce delay between wake turns (5–3600 seconds).','number','30','5','3600');
  field('maxBatch','Messages per turn','Maximum queued messages included in each wake turn (1–10).','number','5','1','10');
  const enable=document.createElement('button');enable.type='submit';enable.textContent='Authorize auto-turns';enable.className='primary';
  const cancel=document.createElement('button');cancel.type='button';cancel.textContent='Disable auto-turns';cancel.className='settings-action';
  const status=document.createElement('p');status.id='inbox-delivery-status';status.setAttribute('role','status');status.className='field-note';
  const actions=document.createElement('div');actions.className='dialog-footer';actions.append(cancel,enable);
  const error=document.createElement('p');error.id='inbox-delivery-error';error.className='error-text';error.setAttribute('role','alert');
  controls.append(actions);form.append(error);panel.append(heading,introRow,status,form);
  (document.getElementById('agents-delivery-slot')||document.getElementById('agent-access-form')).append(panel);
  unlimitedBox.addEventListener('change',()=>{fields.maxTurns.disabled=unlimitedBox.checked;});
  let timer,busy=false,pendingRequest=null,dirty=false,loaded=false,epoch=0;
  const current=(id,version)=>dialog.open&&getActive()?.id===id&&epoch===version;
  function fill(p){
    fields.maxTurns.value=p.maxTurns??1;
    unlimitedBox.checked=p.maxTurns==null;
    fields.maxTurns.disabled=unlimitedBox.checked;
    fields.cooldownSeconds.value=p.cooldownSeconds||30;
    fields.maxBatch.value=p.maxBatch||5;
    const local=p.deadline?new Date(p.deadline):null;
    fields.deadline.value=local?new Date(local.getTime()-local.getTimezoneOffset()*60000).toISOString().slice(0,16):'';
  }
  function render(data){
    const p=data.policy;
    const turns=p.maxTurns==null?`${p.attempts} turns, unlimited`:`${p.attempts}/${p.maxTurns} turns`;
    const until=p.enabled?(p.deadline?` · stops ${new Date(p.deadline).toLocaleString()}`:' · standing')+(data.held?` · held: ${data.held}`:''):'';
    status.textContent=`${p.enabled?'Enabled':'Off'} · ${turns}${until} · ${data.pending} pending`;
    const paused=data.deliveries.filter(d=>d.state==='paused').length;
    if(paused)status.textContent+=` · ${paused} paused for inspection`;
  }
  form.addEventListener('input',()=>{dirty=true;});
  async function refresh(){
    const id=getActive()?.id,version=epoch;
    if(!id||!dialog.open||busy)return;
    try{
      const data=await api(`/api/sessions/${id}/inbox-delivery`);
      if(!current(id,version)||busy)return;
      render(data);
      if(!dirty)fill(data.policy);
      loaded=true;controls.disabled=false;
    }catch(e){if(current(id,version))status.textContent='Cannot load inbox settings: '+e.message;}
  }
  async function save(enabled){
    const id=getActive()?.id;
    if(busy||!id||!loaded)return;
    // Invalidate status reads started before this mutation.
    const version=++epoch;
    busy=true;controls.disabled=true;error.textContent='';
    try{
      const body={enabled};
      if(enabled){
        const uncapped=unlimitedBox.checked;
        Object.assign(body,{unlimitedTurns:uncapped,cooldownSeconds:Number(fields.cooldownSeconds.value),maxBatch:Number(fields.maxBatch.value)});
        if(!uncapped)body.maxTurns=Number(fields.maxTurns.value);
        const stop=fields.deadline.value;
        body.deadline=stop?new Date(stop).getTime():null;
      }
      const binding=JSON.stringify({id,...body});
      if(pendingRequest?.binding!==binding)pendingRequest={binding,requestId:uuid()};
      body.requestId=pendingRequest.requestId;
      const data=await api(`/api/sessions/${id}/inbox-delivery`,{method:'PUT',body:JSON.stringify(body)});
      pendingRequest=null;
      if(current(id,version)){dirty=false;fill(data.policy);render(data);}
      toast(enabled?'Inbox turns authorized.':'Inbox turns disabled.','success');
    }catch(e){
      if(current(id,version))error.textContent='Inbox settings were not saved: '+e.message;
      toast(e.message);
    }finally{
      busy=false;
      if(current(id,version))controls.disabled=!loaded;
      await refresh();
    }
  }
  form.addEventListener('submit',e=>{e.preventDefault();save(true);});cancel.addEventListener('click',()=>save(false));
  new MutationObserver(()=>{
    epoch++;clearInterval(timer);timer=null;
    if(dialog.open){dirty=false;loaded=false;controls.disabled=true;error.textContent='';status.textContent='Loading inbox settings…';refresh();timer=setInterval(refresh,2000);}
  }).observe(dialog,{attributes:true,attributeFilter:['open']});
}
