// Managed Goose endpoint changes keep the native conversation and restart in place.
export function setupSessionModelProvider({$,api,getActive,getStatus,getModel,modelCatalog,toast}){
  const dialog=$('session-provider-dialog'),select=$('session-provider-profile'),model=$('session-provider-model');
  let session=null,profiles=[],generation=0,busy=false,loading=false;
  const message=text=>$('session-provider-error').textContent=text;
  const targetStatus=()=>getActive()?.id===session?.id?getStatus():session?.status;
  function refresh(){
    $('apply-session-provider').disabled=busy||loading||!select.value||!model.value.trim()||!['idle','error'].includes(targetStatus());
    $('session-provider-load-models').disabled=busy||loading||!select.value;
    select.disabled=model.disabled=busy||loading;
  }
  function suggestions(){
    const known=modelCatalog.lookup('goose',{hostId:session.hostId||'local',modelProvider:select.value});
    modelCatalog.fillDatalist($('session-provider-model-options'),known?.options);
  }
  select.onchange=()=>{model.value=profiles.find(p=>p.id===select.value)?.defaultModel||'';message('');suggestions();refresh();};
  model.oninput=refresh;
  async function open(target=getActive()){
    session=target;if(session?.provider!=='goose'||!session.modelProvider)return;
    const current=++generation;profiles=[];select.replaceChildren(new Option('Loading providers…',''));model.value='';message('');loading=true;refresh();dialog.showModal();
    try{
      const snapshot=await api(`/api/sessions/${encodeURIComponent(session.id)}`);
      if(current!==generation)return;
      session={...session,...snapshot.session};
      const result=await api('/api/model-providers?hostId='+encodeURIComponent(session.hostId||'local'));
      if(current!==generation)return;
      const source=result.profiles.find(p=>p.id===session.modelProvider);
      profiles=result.profiles.filter(p=>p.kind==='openai-compatible');
      select.replaceChildren(...profiles.map(p=>new Option(p.name,p.id)));
      if(source?.kind!=='openai-compatible'){
        select.replaceChildren(new Option('Unsupported current provider',''));
        message('In-place changes currently support managed OpenAI-compatible providers only. Subscription and host-environment transitions are not supported yet.');
      }else{
        select.value=session.modelProvider;model.value=snapshot.models?.currentValue||(getActive()?.id===session.id?getModel():session.model)||source.defaultModel;suggestions();
      }
    }catch(error){if(current===generation)message(error.message);}
    finally{if(current===generation){loading=false;refresh();}}
  }
  $('session-provider-load-models').onclick=async()=>{
    const current=generation,target=select.value;loading=true;refresh();message('');
    try{
      await modelCatalog.discover({provider:'goose',modelProvider:target,hostId:session.hostId||'local',cwd:session.cwd});
      if(current===generation)suggestions();
    }catch(error){if(current===generation)message(error.message);}
    finally{if(current===generation){loading=false;refresh();}}
  };
  $('dismiss-session-provider').onclick=()=>{if(!busy)dialog.close();};
  dialog.addEventListener('cancel',event=>{if(busy)event.preventDefault();});
  dialog.addEventListener('close',()=>{generation++;});
  $('session-provider-form').onsubmit=async event=>{
    event.preventDefault();if(busy||loading)return;
    if(!['idle','error'].includes(targetStatus())){message('Change providers while idle, or retry a failed provider startup.');return;}
    busy=true;refresh();message('');
    try{
      await api(`/api/sessions/${session.id}/model-provider`,{method:'POST',body:JSON.stringify({modelProvider:select.value,model:model.value.trim()})});
      dialog.close();toast('Provider selection saved; restarting the harness. Startup errors appear in the session.','success');
    }catch(error){message(error.message);}
    finally{busy=false;refresh();}
  };
  return {open,update(){
    const active=getActive(),button=$('change-model-provider');
    button.hidden=active?.provider!=='goose'||!active?.modelProvider;
    button.disabled=!['idle','error'].includes(getStatus())||!!active?.archived||!!active?.providerHistoryDeletion;
    if(dialog.open)refresh();
  }};
}
