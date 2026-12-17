// L-05 activity indicator and explicit queued inputs. Queue state is server-owned;
// this module only renders it and sends deliberate enqueue/edit/remove/resume actions.
const STATE_LABELS={queued:'Queued',sending:'Sending',sent:'Sent',paused:'Paused',error:'Needs inspection'};
export const BUSY=['running','waiting','cancelling'];
export const STARTING=['starting','resuming'];

// Pure activity label for tests: status plus whether a tool call is in progress.
export function activityLabel(status,toolActive){
  if(status==='cancelling')return'Cancelling';
  if(status==='waiting')return'Waiting for approval';
  if(status==='running')return toolActive?'Running tool':'Model working';
  return'';
}
export function formatElapsed(ms){
  const s=Math.max(0,Math.floor(ms/1000));const m=Math.floor(s/60);
  return m?`${m}m ${String(s%60).padStart(2,'0')}s`:`${s}s`;
}

export function setupInputQueue({$,api,uuid,getActive,getStatus,toolActive}){
  const indicator=$('activity-indicator'),list=$('input-queue');
  let queue={items:[],paused:null},editing=null;
  // Elapsed timing: `exact` only when this page saw the turn start live. After replay or
  // reconnect the start is unknown, so we show time observed since reconnect, labelled so.
  let since=null,exact=false,lastStatus=null,timer=null;
  const sid=()=>getActive()?.id;
  const path=(suffix='')=>`/api/sessions/${encodeURIComponent(sid())}/queue${suffix}`;

  function observe(status,{live}){
    const busy=BUSY.includes(status),wasBusy=BUSY.includes(lastStatus);
    if(busy&&!wasBusy){since=Date.now();exact=!!live&&status==='running';}
    if(!busy){since=null;exact=false;}
    lastStatus=status;renderActivity();
  }
  function reset(){since=null;exact=false;lastStatus=null;queue={items:[],paused:null};editing=null;renderActivity();render();}
  function renderActivity(){
    const status=getStatus(),label=activityLabel(status,toolActive());
    indicator.hidden=!label;
    if(!label){clearInterval(timer);timer=null;return;}
    if(since===null){since=Date.now();exact=false;}
    const elapsed=formatElapsed(Date.now()-since);
    indicator.dataset.kind=status==='running'&&toolActive()?'tool':status;
    indicator.querySelector('[data-label]').textContent=label;
    indicator.querySelector('[data-elapsed]').textContent=exact?elapsed:`${elapsed} since reconnect`;
    indicator.querySelector('[data-elapsed]').title=exact?'Elapsed since this turn started':'Turn start time unknown after replay; showing time observed since reconnect';
    if(!timer)timer=setInterval(renderActivity,1000);
  }

  function set(next){queue=next&&Array.isArray(next.items)?next:{items:[],paused:null};render();}
  // Apply a delayed response only if the same session is still active.
  async function call(suffix,options){
    const id=sid(),r=await api(path(suffix),options);if(id===sid())set(r.queue);return r;
  }
  // The caller owns the stable per-session request identity; retries reuse it.
  async function enqueue(id,{text,requestId}){
    const r=await api(`/api/sessions/${encodeURIComponent(id)}/queue`,{method:'POST',body:JSON.stringify({text,requestId})});
    if(id===sid())set(r.queue);return r;
  }
  let lastSig=null;
  function render(){
    // Re-render only on change so an in-progress edit is not replaced by unrelated events.
    const sig=JSON.stringify([queue,editing,getStatus()==='idle']);if(sig===lastSig)return;lastSig=sig;
    list.replaceChildren();
    const items=queue.items||[];
    const pending=items.filter(item=>item.state!=='sent'),sent=items.filter(item=>item.state==='sent');
    // Sent history and a paused-but-empty queue have no actionable queued input.
    // Keep the whole panel out of the layout until there is something pending.
    list.hidden=pending.length===0;
    if(!pending.length)return;
    const head=document.createElement('div');head.className='queue-head';
    const title=document.createElement('span');title.textContent=`Queued inputs (${pending.length})`;head.append(title);
    if(queue.paused){
      const note=document.createElement('span');note.className='queue-paused';note.setAttribute('role','status');note.textContent=queue.paused;
      const resume=document.createElement('button');resume.type='button';resume.className='settings-action';resume.dataset.queueResume='';
      resume.textContent=getStatus()==='idle'&&pending.some(item=>['queued','paused'].includes(item.state))?'Resume & send next':'Resume queue';
      resume.onclick=()=>call('/resume',{method:'POST'}).catch(e=>note.textContent=e.message);
      head.append(note,resume);
    }else if(getStatus()==='idle'&&items.some(i=>i.state==='queued')){
      const send=document.createElement('button');send.type='button';send.className='settings-action';send.dataset.queueResume='';send.textContent='Send next now';
      send.onclick=()=>call('/resume',{method:'POST'}).catch(()=>{});head.append(send);
    }
    const ol=document.createElement('ol');
    for(const item of pending){
      const li=document.createElement('li');li.className='queue-item';li.dataset.state=item.state;li.dataset.id=item.id;
      const badge=document.createElement('span');badge.className='queue-state';badge.textContent=STATE_LABELS[item.state]||item.state;
      li.append(badge);
      const editable=['queued','paused','error'].includes(item.state);
      if(editing===item.id&&editable){
        const area=document.createElement('textarea');area.value=item.text;area.maxLength=32768;area.setAttribute('aria-label','Edit queued input');area.rows=2;
        const save=document.createElement('button');save.type='button';save.className='settings-action';save.textContent='Save';
        const cancel=document.createElement('button');cancel.type='button';cancel.className='settings-action';cancel.textContent='Cancel';
        const err=document.createElement('span');err.className='error-text';err.setAttribute('role','alert');
        save.onclick=()=>call(`/${encodeURIComponent(item.id)}`,{method:'PATCH',body:JSON.stringify({text:area.value,revision:item.revision})}).then(()=>{editing=null;render();}).catch(e=>err.textContent=e.message);
        cancel.onclick=()=>{editing=null;render();};
        area.onkeydown=e=>{if(e.key==='Escape'){e.preventDefault();cancel.click();}else if(e.key==='Enter'&&(e.ctrlKey||e.metaKey)){e.preventDefault();save.click();}};
        li.append(area,save,cancel,err);ol.append(li);queueMicrotask(()=>area.focus());continue;
      }
      const text=document.createElement('span');text.className='queue-text';text.textContent=item.text;li.append(text);
      if(item.note){const note=document.createElement('span');note.className='queue-note';note.textContent=item.note;li.append(note);}
      if(editable){
        const edit=document.createElement('button');edit.type='button';edit.className='settings-action';edit.textContent=item.state==='error'?'Edit to re-queue':'Edit';
        edit.setAttribute('aria-label',`Edit queued input ${item.id}`);edit.onclick=()=>{editing=item.id;render();};
        const remove=document.createElement('button');remove.type='button';remove.className='settings-action danger';remove.textContent='Remove';
        remove.setAttribute('aria-label',`Remove queued input ${item.id}`);remove.onclick=()=>call(`/${encodeURIComponent(item.id)}`,{method:'DELETE'}).catch(()=>{});
        li.append(edit,remove);
      }
      ol.append(li);
    }
    list.append(head);
    if(pending.length)list.append(ol);
    if(sent.length){
      const history=document.createElement('details');history.className='queue-history';
      const summary=document.createElement('summary');summary.textContent=`Recently sent (${sent.length})`;history.append(summary);
      const sentList=document.createElement('ol');
      for(const item of sent){
        const li=document.createElement('li');li.className='queue-item';li.dataset.state='sent';li.dataset.id=item.id;
        const badge=document.createElement('span');badge.className='queue-state';badge.textContent=STATE_LABELS[item.state];
        const text=document.createElement('span');text.className='queue-text';text.textContent=item.text;
        li.append(badge,text);if(item.note){const note=document.createElement('span');note.className='queue-note';note.textContent=item.note;li.append(note);}sentList.append(li);
      }
      history.append(sentList);list.append(history);
    }
  }
  return {set,enqueue,observe,reset,render,renderActivity,hasPending:()=>(queue.items||[]).some(i=>['queued','paused','sending','error'].includes(i.state))};
}

