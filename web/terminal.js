import {localState} from './hosting.js';

const defaultFontSize=14,minFontSize=8,maxFontSize=32;
let fontSize=defaultFontSize;
try{
  const saved=Number(localState.getItem('agentworks-terminal-font-size'));
  if(Number.isInteger(saved)&&saved>=minFontSize&&saved<=maxFontSize)fontSize=saved;
}catch{}
const zoomViews=new Set(),keysViews=new Set(),swipeViews=new Set();
const keysStorageKey='agentworks-terminal-keys';
const swipeStorageKey='agentworks-terminal-swipe-arrows';
const keyUsageStorageKey='agentworks-terminal-key-usage';
let keysOverride=null,swipeOverride=null;
try{
  const savedKeys=localState.getItem(keysStorageKey);
  if(savedKeys==='on')keysOverride=true;
  else if(savedKeys==='off')keysOverride=false;
  const savedSwipe=localState.getItem(swipeStorageKey);
  if(savedSwipe==='on')swipeOverride=true;
  else if(savedSwipe==='off')swipeOverride=false;
}catch{}
function loadKeyUsage(){
  const usage={};
  try{
    const parsed=JSON.parse(localState.getItem(keyUsageStorageKey)||'{}');
    if(parsed&&typeof parsed==='object'){
      for(const [id,count] of Object.entries(parsed)){
        if(Number.isInteger(count)&&count>0)usage[id]=count;
      }
    }
  }catch{}
  return usage;
}
let keyUsage=loadKeyUsage();
function recordKeyUsage(id){
  keyUsage[id]=(keyUsage[id]||0)+1;
  try{localState.setItem(keyUsageStorageKey,JSON.stringify(keyUsage));}catch{}
}
const narrowViewportQuery=matchMedia('(max-width: 800px)');
const coarsePointerQuery=matchMedia('(pointer: coarse)');
function isTouchLayout(){
  return narrowViewportQuery.matches||coarsePointerQuery.matches;
}
function keysEnabled(){
  return keysOverride===null?isTouchLayout():keysOverride;
}
function swipeArrowsEnabled(){
  return swipeOverride===null?isTouchLayout():swipeOverride;
}
function applyCtrl(data){
  if(!data)return data;
  const ch=data[0],code=ch.toUpperCase().charCodeAt(0);
  if(code>=64&&code<=95)return String.fromCharCode(code&0x1f)+data.slice(1);
  if(ch===' ')return '\x00'+data.slice(1);
  if(ch==='?')return '\x7f'+data.slice(1);
  if(ch==='/')return '\x1f'+data.slice(1);
  return data;
}
const ARROW_SEQUENCES={
  left:{id:'left',label:'←',title:'Left arrow',data:'\x1b[D',ctrlData:'\x1b[1;5D'},
  down:{id:'down',label:'↓',title:'Down arrow',data:'\x1b[B',ctrlData:'\x1b[1;5B'},
  up:{id:'up',label:'↑',title:'Up arrow',data:'\x1b[A',ctrlData:'\x1b[1;5A'},
  right:{id:'right',label:'→',title:'Right arrow',data:'\x1b[C',ctrlData:'\x1b[1;5C'},
};
const PINNED_KEYS=[ARROW_SEQUENCES.left,ARROW_SEQUENCES.down,ARROW_SEQUENCES.up,ARROW_SEQUENCES.right];
const ADAPTIVE_KEYS=[
  {id:'tab',label:'Tab',title:'Tab',data:'\t'},
  {id:'ctrl',label:'Ctrl',title:'Control modifier (next key)',modifier:'ctrl'},
  {id:'esc',label:'Esc',title:'Escape',data:'\x1b'},
  {id:'pipe',label:'|',title:'Pipe',data:'|'},
  {id:'slash',label:'/',title:'Slash',data:'/'},
  {id:'tilde',label:'~',title:'Tilde',data:'~'},
  {id:'dash',label:'-',title:'Dash',data:'-'},
  {id:'home',label:'Home',title:'Home',data:'\x1b[H'},
  {id:'end',label:'End',title:'End',data:'\x1b[F'},
  {id:'ctrl-c',label:'^C',title:'Interrupt (Ctrl+C)',data:'\x03'},
  {id:'ctrl-d',label:'^D',title:'EOF (Ctrl+D)',data:'\x04'},
];
function sortedAdaptiveKeys(){
  return [...ADAPTIVE_KEYS].sort((a,b)=>(keyUsage[b.id]||0)-(keyUsage[a.id]||0));
}

