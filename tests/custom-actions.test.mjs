import {test} from 'node:test';
import assert from 'node:assert/strict';
import {customActions,actionFormDefaults,matchesActionHotkey,actionItems} from '../web/palettes.js';

const action={name:'review',label:'Review PR',context:'pr',hotkey:'Mod+Shift+R',settings:{project:{type:'project',label:'Project'},instructions:{type:'textarea',label:'Instructions',default:'Review'},start:{type:'boolean',label:'Start',default:false}}};
const row={pr:{url:'https://github.com/team/repo/pull/7',number:7,title:'Fix'},repository:{owner:'team',name:'repo'}};
test('only enabled, valid scripts contribute actions with a source hash and file-scoped ID',()=>{
  const script={name:'review.star',hash:'hash',enabled:true,hooks:[{hook:'action',action}]};
  assert.deepEqual(customActions([script,{...script,enabled:false},{...script,error:'broken'}]).map(a=>[a.id,a.hash]),[['review.star:review','hash']]);
});
test('form defaults preserve declared values and fall back to the selected project',()=>{
  assert.deepEqual(actionFormDefaults(action,{projectId:'p'}),{project:'p',instructions:'Review',start:false});
  assert.equal(actionFormDefaults({...action,settings:{project:{type:'project',default:'other'}}},{projectId:'p'}).project,'other');
});
test('palette disables PR handlers until a PR is selected and forwards the selection',()=>{
  const installed=customActions([{name:'review.star',enabled:true,hooks:[{hook:'action',action}]}]);
  assert.equal(actionItems({customActions:installed}).find(a=>a.id.startsWith('custom:')).disabled,true);
  let received;
  const item=actionItems({customActions:installed,selectedPr:row},{customAction:(...args)=>received=args}).find(a=>a.id.startsWith('custom:'));
  assert.equal(item.disabled,false);item.run();assert.equal(received[1],row);
});
test('hotkeys require Ctrl or Cmd and Shift, and ignore composing, repeat and handled events',()=>{
  const event={key:'R',shiftKey:true,ctrlKey:true,metaKey:false,altKey:false};
  assert.equal(matchesActionHotkey(event,action.hotkey),true);
  assert.equal(matchesActionHotkey({...event,ctrlKey:false,metaKey:true},action.hotkey),true);
  for(const change of [{shiftKey:false},{altKey:true},{ctrlKey:false},{metaKey:true},{repeat:true},{isComposing:true},{defaultPrevented:true}])assert.equal(matchesActionHotkey({...event,...change},action.hotkey),false);
});
