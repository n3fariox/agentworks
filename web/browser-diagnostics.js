// Loaded before app.js so a broken app can still report errors and show diagnostics.
(() => {
  'use strict';
  const base=new URL('.',document.currentScript.src),key='agentworks-browser-errors@'+base.pathname;
  const limit=20,actions=[],context={build:document.querySelector('meta[name="agentworks-build"]')?.content||''};
  let reports=[],storageAvailable=true,sending=false,windowStart=Date.now(),attempts=0,lastFailure='';
  function clean(value,max=2000){
    return String(value??'')
      .replace(/(https?:\/\/)[^/\s@]+@/g,'$1[redacted]@')
      .replace(/(https?:\/\/[^\s?#)]+)[?#][^\s)]*/g,'$1')
      .replace(/\bBearer\s+[^\s"',;]+/gi,'Bearer [redacted]')
      .replace(/\b(?:sk-[\w-]+|gh[pousr]_[\w]+|eyJ[\w-]+\.[\w-]+\.[\w-]+)\b/g,'[redacted]')
      .replace(/\b(api[_-]?key|access[_-]?token|refresh[_-]?token|password|authorization)\b["']?\s*[:=]\s*(?:"[^"]*"|'[^']*'|[^\s,;}]+)/gi,'$1=[redacted]')
      .slice(0,max);
  }
  function boundedReport(r){
    if(!r||typeof r.id!=='string'||! /^[a-zA-Z0-9-]{1,100}$/.test(r.id)||typeof r.message!=='string'||!Array.isArray(r.actions))return null;
    const ctx={};
    for(const name of ['build','session','host','provider','view','status','connection'])if(typeof r.context?.[name]==='string')ctx[name]=clean(r.context[name],100);
    const unsigned=n=>Number.isSafeInteger(n)&&n>=0?n:0;
    return {id:r.id,time:unsigned(r.time),kind:['error','resource','rejection','caught','console'].includes(r.kind)?r.kind:'error',message:clean(r.message),stack:clean(r.stack,6000),source:clean(r.source,500),
      line:Math.min(unsigned(r.line),4294967295),column:Math.min(unsigned(r.column),4294967295),
      context:{...ctx,userAgent:clean(r.context?.userAgent,500),width:Math.min(unsigned(r.context?.width),4294967295),height:Math.min(unsigned(r.context?.height),4294967295)},
      actions:r.actions.slice(-20).filter(a=>a&&typeof a.control==='string'&&/^[a-z][a-z0-9-]{0,79}$/.test(a.control)).map(a=>({time:unsigned(a.time),control:a.control})),delivered:r.delivered===true};
  }
  // Only our own bounded schema is ever restored or transmitted.
  try{
    const saved=JSON.parse(sessionStorage.getItem(key));
    if(Array.isArray(saved))reports=saved.slice(-limit).map(boundedReport).filter(Boolean);
  }catch{storageAvailable=false;}
  function persist(){try{sessionStorage.setItem(key,JSON.stringify(reports));storageAvailable=true;}catch{storageAvailable=false;}}
  function render(){
    const badge=document.getElementById('browser-error-open');if(badge)badge.hidden=!reports.length;
    const summary=document.getElementById('browser-diagnostics-status');
    const waiting=reports.filter(r=>!r.delivered).length,sent=reports.length-waiting;
    if(summary)summary.textContent=`${reports.length} recent error report(s): ${sent} sent to the server log, ${waiting} waiting to send${waiting&&lastFailure?` (last attempt: ${lastFailure})`:''}. ${storageAvailable?'Reports survive refresh in this tab.':'Browser storage is unavailable; reports are kept only until refresh.'}`;
    const retry=document.getElementById('browser-diagnostics-send');
    if(retry){retry.disabled=sending||!waiting;retry.textContent=sending?'Sending…':waiting?`Send ${waiting} now`:'All sent';}
    const output=document.getElementById('browser-diagnostics-text');
    if(output)output.value=JSON.stringify({reports},null,2);
  }
  async function flush(){
    if(sending)return;
    sending=true;render();
    try{
      if(Date.now()-windowStart>60000){windowStart=Date.now();attempts=0;}
      let report;
      while((report=reports.find(r=>!r.delivered))){
        if(attempts++>=10){lastFailure='too many attempts this minute; try again shortly';break;}
        try{
          const {delivered,...body}=report;
          const controller=new AbortController(),timer=setTimeout(()=>controller.abort(),8000);
          let response;
          try{response=await fetch(new URL('api/browser-errors',base),{method:'POST',credentials:'same-origin',headers:{'Content-Type':'application/json'},body:JSON.stringify(body),keepalive:true,signal:controller.signal});}
          finally{clearTimeout(timer);}
          if(!response.ok){lastFailure=`server answered HTTP ${response.status}`;break;}
          report.delivered=true;lastFailure='';persist();
        }catch(error){lastFailure=error?.name==='AbortError'?'request timed out':navigator.onLine===false?'browser is offline':'could not reach the server';break;}
      }
    }finally{sending=false;render();}
  }
  function capture(kind,error,source='',line=0,column=0){
    try{
      // API exceptions carry a safe summary instead of the response body shown by the UI.
      const message=clean(typeof error==='string'?error:error?.diagnosticMessage||error?.message||'Non-Error rejection');
      const stack=error?.diagnosticMessage?'':clean(error?.stack||'',6000);
      const previous=reports.at(-1);
      if(previous?.message===message&&previous?.stack===stack&&previous?.context.session===context.session&&Date.now()-previous.time<30000)return;
      const id=globalThis.crypto.randomUUID?.()||Array.from(crypto.getRandomValues(new Uint8Array(16)),b=>b.toString(16).padStart(2,'0')).join('');
      reports.push({id,time:Date.now(),kind,message,stack,source:clean(source,500),line:Math.max(0,Number(line)||0),column:Math.max(0,Number(column)||0),
        context:{...context,userAgent:clean(navigator.userAgent,500),width:innerWidth,height:innerHeight},actions:actions.slice(),delivered:false});
      reports=reports.slice(-limit);persist();render();void flush();
    }catch{/* Diagnostics must never prevent recovery from the original error. */}
  }
  addEventListener('error',event=>{
    if(event instanceof ErrorEvent)capture('error',event.error||event.message,event.filename,event.lineno,event.colno);
    else if(event.target?.tagName==='SCRIPT')capture('resource','Script failed to load',event.target.src);
  },true);
  addEventListener('unhandledrejection',event=>capture('rejection',event.reason));
  // Record control IDs, never text, input values, titles, hrefs or DOM snapshots.
  document.addEventListener('click',event=>{
    const target=event.target.closest?.('button,summary,select,[role="tab"]');
    if(!target?.id||! /^[a-z][a-z0-9-]{0,79}$/.test(target.id))return;
    actions.push({time:Date.now(),control:target.id});if(actions.length>20)actions.shift();
  },true);
  const consoleError=console.error.bind(console);
  console.error=(...args)=>{
    consoleError(...args);
    // Ignore arbitrary console strings/objects: they can contain prompts or responses.
    for(const error of args)if(error instanceof Error)capture('console',error);
  };
  globalThis.browserDiagnostics={
    report(error){if(error instanceof Error)capture('caught',error);},
    context(values){
      if(values.connection&&context.connection!==values.connection){actions.push({time:Date.now(),control:values.connection==='connected'?'connection-connected':'connection-disconnected'});if(actions.length>20)actions.shift();}
      for(const name of ['build','session','host','provider','view','status','connection'])if(Object.hasOwn(values,name))context[name]=clean(values[name],100);},
  };
  addEventListener('online',()=>void flush());
  addEventListener('pagehide',()=>void flush());
  setInterval(()=>{if(document.visibilityState==='visible')void flush();},60000);
  document.addEventListener('DOMContentLoaded',()=>{
    const dialog=document.getElementById('browser-diagnostics-dialog');
    if(!dialog)return;
    const open=()=>{render();if(!dialog.open)dialog.showModal();};
    for(const id of ['browser-error-open','browser-diagnostics-open'])document.getElementById(id)?.addEventListener('click',open);
    document.getElementById('browser-diagnostics-close').onclick=()=>dialog.close();
    document.getElementById('browser-diagnostics-copy').onclick=async()=>{
      const output=document.getElementById('browser-diagnostics-text'),note=document.getElementById('browser-diagnostics-copy-status');
      try{await navigator.clipboard.writeText(output.value);note.textContent='Copied diagnostics.';}
      catch{output.focus();output.select();note.textContent='Select and copy the diagnostics below.';}
    };
    document.getElementById('browser-diagnostics-send').onclick=async()=>{
      const note=document.getElementById('browser-diagnostics-copy-status'),before=reports.filter(r=>!r.delivered).length;
      attempts=0;await flush();
      const left=reports.filter(r=>!r.delivered).length;
      note.textContent=left?`Sent ${before-left} of ${before}; ${lastFailure||'sending stopped'}.`:`Sent ${before} report(s) to the server log.`;
    };
    document.getElementById('browser-diagnostics-clear').onclick=()=>{reports=[];actions.length=0;persist();render();};
    render();void flush();
  });
})();
