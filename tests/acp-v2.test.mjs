import {test} from 'node:test';
import assert from 'node:assert/strict';
import {applyMessage,applyPlan,patchMetadata} from '../web/acp-v2.js';
import {applyToolUpdate} from './fixtures/bazel-helpers.mjs';

test('message upserts and chunks share IDs while thoughts and sessions stay separate',()=>{
  const entities=new Map(),items=[];
  const create=kind=>{const item={kind,text:''};items.push(item);return item;};
  const emit=update=>applyMessage(entities,{acpSessionId:'root',...update},create);
  emit({sessionUpdate:'agent_message_chunk',messageId:'a',content:{type:'text',text:'old'}});
  emit({sessionUpdate:'agent_message',messageId:'b',content:[{type:'text',text:'second'}]});
  emit({sessionUpdate:'agent_message',messageId:'a',content:[{type:'text',text:'replaced'}]});
  emit({sessionUpdate:'agent_message_chunk',messageId:'a',content:{type:'text',text:'!'}});
  emit({sessionUpdate:'agent_thought',messageId:'a',content:[{type:'text',text:'thought'}]});
  emit({acpSessionId:'child',sessionUpdate:'agent_message',messageId:'a',content:[{type:'text',text:'child'}]});
  assert.deepEqual(items.map(item=>item.text),['replaced!','second','thought','child']);
  emit({sessionUpdate:'agent_message',messageId:'a'});
  assert.equal(items[0].text,'replaced!');
  emit({sessionUpdate:'agent_message',messageId:'a',content:null});
  assert.equal(items[0].text,'');
});

test('metadata patches clear keys and replace nested values',()=>{
  const previous={keep:1,remove:2,object:{a:1,b:2}};
  assert.deepEqual(patchMetadata(previous,{remove:null,object:{c:3}}),{keep:1,object:{c:3}});
  assert.equal(patchMetadata(previous,undefined),previous);
  assert.equal(patchMetadata(previous,null),null);
});

test('plans replace by ID and can be removed',()=>{
  const plans=new Map(),items=[];
  const emit=update=>applyPlan(plans,update,()=>{const item={};items.push(item);return item;},item=>items.splice(items.indexOf(item),1));
  emit({sessionUpdate:'plan_update',plan:{type:'items',planId:'a',entries:[{content:'First',status:'pending'}]}});
  emit({sessionUpdate:'plan_update',plan:{type:'items',planId:'b',entries:[{content:'Other',status:'pending'}]}});
  emit({sessionUpdate:'plan_update',plan:{type:'items',planId:'a',entries:[{content:'Done',status:'completed'}]}});
  assert.equal(items.length,2);assert.equal(items[0].text,'- ✓ Done');
  emit({sessionUpdate:'plan_removed',planId:'a'});
  assert.equal(items.length,1);assert.equal(items[0].text,'- ○ Other');
});

test('tool content chunks append without patching tool metadata',()=>{
  const tool={};
  const apply=(update,seq)=>applyToolUpdate(tool,{acpProtocolVersion:2,...update},seq);
  apply({sessionUpdate:'tool_call_update',toolCallId:'t',_meta:{keep:1,nested:{a:1}},content:[{type:'content',content:{type:'text',text:'first'}}]},1);
  apply({sessionUpdate:'tool_call_content_chunk',toolCallId:'t',_meta:{chunk:true},content:{type:'content',content:{type:'text',text:'second'}}},2);
  assert.deepEqual(tool._meta,{keep:1,nested:{a:1}});
  assert.deepEqual(tool.content.map(item=>item.content.text),['first','second']);
  apply({sessionUpdate:'tool_call_update',toolCallId:'t',_meta:{keep:null,nested:{b:2}},content:null},3);
  assert.deepEqual(tool._meta,{nested:{b:2}});assert.equal(tool.content,null);
});


test('restoring a live v2 terminal clears an exit reconstructed from history',()=>{
  const tool={};
  applyToolUpdate(tool,{acpProtocolVersion:2,sessionUpdate:'tool_call_update',toolCallId:'t',_meta:{terminal_output:{terminal_id:'term',data:'old'},terminal_exit:{terminal_id:'term',exit_code:0}}},1);
  assert.equal(tool.activityOutput.exit.exit_code,0);
  applyToolUpdate(tool,{acpProtocolVersion:2,sessionUpdate:'tool_call_update',toolCallId:'t',_meta:{terminal_output:{terminal_id:'term',data:'live'},terminal_exit:null}},2);
  assert.equal(tool.activityOutput.exit,undefined);
  assert.equal(tool.activityOutput.streams.get('terminal:term').raw,'live');
});