// The browser can disconnect freely; the service owns the shell and emulator.
// Presentation frames repaint physical rows, so xterm cannot infer soft wraps.
// Some sign-in CLIs also hard-wrap URLs with a one/two-cell inset. Only join
// URL tokens at a filled right edge; never join arbitrary terminal paragraphs.
function wrappedTerminalUrls(view,y){
  const buffer=view.buffer.active,links=[];
  for(let row=Math.max(0,y-64);row<y;row++){
    const line=buffer.getLine(row)?.translateToString(true).trimEnd()||'';
    for(const match of line.matchAll(/https?:\/\/[^\s<>"'`]+/g)){
      let text=match[0],endRow=row,endColumn=match.index+text.length,edge=line;
      if(endColumn!==line.length)continue;
      while(endRow+1<buffer.length&&endRow-row<64&&edge.length>=view.cols-2){
        const next=buffer.getLine(endRow+1)?.translateToString(true).trimEnd()||'';
        const continuation=/^ {0,2}([A-Za-z0-9:/?#\[\]@!$&()*+,;=._~%+-]+)$/.exec(next);
        if(!continuation||/^https?:\/\//.test(continuation[1]))break;
        text+=continuation[1];endRow++;endColumn=next.length;edge=next;
      }
      if(endRow===row||y-1>endRow)continue;
      try{new URL(text);}catch{continue;}
      links.push({text,range:{start:{x:match.index+1,y:row+1},end:{x:endColumn,y:endRow+1}}});
    }
  }
  return links;
}

function terminalCopyText(view){
  const text=view.getSelection(),position=view.getSelectionPosition();
  if(!position||position.start.y===position.end.y)return text;
  const compact=text.replace(/[ \r\n]/g,'');
  return wrappedTerminalUrls(view,position.start.y+1).find(link=>link.text===compact)?.text||text;
}

for(const query of [narrowViewportQuery,coarsePointerQuery])query.addEventListener?.('change',()=>{for(const update of keysViews)update();for(const update of swipeViews)update();});

export function setupTerminal({$,api,getActive,socketUrl,tabs=true,onSelect=()=>{},endpoint=id=>`/api/sessions/${id}/terminal`,eventsEndpoint=id=>endpoint(id)+'/events',runningStatus='Shell running',exitStatus=frame=>frame.code==null?'Terminal stopped':`Shell exited (${frame.code})`}) {
  let current=null, terminal=null, socket=null, timer=null, observer=null, generation=0, ready=false, exited=false;
  const selected=new Map();
  let renderQueue=[],writing=false,alternate=false,historyStart=0,historyEpoch=null,ctrlArmed=false,ctrlButton=null,scrollbar=null,scrollbarThumb=null,handlesLayer=null,startHandle=null,endHandle=null;
  const controls=document.createElement('div');controls.className='terminal-controls';
  const zoom=document.createElement('div');zoom.className='terminal-zoom';zoom.setAttribute('role','group');zoom.setAttribute('aria-label','Terminal zoom');
  zoom.innerHTML='<button type="button" class="text-button" aria-label="Zoom out terminal" title="Zoom out terminal">−</button><button type="button" class="text-button" aria-label="Reset terminal zoom" title="Reset terminal zoom to 100%"></button><button type="button" class="text-button" aria-label="Zoom in terminal" title="Zoom in terminal">+</button>';
  const copyButton=document.createElement('button');copyButton.type='button';copyButton.className='text-button terminal-copy';copyButton.textContent='Copy';copyButton.setAttribute('aria-label','Copy selected terminal text');copyButton.title='Copy selection';copyButton.hidden=true;
  const swipeToggle=document.createElement('button');swipeToggle.type='button';swipeToggle.className='text-button terminal-swipe-toggle';swipeToggle.setAttribute('aria-label','Toggle touch swipe between arrows and selection');swipeToggle.title='Touch swipe mode: Arrows (swiping sends arrow keys; right edge scrolls) or Select (drag to select text; right edge scrolls)';
  const keysToggle=document.createElement('button');keysToggle.type='button';keysToggle.className='text-button terminal-keys-toggle';keysToggle.textContent='Keys';keysToggle.setAttribute('aria-label','Toggle touch keys');keysToggle.title='Show or hide touch keys';
  controls.append(copyButton,zoom,swipeToggle,keysToggle);
  $('terminal-status').after(controls);
  const keyBar=document.createElement('div');keyBar.className='terminal-keys';keyBar.setAttribute('role','toolbar');keyBar.setAttribute('aria-label','Terminal keys');keyBar.hidden=true;
  $('terminal-surface').after(keyBar);
  function setCtrlArmed(armed){ctrlArmed=Boolean(armed);ctrlButton?.setAttribute('aria-pressed',String(ctrlArmed));}
  function sendInput(data,{ctrl=true}={}){
    if(!ready||!data)return;
    let payload=data;
    if(ctrlArmed){setCtrlArmed(false);if(ctrl)payload=applyCtrl(data);}
    send({type:'input',data:payload});
  }
  function sendArrowSwipe(dir){
    const seq=ARROW_SEQUENCES[dir];
    if(!seq)return;
    if(ctrlArmed){setCtrlArmed(false);sendInput(seq.ctrlData,{ctrl:false});}
    else sendInput(seq.data,{ctrl:false});
  }
  function buildKeyButton(key,{trackUsage}={}){
    const button=document.createElement('button');button.type='button';button.textContent=key.label;button.title=key.title;button.dataset.keyId=key.id;
    if(key.modifier==='ctrl'){ctrlButton=button;button.setAttribute('aria-pressed',String(ctrlArmed));}
    // Prevent pointer/touch taps from stealing focus away from xterm's textarea (keeps Android IME open).
    button.addEventListener('mousedown',event=>event.preventDefault());
    button.onclick=event=>{
      if(key.modifier==='ctrl'){
        const next=!ctrlArmed;
        if(next&&trackUsage)recordKeyUsage(key.id);
        setCtrlArmed(next);
      }else{
        if(trackUsage)recordKeyUsage(key.id);
        if(ctrlArmed&&key.ctrlData){const payload=key.ctrlData;setCtrlArmed(false);sendInput(payload,{ctrl:false});}
        else sendInput(key.data);
      }
      if(event.detail>0&&terminal&&document.activeElement!==terminal.textarea)terminal.focus();
    };
    return button;
  }
  function renderKeyBar(){
    ctrlButton=null;
    const nodes=sortedAdaptiveKeys().map(key=>buildKeyButton(key,{trackUsage:true}));
    if(!swipeArrowsEnabled()){
      const pinned=document.createElement('div');pinned.className='terminal-keys-pinned';
      for(const key of PINNED_KEYS)pinned.append(buildKeyButton(key,{trackUsage:false}));
      nodes.unshift(pinned);
    }
    keyBar.replaceChildren(...nodes);
  }
  renderKeyBar();
  function updateKeys(){
    const enabled=keysEnabled();
    keysToggle.setAttribute('aria-pressed',String(enabled));
    const show=enabled&&Boolean(terminal)&&!exited;
    if(!show)setCtrlArmed(false);
    if(keyBar.hidden===show){
      if(show)renderKeyBar();
      keyBar.hidden=!show;
      if(terminal)requestAnimationFrame(fit);
    }
  }
  let copyTimer=null;
  function updateCopy(){
    if(!copyTimer)copyButton.textContent='Copy';
    copyButton.hidden=!(terminal&&terminal.hasSelection());
  }
  async function copySelectionText(){
    if(!terminal||!terminal.hasSelection())return;
    const text=terminalCopyText(terminal);
    const hadFocus=document.activeElement===terminal.textarea;
    let ok=false;
    if(navigator.clipboard?.writeText&&window.isSecureContext){
      try{await navigator.clipboard.writeText(text);ok=true;}catch{}
    }
    if(!ok){
      const area=document.createElement('textarea');
      area.value=text;area.setAttribute('readonly','');
      area.style.cssText='position:fixed;left:-9999px;top:0;opacity:0';
      document.body.append(area);
      area.select();area.setSelectionRange(0,text.length);
      try{ok=document.execCommand('copy');}catch{}
      area.remove();
      if(hadFocus)terminal.focus();
    }
    if(!ok)return;
    terminal.clearSelection();
    clearTimeout(copyTimer);
    copyButton.textContent='Copied';copyButton.hidden=false;
    copyTimer=setTimeout(()=>{copyTimer=null;copyButton.textContent='Copy';updateCopy();},900);
  }
  copyButton.addEventListener('mousedown',event=>event.preventDefault());
  copyButton.onclick=()=>copySelectionText();
  function touchToCell(touch){
    if(!terminal)return null;
    const screen=$('terminal-surface').querySelector('.xterm-screen');
    if(!screen)return null;
    const rect=screen.getBoundingClientRect();
    if(!rect.width||!rect.height)return null;
    const col=Math.max(0,Math.min(terminal.cols-1,Math.floor((touch.clientX-rect.left)/(rect.width/terminal.cols))));
    const relRow=Math.max(0,Math.min(terminal.rows-1,Math.floor((touch.clientY-rect.top)/(rect.height/terminal.rows))));
    return {col,row:terminal.buffer.active.viewportY+relRow};
  }
  function selectRange(a,b){
    if(!terminal||!a||!b)return;
    const cols=terminal.cols,i0=a.row*cols+a.col,i1=b.row*cols+b.col;
    const start=Math.min(i0,i1),end=Math.max(i0,i1);
    terminal.select(start%cols,Math.floor(start/cols),end-start+1);
  }
  let scrollDrag=null,scrollTimer=null;
  function stopAutoScroll(){
    clearInterval(scrollTimer);scrollTimer=null;scrollDrag=null;
  }
  function autoScrollStep(){
    if(!scrollDrag||!terminal||exited){stopAutoScroll();return;}
    const screen=$('terminal-surface').querySelector('.xterm-screen');
    if(!screen){stopAutoScroll();return;}
    const rect=screen.getBoundingClientRect();
    const edge=Math.min(28,Math.max(16,rect.height*0.12));
    let delta=0;
    if(scrollDrag.y<rect.top+edge){
      const dist=rect.top+edge-scrollDrag.y;
      delta=dist>40?-3:dist>18?-2:-1;
    }else if(scrollDrag.y>rect.bottom-edge){
      const dist=scrollDrag.y-(rect.bottom-edge);
      delta=dist>40?3:dist>18?2:1;
    }
    if(!delta)return;
    const before=terminal.buffer.active.viewportY;
    terminal.scrollLines(delta);
    if(terminal.buffer.active.viewportY!==before){
      const cell=touchToCell({clientX:scrollDrag.x,clientY:scrollDrag.y});
      if(cell)selectRange(scrollDrag.anchor,cell);
      updateScrollbar();updateHandles();
    }
  }
  function updateAutoScroll(x,y,anchor){
    const screen=$('terminal-surface').querySelector('.xterm-screen');
    if(!screen){stopAutoScroll();return;}
    const rect=screen.getBoundingClientRect();
    const edge=Math.min(28,Math.max(16,rect.height*0.12));
    if(y>=rect.top+edge&&y<=rect.bottom-edge){stopAutoScroll();return;}
    scrollDrag={x,y,anchor};
    if(!scrollTimer){autoScrollStep();scrollTimer=setInterval(autoScrollStep,65);}
  }
  function updateHandles(){
    if(!handlesLayer||!terminal||!terminal.hasSelection()||!isTouchLayout()){
      if(handlesLayer)handlesLayer.hidden=true;
      return;
    }
    const pos=terminal.getSelectionPosition();
    const surface=$('terminal-surface'),screen=surface.querySelector('.xterm-screen');
    if(!pos||!screen){handlesLayer.hidden=true;return;}
    const sRect=screen.getBoundingClientRect(),surfRect=surface.getBoundingClientRect();
    if(!sRect.width||!sRect.height){handlesLayer.hidden=true;return;}
    const cellW=sRect.width/terminal.cols,cellH=sRect.height/terminal.rows;
    const offX=sRect.left-surfRect.left,offY=sRect.top-surfRect.top;
    const viewportY=terminal.buffer.active.viewportY;
    handlesLayer.hidden=false;
    const place=(el,col,row)=>{
      const relRow=row-viewportY;
      if(relRow<0||relRow>=terminal.rows){el.hidden=true;return;}
      el.hidden=false;
      const tipX=offX+col*cellW,bottomY=offY+(relRow+1)*cellH;
      const above=bottomY+24>surfRect.height;
      el.classList.toggle('above',above);
      el.style.left=Math.round(tipX)+'px';
      el.style.top=Math.round(above?bottomY-cellH:bottomY)+'px';
    };
    place(startHandle,pos.start.x,pos.start.y);
    place(endHandle,pos.end.x,pos.end.y);
  }
  function mountHandles(){
    const layer=document.createElement('div');layer.className='terminal-handles';layer.hidden=true;
    const start=document.createElement('div');start.className='terminal-handle terminal-handle-start';start.setAttribute('aria-label','Selection start handle');
    const end=document.createElement('div');end.className='terminal-handle terminal-handle-end';end.setAttribute('aria-label','Selection end handle');
    layer.append(start,end);
    $('terminal-surface').append(layer);
    handlesLayer=layer;startHandle=start;endHandle=end;
    const bindHandle=(handle,which)=>{
      let drag=null;
      handle.addEventListener('pointerdown',event=>{
        if(!terminal||!terminal.hasSelection())return;
        event.preventDefault();event.stopPropagation();
        const pos=terminal.getSelectionPosition();
        const screen=$('terminal-surface').querySelector('.xterm-screen');
        if(!pos||!screen)return;
        const sRect=screen.getBoundingClientRect();
        const cellW=sRect.width/terminal.cols,cellH=sRect.height/terminal.rows;
        const viewportY=terminal.buffer.active.viewportY;
        const edgeCol=which==='start'?pos.start.x:Math.max(0,pos.end.x-1);
        const edgeRow=which==='start'?pos.start.y:pos.end.y;
        const centerX=sRect.left+(edgeCol+0.5)*cellW;
        const centerY=sRect.top+(edgeRow-viewportY+0.5)*cellH;
        const fixed=which==='start'?{col:Math.max(0,pos.end.x-1),row:pos.end.y}:{col:pos.start.x,row:pos.start.y};
        drag={offsetX:centerX-event.clientX,offsetY:centerY-event.clientY,fixed};
        handle.setPointerCapture?.(event.pointerId);
      });
      handle.addEventListener('pointermove',event=>{
        if(!drag||!terminal)return;
        event.preventDefault();event.stopPropagation();
        const probeX=event.clientX+drag.offsetX,probeY=event.clientY+drag.offsetY;
        const cell=touchToCell({clientX:probeX,clientY:probeY});
        if(cell)selectRange(drag.fixed,cell);
        updateAutoScroll(probeX,probeY,drag.fixed);
      });
      const endDrag=event=>{if(!drag)return;drag=null;stopAutoScroll();event.stopPropagation();updateCopy();updateHandles();};
      handle.addEventListener('pointerup',endDrag);
      handle.addEventListener('pointercancel',endDrag);
      for(const type of ['mousedown','click'])handle.addEventListener(type,event=>{event.preventDefault();event.stopPropagation();});
      for(const type of ['touchstart','touchmove','touchend'])handle.addEventListener(type,event=>event.stopPropagation(),{passive:false});
    };
    bindHandle(start,'start');bindHandle(end,'end');
    updateHandles();
  }
  function updateScrollbar(){
    const surface=$('terminal-surface');
    const show=Boolean(terminal)&&!exited&&(swipeArrowsEnabled()||isTouchLayout());
    surface.classList.toggle('terminal-touch-gutter',show);
    if(!scrollbar)return;
    scrollbar.hidden=!show;
    if(!show)return;
    const buffer=terminal.buffer.active,baseY=buffer.baseY,total=baseY+terminal.rows;
    const trackH=scrollbar.clientHeight;
    if(trackH<=0)return;
    const thumbH=baseY>0?Math.max(28,Math.round(trackH*(terminal.rows/Math.max(1,total)))):trackH;
    const maxTop=Math.max(0,trackH-thumbH);
    const ratio=baseY>0?Math.max(0,Math.min(1,buffer.viewportY/baseY)):1;
    scrollbarThumb.style.height=thumbH+'px';
    scrollbarThumb.style.transform=`translateY(${Math.round(maxTop*ratio)}px)`;
    scrollbarThumb.classList.toggle('idle',baseY===0);
  }
  function mountScrollbar(){
    const track=document.createElement('div');
    track.className='terminal-scrollbar';track.setAttribute('role','scrollbar');track.setAttribute('aria-label','Terminal scrollback');track.setAttribute('aria-orientation','vertical');
    const thumb=document.createElement('div');thumb.className='terminal-scrollbar-thumb';
    track.append(thumb);
    $('terminal-surface').append(track);
    scrollbar=track;scrollbarThumb=thumb;
    let scrubbing=false;
    const scrubTo=clientY=>{
      if(!terminal)return;
      const baseY=terminal.buffer.active.baseY;
      if(baseY<=0)return;
      const rect=track.getBoundingClientRect();
      const thumbH=thumb.getBoundingClientRect().height||28;
      const usable=Math.max(1,rect.height-thumbH);
      const ratio=Math.max(0,Math.min(1,(clientY-rect.top-thumbH/2)/usable));
      terminal.scrollToLine(Math.round(ratio*baseY));
      updateScrollbar();
    };
    track.addEventListener('pointerdown',event=>{
      if(!terminal||exited)return;
      event.preventDefault();event.stopPropagation();
      scrubbing=true;
      track.classList.add('scrubbing');
      track.setPointerCapture?.(event.pointerId);
      scrubTo(event.clientY);
    });
    track.addEventListener('pointermove',event=>{
      if(!scrubbing)return;
      event.preventDefault();event.stopPropagation();
      scrubTo(event.clientY);
    });
    const endScrub=event=>{if(!scrubbing)return;scrubbing=false;track.classList.remove('scrubbing');event.stopPropagation();};
    track.addEventListener('pointerup',endScrub);
    track.addEventListener('pointercancel',endScrub);
    for(const type of ['mousedown','click'])track.addEventListener(type,event=>{event.preventDefault();event.stopPropagation();});
    for(const type of ['touchstart','touchmove','touchend'])track.addEventListener(type,event=>event.stopPropagation(),{passive:true});
    updateScrollbar();
  }
  function updateSwipe(){
    const enabled=swipeArrowsEnabled();
    swipeToggle.textContent=enabled?'Swipe: Arrows':'Swipe: Select';
    swipeToggle.dataset.active=String(enabled);
    renderKeyBar();
    updateScrollbar();
    if(terminal)requestAnimationFrame(fit);
  }
  swipeToggle.addEventListener('mousedown',event=>event.preventDefault());
  swipeToggle.onclick=()=>{
    swipeOverride=!swipeArrowsEnabled();
    try{localState.setItem(swipeStorageKey,swipeOverride?'on':'off');}catch{}
    for(const update of swipeViews)update();
  };
  swipeViews.add(updateSwipe);updateSwipe();
  keysToggle.addEventListener('mousedown',event=>event.preventDefault());
  keysToggle.onclick=()=>{
    keysOverride=!keysEnabled();
    try{localState.setItem(keysStorageKey,keysOverride?'on':'off');}catch{}
    for(const update of keysViews)update();
  };
  keysViews.add(updateKeys);updateKeys();
  const surfaceEl=$('terminal-surface');
  let swipe=null;
  surfaceEl.addEventListener('touchstart',event=>{
    if(!terminal||exited)return;
    const arrows=swipeArrowsEnabled();
    if(!arrows&&!isTouchLayout())return;
    if(scrollbar?.contains(event.target)||handlesLayer?.contains(event.target)||event.touches.length!==1){swipe=null;return;}
    event.stopPropagation();
    const touch=event.touches[0];
    const mode=arrows?'arrows':(terminal.hasSelection()?'scroll':'select');
    swipe={id:touch.identifier,mode,x:touch.clientX,y:touch.clientY,lastY:touch.clientY,accumY:0,axis:null,moved:false,anchor:mode==='select'?touchToCell(touch):null};
  },{passive:false});
  surfaceEl.addEventListener('touchmove',event=>{
    if(!swipe)return;
    const touch=[...event.touches].find(t=>t.identifier===swipe.id);
    if(!touch){swipe=null;return;}
    const dx=touch.clientX-swipe.x,dy=touch.clientY-swipe.y;
    if(swipe.mode==='scroll'){
      if(!swipe.moved&&Math.hypot(dx,dy)<10){event.stopPropagation();return;}
      swipe.moved=true;
      event.preventDefault();event.stopPropagation();
      const screen=surfaceEl.querySelector('.xterm-screen');
      const cellH=(screen?.getBoundingClientRect().height/terminal.rows)||17;
      swipe.accumY+=swipe.lastY-touch.clientY;
      swipe.lastY=touch.clientY;
      const lines=Math.trunc(swipe.accumY/cellH);
      if(lines){
        swipe.accumY-=lines*cellH;
        terminal.scrollLines(lines);
        updateScrollbar();updateHandles();
      }
      return;
    }
    if(swipe.mode==='select'){
      if(!swipe.moved&&Math.hypot(dx,dy)<10){event.stopPropagation();return;}
      swipe.moved=true;
      event.preventDefault();event.stopPropagation();
      selectRange(swipe.anchor,touchToCell(touch));
      updateAutoScroll(touch.clientX,touch.clientY,swipe.anchor);
      return;
    }
    if(!swipe.axis){
      if(Math.max(Math.abs(dx),Math.abs(dy))<16){event.stopPropagation();return;}
      swipe.axis=Math.abs(dx)>=Math.abs(dy)?'x':'y';
      swipe.moved=true;
    }
    event.preventDefault();event.stopPropagation();
    const step=24;
    if(swipe.axis==='x'){
      while(touch.clientX-swipe.x>=step){sendArrowSwipe('right');swipe.x+=step;}
      while(swipe.x-touch.clientX>=step){sendArrowSwipe('left');swipe.x-=step;}
    }else{
      while(touch.clientY-swipe.y>=step){sendArrowSwipe('down');swipe.y+=step;}
      while(swipe.y-touch.clientY>=step){sendArrowSwipe('up');swipe.y-=step;}
    }
  },{passive:false});
  const finishSwipe=event=>{
    if(!swipe)return;
    const active=swipe;swipe=null;
    stopAutoScroll();
    event.stopPropagation();
    if(active.moved){event.preventDefault();updateCopy();return;}
    if(terminal&&document.activeElement!==terminal.textarea)terminal.focus();
  };
  surfaceEl.addEventListener('touchend',finishSwipe,{passive:false});
  surfaceEl.addEventListener('touchcancel',finishSwipe,{passive:false});
  const [zoomOut,zoomReset,zoomIn]=zoom.children;
  function updateZoom(){
    zoomOut.disabled=fontSize===minFontSize;zoomIn.disabled=fontSize===maxFontSize;
    zoomReset.textContent=Math.round(fontSize/defaultFontSize*100)+'%';
    $('terminal-cell-measure').style.fontSize=fontSize+'px';
    if(terminal){terminal.options.fontSize=fontSize;requestAnimationFrame(fit);}
  }
  function setZoom(size){
    fontSize=Math.max(minFontSize,Math.min(maxFontSize,size));
    try{localState.setItem('agentworks-terminal-font-size',String(fontSize));}catch{}
    for(const update of zoomViews)update();
  }
  zoomOut.onclick=()=>setZoom(fontSize-1);zoomIn.onclick=()=>setZoom(fontSize+1);zoomReset.onclick=()=>setZoom(defaultFontSize);
  zoomViews.add(updateZoom);updateZoom();
  function send(value){if(socket?.readyState===WebSocket.OPEN)socket.send(JSON.stringify(value));}
  function status(text){$('terminal-status').textContent=text;}
  const viewportOwner=$('session-terminal').id||'terminal';
  let updateViewport=()=>{};
  if(window.visualViewport&&!$('session-terminal').closest('dialog')){
    const viewport=window.visualViewport,root=document.documentElement;
    let vpFrame=0;
    updateViewport=()=>{
      vpFrame=0;
      const container=$('session-terminal');
      const active=!container.hidden&&narrowViewportQuery.matches&&container.contains(document.activeElement)&&Math.abs(viewport.scale-1)<0.01;
      if(!active){
        if(root.getAttribute('data-terminal-viewport')===viewportOwner){
          root.removeAttribute('data-terminal-viewport');
          root.style.removeProperty('--terminal-viewport-height');root.style.removeProperty('--terminal-viewport-top');
          fit();
        }
        return;
      }
      const height=Math.round(viewport.height),top=Math.round(viewport.offsetTop);
      if(height<=0)return;
      root.setAttribute('data-terminal-viewport',viewportOwner);
      root.style.setProperty('--terminal-viewport-height',height+'px');root.style.setProperty('--terminal-viewport-top',top+'px');
      fit();
    };
    const scheduleViewport=()=>{if(!vpFrame)vpFrame=requestAnimationFrame(updateViewport);};
    viewport.addEventListener('resize',scheduleViewport);viewport.addEventListener('scroll',scheduleViewport);
    window.addEventListener('resize',scheduleViewport);
    document.addEventListener('focusin',scheduleViewport);document.addEventListener('focusout',scheduleViewport);
    new MutationObserver(scheduleViewport).observe($('session-terminal'),{attributes:true,attributeFilter:['hidden']});
  }
  function dispose(){generation++;clearTimeout(timer);timer=null;clearTimeout(copyTimer);copyTimer=null;stopAutoScroll();observer?.disconnect();observer=null;if(socket){socket.onclose=null;socket.close();socket=null;}terminal?.dispose();terminal=null;scrollbar=null;scrollbarThumb=null;handlesLayer=null;startHandle=null;endHandle=null;$('terminal-surface').classList.remove('terminal-touch-gutter');ready=false;exited=false;if($('terminal-stop'))$('terminal-stop').disabled=true;renderQueue=[];writing=false;alternate=false;historyStart=0;historyEpoch=null;updateKeys();updateCopy();updateViewport();}
  function fit(){
    if(!terminal||exited||$('session-terminal').hidden||!$('terminal-surface').clientWidth)return;
    // Measure rendered cells so browser font metrics and line height fit the panel.
    const surface=$('terminal-surface'),probe=$('terminal-cell-measure'),rect=probe.getBoundingClientRect();
    const screen=surface.querySelector('.xterm-screen'),row=surface.querySelector('.xterm-rows>div');
    const cellWidth=screen?.clientWidth/terminal.cols||rect.width,cellHeight=row?.getBoundingClientRect().height||rect.height;
    const style=getComputedStyle(surface),padX=(parseFloat(style.paddingLeft)||0)+(parseFloat(style.paddingRight)||0);
    const reserve=surface.classList.contains('terminal-touch-gutter')?2:18;
    const cols=Math.max(20,Math.min(300,Math.floor((surface.clientWidth-padX-reserve)/cellWidth)));
    const rows=Math.max(5,Math.min(120,Math.floor((surface.clientHeight-4)/cellHeight)));
    if(terminal.cols!==cols||terminal.rows!==rows){terminal.resize(cols,rows);send({type:'resize',cols,rows});}
  }
  function renderNext(gen){
    if(writing||!terminal||gen!==generation||!renderQueue.length)return;
    const frame=renderQueue.shift(),view=terminal,history=frame.history;
    const buffer=view.buffer.active,atBottom=buffer.viewportY>=buffer.baseY;
    const anchor=buffer.viewportY+historyStart,oldEpoch=historyEpoch;
    let data='';
    // Keep xterm's 10,000-row capacity fixed. Shrinking it after a resize can
    // invalidate its reflowed screen rows; authoritative history resets use 3J.
    if(view.cols!==frame.cols||view.rows!==frame.rows)view.resize(frame.cols,frame.rows);
    if(history&&(history.reset||history.rows.length)){
      // Append authoritative rows to xterm's normal scroll buffer. Each LF
      // moves exactly one supplied row into history, then the live screen is
      // redrawn. No raw application output or query reaches the browser.
      if(alternate){data+='\x1b[?1047l';alternate=false;}
      data+='\x1b[?2026h\x1b[?25l\x1b[?7l\x1b[?6l\x1b[r';
      if(history.reset)data+='\x1b[3J\x1b[H\x1b[0m\x1b[2J';
      for(const row of history.rows)data+='\x1b[1;1H\x1b[0m\x1b[2K'+row+`\x1b[${frame.rows};1H\n`;
    }
    if(history){historyStart=history.start;historyEpoch=history.epoch;}
    if(Boolean(frame.alternate)!==alternate){alternate=Boolean(frame.alternate);data+=alternate?'\x1b[?1047h':'\x1b[?1047l';}
    data+=frame.data;
    writing=true;
    view.write(data,()=>{
      if(gen!==generation||terminal!==view)return;
      writing=false;
      if(!alternate){
        if(atBottom||oldEpoch===null||(oldEpoch!==historyEpoch&&!history?.rows.length))view.scrollToBottom();
        else view.scrollToLine(Math.max(0,anchor-historyStart));
      }
      if(exited&&atBottom)$('terminal-surface').scrollTop=$('terminal-surface').scrollHeight;
      updateScrollbar();
      updateHandles();
      send({type:'ack',seq:frame.seq});renderNext(gen);
    });
  }
  function connect(gen){
    if(gen!==generation||!terminal)return;
    status('Connecting…');
    const ws=socket=new WebSocket(socketUrl(eventsEndpoint(current)));
    ws.onopen=()=>{if(gen!==generation)return;ready=true;if($('terminal-stop'))$('terminal-stop').disabled=false;$('terminal-restart').hidden=true;send({type:'flowControl'});send({type:'resize',cols:terminal.cols,rows:terminal.rows});status(runningStatus);};
    ws.onmessage=event=>{
      if(gen!==generation)return;
      let frame;try{frame=JSON.parse(event.data);}catch{return;}
      if(frame.type!=='frame')return;
      if(frame.exited){exited=true;$('terminal-surface').classList.add('terminal-readonly');updateKeys();updateScrollbar();}
      renderQueue.push(frame);renderNext(gen);
      if(frame.exited){exited=true;ready=false;if($('terminal-stop'))$('terminal-stop').disabled=true;status(frame.error||(frame.archived?'Archived · saved terminal history':exitStatus(frame)));$('terminal-restart').hidden=Boolean(frame.archived);ws.onclose=null;ws.close();updateKeys();updateScrollbar();}
    };
    ws.onclose=()=>{if(gen!==generation)return;ready=false;status('Disconnected · reconnecting…');$('terminal-restart').hidden=false;timer=setTimeout(()=>connect(gen),1500);};
    ws.onerror=()=>ws.close();
  }
  async function start(restart=false){
    dispose();current=getActive()?.id;if(!current)return;
    const gen=generation;status('Starting shell…');$('terminal-restart').hidden=true;
    try{
      const [{Terminal},{WebLinksAddon}]=await Promise.all([import('./vendor/xterm.mjs'),import('./vendor/xterm-addon-web-links.mjs')]);
      if(gen!==generation)return;
      const opened=await api(endpoint(current),{method:'POST',body:JSON.stringify({restart})});
      if(opened.available===false){status('No saved terminal for this archived session');return;}
      if(gen!==generation)return;
      $('terminal-surface').replaceChildren();$('terminal-surface').classList.remove('terminal-readonly');
      terminal=new Terminal({fontFamily:'ui-monospace, SFMono-Regular, Menlo, monospace',fontSize,lineHeight:1.2,scrollback:10000,cursorBlink:true,theme:{background:'#101218',foreground:'#e2e8f0'}});
      terminal.open($('terminal-surface'));
      mountScrollbar();
      mountHandles();
      updateKeys();
      const view=terminal;
      const openUrl=(event,url)=>{if(!view.hasSelection())window.open(url,'_blank','noopener,noreferrer');};
      terminal.registerLinkProvider({provideLinks(y,callback){callback(wrappedTerminalUrls(view,y).map(link=>({...link,activate:openUrl})));}});
      terminal.loadAddon(new WebLinksAddon(openUrl));
      view.element.addEventListener('copy',event=>{
        if(!view.hasSelection()||!event.clipboardData)return;
        const text=terminalCopyText(view);
        if(text===view.getSelection())return;
        event.clipboardData.setData('text/plain',text);
        event.preventDefault();event.stopPropagation();
      },true);
      terminal.onData(data=>sendInput(data));
      terminal.onScroll(()=>{updateScrollbar();updateHandles();});
      terminal.onResize(()=>{updateScrollbar();updateHandles();});
      terminal.onSelectionChange(()=>{updateCopy();updateHandles();});
      terminal.onBinary(data=>{if(ready)send({type:'binary',data:Array.from(data,c=>c.charCodeAt(0)&255)});});
      observer=new ResizeObserver(fit);observer.observe($('terminal-surface'));fit();connect(gen);terminal.focus();
    }catch(error){if(gen!==generation)return;status(error.message);$('terminal-restart').hidden=Boolean(getActive()?.archived);}
  }
  function select(tab){
    const session=getActive();if(!session)return;
    selected.set(session.id,tab);
    const terminalView=tab==='terminal';
    $('session-chat').hidden=terminalView;$('session-terminal').hidden=!terminalView;
    for(const button of $('session-tabs')?.querySelectorAll('[role="tab"]')||[]){
      const view=button.dataset.sessionView||button.id.replace('session-tab-','');
      const active=view===tab;button.setAttribute('aria-selected',String(active));button.tabIndex=active?0:-1;
      if(active&&!terminalView)$('session-chat').setAttribute('aria-labelledby',button.id);
    }
    onSelect(tab);
    if(tab==='terminal'){if(current!==session.id||!terminal)start();else{renderKeyBar();requestAnimationFrame(fit);terminal.focus();}}
  }
  if(tabs){
    for(const tab of ['chat','terminal'])$('session-tab-'+tab).onclick=()=>select(tab);
    $('session-tabs').onkeydown=event=>{
      if(!['ArrowLeft','ArrowRight','Home','End'].includes(event.key))return;
      const buttons=[...$('session-tabs').querySelectorAll('[role="tab"]')];
      const current=buttons.indexOf(event.target);if(current<0)return;
      const index=event.key==='Home'?0:event.key==='End'?buttons.length-1:(current+(event.key==='ArrowRight'?1:-1)+buttons.length)%buttons.length;
      const button=buttons[index];select(button.dataset.sessionView||button.id.replace('session-tab-',''));button.focus();button.scrollIntoView({block:'nearest',inline:'nearest'});event.preventDefault();
    };
  }
  $('terminal-restart').onclick=()=>start(true);
  if($('terminal-stop'))$('terminal-stop').onclick=async()=>{const id=current;ready=false;$('terminal-stop').disabled=true;try{await api(endpoint(id),{method:'DELETE'});}catch(error){if(current===id){status(error.message);$('terminal-stop').disabled=false;ready=!exited;}}};
  // Escape belongs to terminal applications (vim, less, shell line editing).
  $('session-terminal').addEventListener('keydown',event=>event.stopPropagation());
  addEventListener('pagehide',dispose);
  return {select,open(){if(current!==getActive()?.id||!terminal)start();else{renderKeyBar();requestAnimationFrame(fit);terminal.focus();}},sessionUpdated(){if(exited){const archived=Boolean(getActive()?.archived);$('terminal-restart').hidden=archived;if(archived)status('Archived · saved terminal history');else status('Terminal stopped');}},sessionChanged(){const session=getActive();if(session?.id!==current){dispose();current=null;}select(selected.get(session?.id)||'chat');}};
}
