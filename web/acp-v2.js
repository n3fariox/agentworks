// Version-independent projections for v2 entities. IDs are scoped by kind and
// session; omission retains a field, null clears it, and explicit chunks append.
export function patchMetadata(previous, patch){
  if(patch===undefined)return previous;
  if(patch===null)return null;
  const next={...previous};
  for(const [key,value]of Object.entries(patch))if(value===null)delete next[key];else next[key]=value;
  return next;
}
export function applyMessage(entities,update,create){
  const kind=update.sessionUpdate?.replace(/_chunk$/,'');
  if(!['user_message','agent_message','agent_thought'].includes(kind)||typeof update.messageId!=='string')return null;
  const key=JSON.stringify([update.acpSessionId,kind,update.messageId]);
  let item=entities.get(key);
  if(!item){item=create(kind);item.providerMessageId=update.messageId;item.acpContent=[];entities.set(key,item);}
  if(update.sessionUpdate.endsWith('_chunk')){if(update.content)item.acpContent.push(update.content);}
  else if(Object.hasOwn(update,'content'))item.acpContent=Array.isArray(update.content)?update.content:[];
  item._meta=patchMetadata(item._meta,update._meta);
  item.text=item.acpContent.filter(c=>c.type==='text').map(c=>c.text).join('');
  return item;
}
export function applyPlan(plans,update,create,remove){
  const id=update.plan?.planId??update.planId;
  if(typeof id!=='string')return false;
  if(update.sessionUpdate==='plan_removed'){const item=plans.get(id);if(item)remove(item);plans.delete(id);return true;}
  if(update.sessionUpdate!=='plan_update')return false;
  const plan=update.plan;
  if(!plan)return true;
  let item=plans.get(id);if(!item){item=create();plans.set(id,item);}
  item.text=plan.type==='items'?(plan.entries||[]).map(p=>`- ${p.status==='completed'?'✓':'○'} ${p.content}`).join('\n'):plan.type==='markdown'?plan.content:'Plan updated';
  return true;
}