// Recovery copies a stopped prompt; it never removes recorded/provider history.
// Exact editor text is kept separately from expanded mentions/wire payloads.
const PROGRESS_UPDATES=new Set(['agent_message','agent_message_chunk','agent_thought','agent_thought_chunk','tool_call','tool_call_update','tool_call_content_chunk','plan','plan_update','compaction_update','compaction_summary_chunk']);
export function setupPromptRecovery({area,storage,getSession,onChange}){
  const read=key=>{try{return JSON.parse(storage.getItem(key))||{};}catch{return {};}};
  const submissions=read('agentworks-submitted-drafts'),handled=read('agentworks-recovered-stops'),pending=read('agentworks-stop-recovery');
  const save=()=>{storage.setItem('agentworks-submitted-drafts',JSON.stringify(submissions));storage.setItem('agentworks-recovered-stops',JSON.stringify(handled));storage.setItem('agentworks-stop-recovery',JSON.stringify(pending));};
  const turns=new Map();
  let hadDraft=!!area.value;
  const panel=document.createElement('div');panel.className='notice-card';panel.setAttribute('role','status');area.closest('form').before(panel);
  function recoveryNote(item){
    if(item.outcome==='error')return 'Cancellation ended with an error. Inspect the retained history before retrying.';
    if(item.outcome==='cancelled'){
      if(item.text===null)return 'Cancelled. Stopped before output arrived. History is retained; edit the prompt below and send to start a new turn.';
      if(item.started)return 'Cancelled. The agent already started this turn, so your prompt and history are retained. Type a follow-up below, or load the previous prompt.';
      return 'Cancelled. History and tool effects are retained. Your previous prompt is available to edit.';
    }
    if(item.finished)return item.text===null?'The turn completed while Stop was being handled. Its prompt is in the composer; History was retained and sending starts a new turn.':'The turn completed while Stop was being handled. History was retained; type a follow-up below or load the previous prompt.';
    if(item.text===null)return 'Stop requested before output arrived. Cancellation may finish after more output arrives. History is retained; edit the prompt below and send to start a new turn.';
    if(item.started)return 'Stop requested. The agent already started this turn; cancellation may finish after more output arrives. History and tool effects are retained — type a follow-up below, or load the previous prompt.';
    return 'Stop requested. Cancellation may finish after more output arrives. History and tool effects are retained; your previous prompt is available to edit.';
  }
  function render(){
    hadDraft=!!area.value;
    panel.replaceChildren();const items=pending[getSession()]||[];panel.hidden=!items.length;
    for(const item of items){
      const row=document.createElement('div'),note=document.createElement('p'),actions=document.createElement('div');
      actions.className='notice-actions';
      note.textContent=recoveryNote(item);row.append(note,actions);
      // Attachments are consumed by the stopped turn and never resent automatically.
      if(item.attachments)note.textContent+=` ${item.attachments} attachment${item.attachments>1?'s were':' was'} sent with it; attach again to resend.`;
      if(item.text!==null){
        const button=document.createElement('button');button.type='button';button.className='settings-action';
        button.textContent=area.value?'Edit recovered prompt (keep current draft)':'Load previous prompt';
        button.onclick=()=>{const previous=area.value;area.value=item.text;item.text=previous||null;item.swappedDraft=!!previous;save();onChange();area.focus();render();};actions.append(button);
      }
      const dismiss=document.createElement('button');dismiss.type='button';dismiss.className='settings-action';dismiss.textContent='Dismiss';
      dismiss.onclick=()=>{if(item.text!==null&&item.swappedDraft&&!confirm('Dismiss the held draft? Your current draft stays in the composer.'))return;pending[getSession()]=items.filter(i=>i!==item);save();render();};actions.append(dismiss);panel.append(row);
    }
  }
  area.addEventListener('input',()=>{const hasDraft=!!area.value;if(hasDraft===hadDraft)return;hadDraft=hasDraft;if((pending[getSession()]||[]).length)render();});
  return {
    render,
    submitted(sid,submission,draft){submissions[sid+':'+submission.requestId]={draft};save();},
    recovered(sid,requestId){return !!handled[sid+':'+requestId];},
    consume(sid,event){
      if(event.kind==='user'){
        const previous=turns.get(sid);
        if(previous&&event.seq>previous.seq)delete submissions[sid+':'+previous.requestId];
        turns.set(sid,{seq:event.seq,requestId:event.data.requestId,started:false});
        pending[sid]=(pending[sid]||[]).filter(item=>!(event.seq>item.userSeq&&item.text===null));save();render();
      }
      if(event.kind==='approval'||event.kind==='tool_progress'||(event.kind==='acp'&&PROGRESS_UPDATES.has(event.data?.sessionUpdate))){
        const turn=turns.get(sid);if(turn)turn.started=true;
      }
      if(['turn_end','error','interrupted'].includes(event.kind)){
        const turn=turns.get(sid);if(turn){
          turn.started=true;
          turn.outcome=event.kind==='turn_end'?event.data.stopReason:'error';
          for(const item of pending[sid]||[])if(item.userSeq===turn.seq){item.outcome=turn.outcome;item.finished=true;}
          save();render();
        }
      }
      if(event.kind!=='stop_requested')return;
      const d=event.data,key=sid+':'+(d.requestId||d.userSeq);
      if(handled[key])return;
      handled[key]=true;
      const sent=submissions[sid+':'+d.requestId],text=sent?sent.draft:d.text;
      if(typeof text!=='string'){save();return;}
      const turn=turns.get(sid);
      const outcome=turn?.seq===d.userSeq?turn.outcome:null;
      const started=!!d.alreadyFinished||(turn?.seq===d.userSeq&&(turn.started||!!turn.outcome));
      const item={text,userSeq:d.userSeq,outcome,started,finished:!!d.alreadyFinished||!!outcome,attachments:d.attachments||0,swappedDraft:false};
      (pending[sid]??=[]).push(item);
      if(!started&&sid===getSession()&&(!area.value||area.value===text)){area.value=text;item.text=null;onChange();}
      save();render();
    },
  };
}
