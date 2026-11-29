// Last known model list per harness, shared by every model picker. The server
// learns lists from "Load models" and from the models running sessions report,
// so pickers can offer choices without starting a discovery harness each time.
// "Load models" still asks the harness and replaces the cached list.
export function setupModelCatalog(api){
  let entries=[],pending=null;
  const same=(e,provider,hostId,modelProvider)=>e.provider===provider&&(e.hostId||'local')===(hostId||'local')&&(e.modelProvider||null)===(modelProvider||null);
  function refresh(){
    pending=api('/api/models').then(r=>{entries=r.entries||[];return entries;}).catch(()=>entries);
    return pending;
  }
  // Exact host match first; otherwise the most recent list for the same harness on
  // another host, which is usually the same catalog and is labelled as such.
  function lookup(provider,{hostId='local',modelProvider=null}={}){
    const exact=entries.find(e=>same(e,provider,hostId,modelProvider));
    if(exact)return {options:exact.options||[],updatedAt:exact.updatedAt,hostId:exact.hostId,exact:true};
    const other=entries.filter(e=>e.provider===provider&&(e.modelProvider||null)===(modelProvider||null)).sort((a,b)=>b.updatedAt-a.updatedAt)[0];
    return other?{options:other.options||[],updatedAt:other.updatedAt,hostId:other.hostId,exact:false}:null;
  }
  // Asks the harness (POST /api/models) and keeps the answer for other pickers.
  async function discover(body){
    const result=await api('/api/models',{method:'POST',body:JSON.stringify(body)});
    const options=(result.options||[]).filter(o=>o?.value);
    if(options.length){
      const hostId=body.hostId||'local',modelProvider=body.modelProvider||null;
      entries=entries.filter(e=>!same(e,body.provider,hostId,modelProvider));
      entries.push({hostId,provider:body.provider,modelProvider,options:options.map(({value,name,description})=>({value,name,description})),updatedAt:Date.now()});
    }
    return result;
  }
  function fillDatalist(list,options){
    list.replaceChildren();
    for(const model of options||[]){const option=document.createElement('option');option.value=model.value;option.label=model.name&&model.name!==model.value?model.name:'';list.append(option);}
  }
  // "Loaded 3 hours ago", for notes beside a picker.
  function age(updatedAt){
    const minutes=Math.max(0,Math.round((Date.now()-updatedAt)/60000));
    if(minutes<1)return 'just now';
    if(minutes<60)return `${minutes} min ago`;
    const hours=Math.round(minutes/60);if(hours<48)return `${hours} hour${hours===1?'':'s'} ago`;
    return `${Math.round(hours/24)} days ago`;
  }
  // Warns about a typed model the harness did not list; a known list is required,
  // since some harnesses accept IDs they do not advertise.
  function unknownModel(value,provider,where){
    const known=lookup(provider,where);
    return !!(value&&known?.options.length&&!known.options.some(o=>o.value===value));
  }
  return {refresh,ready:()=>pending||refresh(),lookup,discover,fillDatalist,age,unknownModel};
}
