export function infoTip(text,label='More info'){
  const details=document.createElement('details');details.className='info-tip';
  const summary=document.createElement('summary');summary.textContent='i';summary.setAttribute('aria-label',label);summary.title=label;
  const body=document.createElement('div');body.className='info-tip-body';body.textContent=text;
  details.append(summary,body);
  return details;
}

export function labelWithInfo(control,text,label='More info'){
  const row=document.createElement('div');row.className='label-with-info';
  row.append(control,infoTip(text,label));
  return row;
}

function positionInfoTip(details){
  const summary=details.querySelector('summary');const body=details.querySelector('.info-tip-body');
  if(!summary||!body)return;
  const pad=12,gap=8;
  body.style.top='0px';body.style.left='0px';body.style.maxHeight='';
  const vw=window.innerWidth,vh=window.innerHeight;
  const dialogRect=details.closest('dialog[open]')?.getBoundingClientRect();
  const minLeft=Math.max(pad,(dialogRect?.left??0)+pad);
  const maxRight=Math.min(vw-pad,(dialogRect?.right??vw)-pad);
  const minTop=Math.max(pad,(dialogRect?.top??0)+pad);
  const maxBottom=Math.min(vh-pad,(dialogRect?.bottom??vh)-pad);
  const sr=summary.getBoundingClientRect();
  const br=body.getBoundingClientRect();
  const width=Math.min(br.width||300,maxRight-minLeft);
  let left=sr.left;
  if(left+width>maxRight)left=maxRight-width;
  if(left<minLeft)left=minLeft;
  const spaceBelow=maxBottom-sr.bottom-gap;
  const spaceAbove=sr.top-gap-minTop;
  let top=sr.bottom+gap;
  let maxHeight=spaceBelow;
  if(br.height>spaceBelow&&spaceAbove>spaceBelow){
    maxHeight=spaceAbove;
    top=Math.max(minTop,sr.top-gap-Math.min(br.height,spaceAbove));
  }
  body.style.left=`${Math.round(left)}px`;
  body.style.top=`${Math.round(top)}px`;
  body.style.maxHeight=`${Math.max(120,Math.floor(maxHeight))}px`;
}

export function setupInfoTips(){
  if(document.documentElement.dataset.infoTipsBound)return;
  document.documentElement.dataset.infoTipsBound='1';
  document.addEventListener('toggle',e=>{
    const tip=e.target;
    if(!(tip instanceof HTMLDetailsElement)||!tip.classList.contains('info-tip'))return;
    if(!tip.open)return;
    for(const other of document.querySelectorAll('details.info-tip[open]')){
      if(other!==tip)other.open=false;
    }
    positionInfoTip(tip);
  },true);
  document.addEventListener('pointerdown',e=>{
    for(const tip of document.querySelectorAll('details.info-tip[open]')){
      if(!(e.target instanceof Node)||!tip.contains(e.target))tip.open=false;
    }
  });
  document.addEventListener('keydown',e=>{
    if(e.key!=='Escape')return;
    const open=document.querySelectorAll('details.info-tip[open]');
    if(!open.length)return;
    for(const tip of open)tip.open=false;
    e.preventDefault();e.stopPropagation();
  },true);
  window.addEventListener('resize',()=>{
    for(const tip of document.querySelectorAll('details.info-tip[open]'))positionInfoTip(tip);
  });
  document.addEventListener('scroll',e=>{
    const open=document.querySelectorAll('details.info-tip[open]');
    if(!open.length)return;
    if(e.target instanceof Element&&e.target.closest('.info-tip-body'))return;
    for(const tip of open)tip.open=false;
  },true);
}
