"use strict";
const $=id=>document.getElementById(id);
let path="",root="local",roots=[],entries=[],request,searchRequest,setupMode=false,searchResults=null,selected=new Set(),busy=false,loading=false,searching=false,ready=false,me=null,favorites=[],session=0,view=0,retryTarget=null,sortDescending=false,loginRequest=null,editor=null,previewEpoch=0;
const join=(a,b)=>a?a+"/"+b:b;
const basename=p=>p.split("/").pop();
const parent=p=>p.split("/").slice(0,-1).join("/");
const api=(name,p,extra={})=>"/api/"+name+"?"+new URLSearchParams({root,path:p,...extra});
const currentRoot=()=>roots.find(x=>x.id===root);
const sharingEnabled=()=>me?.sharing_enabled===true;
let capabilityEpoch=0;
function applySharing(enabled){
  if(!me)return;
  const changed=me.sharing_enabled!==enabled;me.sharing_enabled=enabled;
  if(changed)closeFileMenu();
  if(!enabled){
    if($("shares-dialog").open)$("shares-dialog").close();
    if($("preview-dialog").open&&$("preview-body").querySelector(".share-url"))$("preview-dialog").close();
  }
  selection();
}
async function refreshSharing(){
  if(!me)return;
  const epoch=session,serial=++capabilityEpoch;
  try{const user=await getJSON("/api/me");if(epoch===session&&serial===capabilityEpoch&&me)applySharing(user.sharing_enabled===true);}
  catch(e){if(epoch===session&&serial===capabilityEpoch&&me)applySharing(false);}
}
document.addEventListener("visibilitychange",()=>{if(!document.hidden)refreshSharing();});

const blocked=()=>busy||loading||searching||!ready||!me;
const context=()=>({root,path,session,view});
const sameContext=c=>c.session===session&&c.view===view&&c.root===root&&c.path===path;
const message=t=>{$("status").textContent=t||"";};
function size(n){if(n<1024)return n+" B";let i=Math.min(4,Math.floor(Math.log(n)/Math.log(1024)));return (n/1024**i).toFixed(1)+" "+["B","KiB","MiB","GiB","TiB"][i];}
function element(tag,text,cls){const e=document.createElement(tag);if(text!=null)e.textContent=text;if(cls)e.className=cls;return e;}
function button(text,fn,cls){const b=element("button",text,cls);b.type="button";b.onclick=fn;return b;}
function responseError(r){return Error(({400:"参数无效",403:"没有权限",404:"文件或目录不存在",409:"文件已改变或名称冲突",413:"文件超过限制",429:"请求过于频繁",507:"存储空间不足"})[r.status]||"请求失败 ("+r.status+")");}
async function getJSON(url,options={}){const epoch=session,r=await fetch(url,options);if(epoch!==session)throw Error("会话已改变");if(r.status===401){await showLogin();throw Error("需要登录");}if(!r.ok)throw responseError(r);return r.json();}
async function post(name,body){return fetch("/api/"+name,{method:"POST",headers:{"Content-Type":"application/json"},body:JSON.stringify(body)});}
async function checkedPost(name,body){const epoch=session,r=await post(name,body);if(epoch!==session)throw Error("会话已改变");if(r.status===401){await showLogin();throw Error("需要登录");}if(!r.ok)throw responseError(r);return r;}
const mobileNav=matchMedia("(max-width: 820px)");
function drawer(open){document.body.classList.toggle("nav-open",open);$("sidebar").inert=mobileNav.matches&&!open;$("nav-toggle").setAttribute("aria-expanded",String(open));$("nav-backdrop").hidden=!open;}
$("nav-toggle").onclick=()=>drawer(!document.body.classList.contains("nav-open"));
$("nav-backdrop").onclick=()=>drawer(false);
mobileNav.addEventListener("change",()=>drawer(false));drawer(false);
document.addEventListener("keydown",e=>{if(e.key==="Escape"&&document.body.classList.contains("nav-open"))drawer(false);});
function crumbs(){const nav=$("crumbs");nav.replaceChildren();let current="";const label=currentRoot()?.label||"位置";$("directory-title").textContent=path?basename(path):label;for(const part of [label,...(path?path.split("/"):[])]){if(nav.childNodes.length){nav.append(" / ");current=join(current,part);}const p=current,b=button(part,()=>{if(!busy)load(p);});b.title=part;nav.append(b);}nav.scrollLeft=nav.scrollWidth;}
function renderRoots(){const box=$("roots");box.replaceChildren();for(const r of roots){const b=button(r.label+(r.read_only?" · 只读":""),()=>{if(!busy){drawer(false);load("",r.id);}},"location");b.classList.toggle("active",r.id===root&&ready);b.setAttribute("aria-current",r.id===root&&ready?"location":"false");b.title=r.label;b.disabled=busy;box.append(b);}}
function renderFavorites(){const box=$("favorites");box.replaceChildren();for(const f of favorites.filter(f=>roots.some(r=>r.id===f.root))){const label=(roots.find(r=>r.id===f.root)?.label||f.root)+" / "+(f.path||"");const b=button(label,()=>{if(!busy){drawer(false);load(f.path,f.root);}},"location");b.title=label;b.classList.toggle("active",ready&&f.root===root&&f.path===path);b.disabled=busy;box.append(b);}if(!box.childElementCount)box.append(element("p","暂无收藏","side-empty"));}
async function refreshFavorites(){favorites=await getJSON("/api/favorites");renderFavorites();selection();}
const naturalOrder=new Intl.Collator(undefined,{numeric:true});
const nameOrder=new Intl.Collator();
let displayed=[],displayedByPath=new Map(),rowControls=new Map(),lastLock=null;
function sortEntries(){
  const q=$("search").value.toLowerCase(),sort=$("sort").value,dir=sortDescending?-1:1;
  const data=searchResults||entries.filter(x=>x.name.toLowerCase().includes(q));
  return [...data].sort((a,b)=>Number(b.kind==="directory")-Number(a.kind==="directory")||
    (sort==="name"?naturalOrder.compare(a.name,b.name):(a[sort]||0)-(b[sort]||0)||nameOrder.compare(a.name,b.name))*dir);
}
function updateSelected(next){
  for(const key of selected)if(!next.has(key))markSelected(key,false);
  for(const key of next)if(!selected.has(key))markSelected(key,true);
  selected=next;selection();
}
function markSelected(key,on){const control=rowControls.get(key);if(control){control.check.checked=on;control.row.classList.toggle("selected",on);}}

// Row menus always operate on exactly one item; batch selection remains separate.
let menuTarget=null;
const rowActions=[["rename","重命名"],["copy","复制到…"],["move","移动到…"],["archive","压缩"],["extract","解压"],["share","分享"],["delete","删除"]];
function closeFileMenu(restoreFocus=false){
  const target=menuTarget;menuTarget=null;const menu=$("file-menu");menu.hidden=true;menu.replaceChildren();
  if(target){target.trigger.setAttribute("aria-expanded","false");if(restoreFocus&&target.trigger.isConnected&&!target.trigger.disabled)target.trigger.focus({preventScroll:true});}
}
function canRowAction(id,e){
  if(blocked())return false;
  const writable=!currentRoot()?.read_only;
  if(id==="copy")return roots.some(r=>!r.read_only);
  if(id==="download")return e.kind==="file";
  if(id==="share")return sharingEnabled()&&e.kind==="file";
  if(id==="extract")return writable&&e.kind==="file"&&e.full.toLowerCase().endsWith(".zip");
  return writable;
}
function showFileMenu(e,trigger,x,y){
  if(blocked()||!trigger.isConnected)return;
  if(menuTarget?.trigger===trigger&&x===undefined){closeFileMenu(true);return;}
  closeFileMenu();
  const c=context(),menu=$("file-menu"),rect=trigger.getBoundingClientRect();
  menuTarget={trigger,scrollTop:$("file-region").scrollTop,scrollLeft:$("file-region").scrollLeft};trigger.setAttribute("aria-expanded","true");
  const title=element("div",e.name,"file-menu-title");title.title=e.full;menu.append(title);
  const actions=e.kind==="file"?[["download","下载"],...rowActions]:rowActions;
  for(const [id,label] of actions){
    if((id==="share"&&(!sharingEnabled()||e.kind!=="file"))||(id==="extract"&&!(e.kind==="file"&&e.full.toLowerCase().endsWith(".zip"))))continue;
    const item=button(label,()=>{
      if(!menuTarget||!sameContext(c)||!canRowAction(id,e)||!displayedByPath.has(e.full)){closeFileMenu();return;}
      closeFileMenu();
      if(id==="download"){const a=element("a");a.href=api("download",e.full,{root:c.root});document.body.append(a);a.click();a.remove();return;}
      updateSelected(new Set([e.full]));$(id).click();
    },id==="delete"?"danger":"");
    item.setAttribute("role","menuitem");item.disabled=!canRowAction(id,e);menu.append(item);
  }
  menu.hidden=false;menu.style.left="0px";menu.style.top="0px";const w=menu.offsetWidth,h=menu.offsetHeight;
  const left=x===undefined?rect.right-w:x,top=y===undefined?(rect.bottom+h+8<=innerHeight?rect.bottom+4:rect.top-h-4):y;
  menu.style.left=Math.max(8,Math.min(left,innerWidth-w-8))+"px";
  menu.style.top=Math.max(8,Math.min(top,innerHeight-h-8))+"px";
  menu.querySelector("button:not(:disabled)")?.focus({preventScroll:true});
}
document.addEventListener("pointerdown",e=>{if(menuTarget&&!$("file-menu").contains(e.target)&&!menuTarget.trigger.contains(e.target))closeFileMenu();});
document.addEventListener("keydown",e=>{
  if(!menuTarget)return;
  if(e.key==="Escape"){e.preventDefault();e.stopPropagation();closeFileMenu(true);return;}
  if(e.key==="Tab"){closeFileMenu(true);return;}
  if(["ArrowDown","ArrowUp","Home","End"].includes(e.key)){
    e.preventDefault();const items=[...$("file-menu").querySelectorAll("button:not(:disabled)")];if(!items.length)return;
    const i=items.indexOf(document.activeElement),n=items.length,next=e.key==="Home"?0:e.key==="End"?n-1:e.key==="ArrowDown"?(i+1+n)%n:(i<0?n-1:(i-1+n)%n);items[next].focus({preventScroll:true});
  }
},true);
$("file-region").addEventListener("scroll",()=>{const r=$("file-region");if(menuTarget&&(r.scrollTop!==menuTarget.scrollTop||r.scrollLeft!==menuTarget.scrollLeft))closeFileMenu();});
window.addEventListener("resize",()=>closeFileMenu());
function selection(){
  const lock=blocked(),ro=lock||currentRoot()?.read_only,count=selected.size,single=count===1?displayedByPath.get(selected.values().next().value):null;
  if(lock&&menuTarget)closeFileMenu();
  for(const b of document.querySelectorAll("#roots button,#favorites button,#crumbs button"))b.disabled=busy;
  for(const id of ["mkdir","upload"])$(id).disabled=ro;
  for(const id of ["move","delete","archive"])$(id).disabled=ro||!count;
  $("copy").disabled=lock||!count||!roots.some(r=>!r.read_only);
  $("share").hidden=!sharingEnabled();$("shares").hidden=!sharingEnabled();
  $("share").disabled=lock||!sharingEnabled()||single?.kind!=="file";
  $("extract").disabled=ro||single?.kind!=="file"||!single.full.toLowerCase().endsWith(".zip");
  $("rename").disabled=ro||!single;
  $("favorite").disabled=lock||!currentRoot();
  const saved=favorites.some(f=>f.root===root&&f.path===path);
  $("favorite").textContent=saved?"取消收藏":"收藏目录";$("favorite").setAttribute("aria-pressed",String(saved));
  for(const id of ["select-all","grid-select-all"]){const all=$(id);all.disabled=lock||!displayed.length;all.checked=displayed.length>0&&count===displayed.length;all.indeterminate=count>0&&!all.checked;}
  for(const id of ["view-list","view-grid"])$(id).disabled=busy||loading||searching;
  $("normal-tools").hidden=count>0;$("selection-tools").hidden=!count;$("selected-count").textContent="已选 "+count+" 项";
  $("clear-selection").disabled=busy;$("deep-search").disabled=busy||loading||!ready;$("refresh").disabled=busy||!currentRoot();$("clear-search").disabled=busy;
  $("search").disabled=busy||loading||!ready;
  $("logout").disabled=busy;$("settings").disabled=busy;$("shares").disabled=busy;
  $("file-count").textContent=displayed.length+" 个项目"+(searchResults?" · 递归搜索":"")+(currentRoot()?.read_only?" · 只读":"");
  $("file-region").setAttribute("aria-busy",String(loading||searching||busy));
  if(lastLock!==lock){for(const {check,name,trigger} of rowControls.values()){check.disabled=lock;if(name)name.disabled=lock;trigger.disabled=lock;}lastLock=lock;}
  for(const b of document.querySelectorAll(".column-sort")){b.setAttribute("aria-pressed",String(b.dataset.sort===$("sort").value));b.textContent=({name:"名称",size:"大小",modified:"修改时间"})[b.dataset.sort]+(b.dataset.sort===$("sort").value?(sortDescending?" ↓":" ↑"):"");}
}
function emptyState(data){const state=$("empty-state");state.hidden=!!data.length&&ready&&!loading;let title="",detail="";
  if(loading){title="正在读取目录";detail="请稍候";}
  else if(!ready){title=retryTarget?"无法读取目录":"没有可访问的位置";detail=retryTarget?"检查目录或网络后重试。":"请联系管理员配置可访问的位置。";}
  else if(searchResults||$("search").value){title="没有匹配的文件";detail="试试其他搜索词。";}
  else{title="此目录为空";detail=currentRoot()?.read_only?"此位置为只读。":"可以新建目录或上传文件。";}
  $("empty-title").textContent=title;$("empty-detail").textContent=detail;$("retry").hidden=!retryTarget||loading;state.hidden=state.hidden||(!me&&!loading);
}
// Fixed, local SVG symbols: suffix affects appearance only, never file permissions.
const fileTypes=[
  ["image","图片","jpg jpeg png gif webp avif bmp ico svg heic heif tif tiff raw dng"],
  ["video","视频","mp4 m4v mkv mov webm avi wmv flv mpg mpeg m2ts rmvb 3gp"],
  ["audio","音频","mp3 flac wav m4a aac ogg opus wma aiff alac ape dsf"],
  ["book","电子书","epub mobi azw azw3 fb2 cbz cbr"],
  ["pdf","PDF 文档","pdf"],
  ["document","文档","txt md markdown rst log doc docx odt rtf pages ppt pptx odp"],
  ["data","表格或数据","csv tsv xls xlsx ods numbers json jsonl yaml yml toml"],
  ["archive","压缩包","zip 7z rar tar gz bz2 xz zst tgz tbz tbz2 txz"],
  ["code","代码或配置","rs go py js jsx mjs cjs ts tsx html htm css scss less sh bash zsh fish ini conf cfg xml c h cpp hpp java kt swift php rb sql lua vue svelte"],
  ["application","程序或安装包","apk ipa exe msi dmg pkg deb rpm appimage bin wasm"],
];
const suffixTypes=new Map(fileTypes.flatMap(([type,label,exts])=>exts.split(" ").map(ext=>[ext,{type,label}])));
const iconPaths={
  directory:"M3 7V5a2 2 0 0 1 2-2h5l2 3h7a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V7Z M3 9h18",
  file:"M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z M14 2v6h6",
  image:"M3 5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z M3 16l5-5 4 4 3-3 6 6 M14 7h.01",
  video:"M3 5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z M10 8l6 4-6 4Z M3 8h3 M3 16h3 M18 8h3 M18 16h3",
  audio:"M9 18V5l12-3v13 M9 18a3 2 0 1 1-3-2 3 2 0 0 1 3 2Z M21 15a3 2 0 1 1-3-2 3 2 0 0 1 3 2Z M9 9l12-3",
  book:"M12 5C9 2 5 2 2 3v16c4-1 7-1 10 2 3-3 6-3 10-2V3c-3-1-7-1-10 2Z M12 5v16 M5 7l4 1 M15 8l4-1",
  pdf:"M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z M14 2v6h6 M7 17c3-1 6-6 5-7-2-1-2 7 4 7 3 0 1-3-2-2-3 0-8 1-7 2Z",
  document:"M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z M14 2v6h6 M8 12h8 M8 16h8",
  data:"M3 5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z M3 9h18 M3 15h18 M9 9v12 M15 9v12",
  archive:"M4 7h16v14H4Z M3 3h18v4H3Z M12 7v2 M10 9h2 M12 11h2 M10 13h2 M12 15v4h3v-4Z",
  code:"M8 6l-6 6 6 6 M16 6l6 6-6 6 M14 3l-4 18",
  application:"M4 4h16v16H4Z M4 9h16 M7 6.5h.01 M10 6.5h.01 M8 13l3 3-3 3 M13 19h4",
  symlink:"M10 13a4 4 0 0 0 6 0l4-4a4 4 0 0 0-6-6l-2 2 M14 11a4 4 0 0 0-6 0l-4 4a4 4 0 0 0 6 6l2-2",
  other:"M12 3l9 5v8l-9 5-9-5V8Z M3 8l9 5 9-5 M12 13v8"
};
function fileIcon(e){
  const suffix=extension(e.name);
  const info=e.kind==="directory"?{type:"directory",label:"文件夹"}:e.kind==="symlink"?{type:"symlink",label:"符号链接"}:e.kind==="file"?(suffixTypes.get(suffix)||{type:"file",label:"文件"}):{type:"other",label:"其他"};
  const wrap=element("span",null,"file-icon icon-"+info.type);
  wrap.setAttribute("role","img");wrap.setAttribute("aria-label",info.label);wrap.title=info.label;wrap.dataset.fileType=info.type;
  const ns="http://www.w3.org/2000/svg",svg=document.createElementNS(ns,"svg"),shape=document.createElementNS(ns,"path");
  for(const [key,val] of Object.entries({viewBox:"0 0 24 24",fill:"none",stroke:"currentColor","stroke-width":"1.7","stroke-linecap":"round","stroke-linejoin":"round","aria-hidden":"true",focusable:"false"}))svg.setAttribute(key,val);
  shape.setAttribute("d",iconPaths[info.type]);svg.append(shape);wrap.append(svg);return wrap;
}
let viewMode="list";
try{if(localStorage.getItem("filemint-view")==="grid")viewMode="grid";}catch{}
const extension=p=>{const name=basename(p),dot=name.lastIndexOf(".");return dot>0?name.slice(dot+1).toLowerCase():"";};
const previewMime=p=>{const mime=me?.preview_mimes?.[extension(p)];return typeof mime==="string"?mime:"";};
const isPreviewImage=e=>e.kind==="file"&&previewMime(e.full).startsWith("image/");
let thumbnailView=null,thumbnailBusy=false;
function releaseThumb(item){
  item.controller?.abort();item.controller=null;
  if(item.objectUrl)URL.revokeObjectURL(item.objectUrl);
  item.objectUrl=null;item.img.removeAttribute("src");item.img.hidden=true;item.icon.hidden=false;
}
function clearThumbnailView(){
  if(!thumbnailView)return;
  thumbnailView.observer.disconnect();for(const item of thumbnailView.items.values())releaseThumb(item);
  thumbnailView=null;
}
function newThumbnailView(){
  if(!("IntersectionObserver" in window))return null;
  const state={items:new Map(),pending:new Set(),observer:null};
  state.observer=new IntersectionObserver(records=>{
    if(thumbnailView!==state)return;
    for(const record of records){
      const item=state.items.get(record.target);if(!item)continue;
      item.visible=record.isIntersecting;
      if(item.visible&&!item.objectUrl&&!item.controller&&!item.failed)state.pending.add(item);
      else if(!item.visible){state.pending.delete(item);releaseThumb(item);}
    }
    pumpThumbnails();
  },{root:$("file-region"),rootMargin:"200px"});
  return state;
}
async function pumpThumbnails(){
  if(thumbnailBusy||!thumbnailView)return;
  const state=thumbnailView,item=state.pending.values().next().value;if(!item)return;
  state.pending.delete(item);if(!item.visible||item.objectUrl||item.failed){pumpThumbnails();return;}
  thumbnailBusy=true;const controller=new AbortController();item.controller=controller;
  try{
    const response=await fetch(item.url,{signal:controller.signal});
    if(response.status===429&&item.retries<4){
      item.retries++;
      const retryAfter=Number(response.headers.get("Retry-After"));
      const delay=retryAfter>0?Math.min(5000,retryAfter*1000):250*item.retries;
      await new Promise(resolve=>setTimeout(resolve,delay));
      if(thumbnailView===state&&state.items.has(item.media)&&item.visible&&!controller.signal.aborted)state.pending.add(item);
      return;
    }
    if(thumbnailView!==state||controller.signal.aborted||!state.items.has(item.media))return;
    if(!response.ok||response.headers.get("content-type")?.split(";")[0]!=="image/jpeg"){item.failed=true;return;}
    const blob=await response.blob();
    if(thumbnailView!==state||!item.visible||controller.signal.aborted)return;
    if(blob.size>512*1024){item.failed=true;return;}
    item.objectUrl=URL.createObjectURL(blob);item.img.src=item.objectUrl;
  }catch(e){if(e.name!=="AbortError")item.failed=true;}
  finally{
    if(item.controller===controller)item.controller=null;
    thumbnailBusy=false;
    // Visibility can change while a cancellation is being processed.
    if(thumbnailView===state&&state.items.has(item.media)&&item.visible&&!item.objectUrl&&!item.failed&&controller.signal.aborted)state.pending.add(item);
    pumpThumbnails();
  }
}
function tileMedia(e){
  const media=element("span",null,"tile-media"),icon=fileIcon(e);media.append(icon);
  if(thumbnailView&&e.kind==="file"&&me.thumbnail_exts?.includes(extension(e.full))&&(e.size==null||e.size<=24*1024*1024)){
    const img=element("img");img.alt="";img.hidden=true;img.decoding="async";media.append(img);
    const item={media,img,icon,visible:false,failed:false,retries:0,controller:null,objectUrl:null,url:api("thumbnail",e.full,{root})};
    img.onload=()=>{if(item.objectUrl&&item.visible){img.hidden=false;icon.hidden=true;}};
    img.onerror=()=>{if(item.objectUrl){item.failed=true;releaseThumb(item);}};
    thumbnailView.items.set(media,item);thumbnailView.observer.observe(media);
  }
  return media;
}
function setViewMode(mode){
  if(mode===viewMode||busy||loading||searching)return;
  viewMode=mode;try{localStorage.setItem("filemint-view",mode);}catch{}
  $("file-region").scrollTop=0;render();
}
$("view-list").onclick=()=>setViewMode("list");$("view-grid").onclick=()=>setViewMode("grid");
let renderScope=null;
function sameEntry(a,b){
  return a===b||(a.etag!=null&&b.etag!=null&&a.etag===b.etag&&a.name===b.name&&a.kind===b.kind&&a.size===b.size&&a.modified===b.modified);
}
function removeRow(control){
  const media=control.media,item=thumbnailView?.items.get(media);
  if(item){
    thumbnailView.observer.unobserve(media);thumbnailView.pending.delete(item);
    thumbnailView.items.delete(media);item.visible=false;releaseThumb(item);
  }
  control.row.remove();
}
function render(){
  closeFileMenu();
  const data=sortEntries(),tbody=$("entries"),grid=$("file-grid"),isGrid=viewMode==="grid",container=isGrid?grid:tbody;
  const scope=JSON.stringify([session,view,root,path,viewMode,ready,!!me]);
  if(renderScope!==scope){
    clearThumbnailView();tbody.replaceChildren();grid.replaceChildren();rowControls=new Map();lastLock=null;
    renderScope=scope;
    if(isGrid&&ready&&me)thumbnailView=newThumbnailView();
  }
  $("file-table").hidden=isGrid;$("grid-head").hidden=!isGrid;grid.hidden=!isGrid;
  $("view-list").setAttribute("aria-pressed",String(!isGrid));$("view-grid").setAttribute("aria-pressed",String(isGrid));
  displayed=data;displayedByPath=new Map(data.map(e=>[e.full,e]));
  $("clear-search").hidden=!searchResults&&!searching;
  for(const [key,control] of rowControls){
    const e=displayedByPath.get(key);
    if(!e||!sameEntry(control.entry,e)){removeRow(control);rowControls.delete(key);}
  }
  let cursor=container.firstElementChild;
  for(const e of data){
    const existing=rowControls.get(e.full);
    if(existing){
      existing.check.checked=selected.has(e.full);existing.row.classList.toggle("selected",existing.check.checked);
      if(existing.row!==cursor)container.insertBefore(existing.row,cursor);
      cursor=existing.row.nextElementSibling;
      continue;
    }
    const row=element(isGrid?"article":"tr",null,isGrid?"file-tile":null),check=element("input");check.type="checkbox";check.setAttribute("aria-label","选择 "+e.name);check.checked=selected.has(e.full);
    check.onchange=()=>{if(blocked())return;check.checked?selected.add(e.full):selected.delete(e.full);markSelected(e.full,check.checked);selection();};
    let name=null,media=null;
    const openable=e.kind==="directory"||e.kind==="file";
    if(openable){name=button(isGrid?null:e.name,()=>{if(!blocked())e.kind==="directory"?load(e.full):preview(e);},isGrid?"tile-open":"name");name.title=e.full;}
    const trigger=button("⋯",()=>showFileMenu(e,trigger),"row-action");
    trigger.setAttribute("aria-label","操作 "+e.name);trigger.setAttribute("aria-haspopup","menu");trigger.setAttribute("aria-expanded","false");trigger.title="文件操作";
    if(isGrid){
      const head=element("div",null,"tile-head");head.append(check,trigger);
      const content=name||element("div",null,"tile-open");
      if(name)name.setAttribute("aria-label",e.name);
      const label=element("span",e.name,"tile-name");label.title=e.full;
      media=tileMedia(e);content.append(media,label);
      row.append(head,content,element("span",e.kind==="file"&&e.size!=null?size(e.size):e.kind==="directory"?"文件夹":"—","tile-size"));
    }else{
      row.insertCell().append(check);
      const cell=element("div",null,"file-cell");cell.append(fileIcon(e));
      if(name)cell.append(name);else{const label=element("span",e.name,"file-label");label.title=e.full;cell.append(label);}
      row.insertCell().append(cell);row.insertCell().textContent=e.kind==="file"&&e.size!=null?size(e.size):"—";
      row.insertCell().textContent=e.modified==null?"—":new Date(e.modified*1000).toLocaleString();row.insertCell().append(trigger);
    }
    row.addEventListener("contextmenu",ev=>{if(blocked())return;ev.preventDefault();showFileMenu(e,trigger,ev.clientX,ev.clientY);});
    row.addEventListener("keydown",ev=>{if(ev.key==="ContextMenu"||(ev.shiftKey&&ev.key==="F10")){if(blocked())return;ev.preventDefault();showFileMenu(e,trigger);}});
    const lock=blocked();check.disabled=lock;if(name)name.disabled=lock;trigger.disabled=lock;
    rowControls.set(e.full,{row,check,name,trigger,entry:e,media});row.classList.toggle("selected",check.checked);
    container.insertBefore(row,cursor);cursor=row.nextElementSibling;
  }
  emptyState(data);selection();
}
function cancelSearch(){searchRequest?.abort();searchRequest=null;searching=false;}
async function load(p,r=root){
  if(!me||!roots.some(x=>x.id===r))return false;
  request?.abort();cancelSearch();const controller=new AbortController(),epoch=session;request=controller;
  view++;loading=true;ready=false;retryTarget={root:r,path:p};selected.clear();entries=[];searchResults=null;$("search").value="";message("正在读取…");render();
  try{const data=await getJSON(api("files",p,{root:r}),{signal:controller.signal});if(request!==controller||epoch!==session)return false;
    root=r;path=p;entries=data.map(x=>({...x,full:join(p,x.name)}));ready=true;retryTarget=null;message("");return true;
  }catch(e){if(e.name!=="AbortError"&&request===controller&&epoch===session)message(e.message);return false;}
  finally{if(request===controller&&epoch===session){loading=false;crumbs();renderRoots();renderFavorites();render();}}
}
$("retry").onclick=()=>{if(!busy&&retryTarget)load(retryTarget.path,retryTarget.root);};
async function start(){const epoch=session;try{const user=await getJSON("/api/me");if(epoch!==session)return;capabilityEpoch++;me=user;applySharing(user.sharing_enabled===true);$("settings").hidden=!me.admin;$("account-name").textContent=me.name;
  const available=await getJSON("/api/roots");if(epoch!==session)return;roots=available;const next=roots.some(x=>x.id===root)?root:roots[0]?.id;const p=next===root?path:"";ready=false;selected.clear();entries=[];searchResults=null;renderRoots();crumbs();render();
  await refreshFavorites();if(epoch!==session)return;if(!next){message("没有可访问的位置");return;}await load(p,next);
}catch(e){if(epoch===session)message(e.message);}}
async function showLogin(){
  if(loginRequest)return loginRequest;
  session++;view++;request?.abort();cancelSearch();loading=false;busy=false;ready=false;retryTarget=null;me=null;roots=[];favorites=[];entries=[];searchResults=null;selected.clear();path="";root="local";drawer(false);
  for(const id of ["operation-dialog","transfer-dialog"]){const d=$(id);if(d.open)d.dispatchEvent(new Event("cancel",{cancelable:true}));}
  for(const id of ["settings-dialog","shares-dialog"]){const d=$(id);if(d.open)d.close();}
  if($("preview-dialog").open&&!editor?.dirty)$("preview-dialog").close();
  if(editor?.dirty){editor.save.disabled=true;editor.status.textContent="会话已失效，请复制未保存的内容；重新登录后重新打开文件。";}
  $("settings").hidden=true;$("account-name").textContent="";$("search").value="";$("upload-panel").hidden=true;$("upload-panel-open").hidden=true;$("upload-items").replaceChildren();crumbs();renderRoots();renderFavorites();render();
  loginRequest=(async()=>{try{const r=await fetch("/api/setup");setupMode=r.ok&&await r.json();}catch{setupMode=false;}$("login-name-field").hidden=setupMode;const remoteSetup=setupMode&&location.protocol==="https:";$("login-submit").disabled=remoteSetup;if(remoteSetup)$("login-status").textContent="首次初始化仅允许本机或已配置的局域网访问。";$("login-title").textContent=setupMode?"设置管理员密码":"FileMint 登录";$("login-submit").textContent=setupMode?"创建账户":"登录";$("password").minLength=setupMode?6:0;$("password").autocomplete=setupMode?"new-password":"current-password";if(!$("login-dialog").open)$("login-dialog").showModal();})();try{await loginRequest;}finally{loginRequest=null;}
}
$("login-form").onsubmit=async e=>{e.preventDefault();const field=$("password"),value=field.value,submit=$("login-submit");submit.disabled=true;try{if(setupMode){if([...value].length<6){$("login-status").textContent="至少 6 个字符";return;}const r=await post("setup",{password:value});if(!r.ok){$("login-status").textContent=r.status===400?"至少 6 个字符":"设置失败";return;}setupMode=false;$("username").value="admin";}const r=await post("login",{username:$("username").value||"admin",password:value});field.value="";if(!r.ok){$("login-status").textContent=r.status===429?"请稍后重试":"登录失败";await showLogin();return;}$("login-status").textContent="";$("login-dialog").close();await start();}catch{$("login-status").textContent="连接失败";}finally{submit.disabled=setupMode&&location.protocol==="https:";}};
$("login-dialog").addEventListener("cancel",e=>e.preventDefault());
$("logout").onclick=async()=>{if(busy)return;try{const r=await post("logout",{});if(r.ok||r.status===401)await showLogin();else message("退出失败");}catch(e){message(e.message);}};
const validName=n=>n&&n!=="."&&n!==".."&&!n.includes("/")&&!n.includes("\\");
function ask(title,label,value="",help="",validate=null,confirmOnly=false){return new Promise(resolve=>{
  const d=$("operation-dialog"),f=$("operation-form"),input=$("operation-value"),submit=f.querySelector("button[type=submit]");if(d.open){resolve(null);return;}
  $("operation-title").textContent=title;$("operation-label").textContent=label;$("operation-label").hidden=confirmOnly;input.hidden=confirmOnly;input.required=!confirmOnly;input.value=value;$("operation-help").textContent=help;$("operation-error").textContent="";submit.textContent=confirmOnly?"确认":"确定";submit.classList.toggle("danger",confirmOnly);
  const done=v=>{f.onsubmit=null;d.oncancel=null;$("operation-cancel").onclick=null;d.close();resolve(v);};
  f.onsubmit=e=>{e.preventDefault();const v=confirmOnly?true:input.value;if(validate&&!validate(v)){$("operation-error").textContent="请输入有效的"+label;return;}done(v);};
  d.oncancel=e=>{e.preventDefault();done(null);};$("operation-cancel").onclick=()=>done(null);d.showModal();
});}
const confirmAction=(title,detail)=>ask(title,"","",detail,null,true);
async function task(work,c=context()){
  if(blocked()||!sameContext(c))return;
  busy=true;selection();message("正在处理…");let result="";
  try{result=await work(c)||"操作完成";}catch(e){result=e.message;}
  finally{if(c.session===session){const refreshed=await load(c.path,c.root);if(c.session===session){busy=false;selection();message(result+(refreshed?"":"；目录刷新失败，请重试"));}}}
}
$("mkdir").onclick=async()=>{const c=context(),name=await ask("新建目录","目录名称","","",validName);if(name===null)return;task(async()=>{await checkedPost("mkdir",{root:c.root,path:join(c.path,name)});},c);};
$("upload").onclick=()=>{if(!blocked())$("file-input").click();};
$("upload-panel-close").onclick=()=>{$("upload-panel").hidden=true;$("upload-panel-open").hidden=false;};
$("upload-panel-open").onclick=()=>{$("upload-panel").hidden=false;$("upload-panel-open").hidden=true;};
function uploadRow(f){const row=element("div",null,"upload-item"),name=element("span",f.name),state=element("span","等待"),progress=element("progress"),note=element("span","","upload-note");name.title=f.name;progress.max=f.size||1;progress.value=0;row.append(name,state,progress,note);$("upload-items").append(row);return {state,progress,note};}
$("file-input").onchange=()=>{const files=[...$("file-input").files];$("file-input").value="";if(!files.length||blocked())return;const c=context();$("upload-items").replaceChildren();$("upload-panel").hidden=false;$("upload-panel-open").hidden=true;const rows=files.map(uploadRow);
  task(async()=>{let ok=0,failed=0;for(let i=0;i<files.length;i++){if(c.session!==session)break;const f=files[i],row=rows[i];row.state.textContent="上传中";try{if(f.size>=8*1024*1024){await resumable(f,c,row);}else{row.progress.removeAttribute("value");const r=await fetch(api("upload",join(c.path,f.name),{root:c.root}),{method:"POST",body:f});if(r.status===401){await showLogin();throw Error("需要登录");}if(!r.ok)throw responseError(r);}row.progress.value=row.progress.max;row.state.textContent="已完成";ok++;}catch(e){row.progress.value=0;row.state.textContent="失败";row.note.textContent=e.message;failed++;}}return "上传成功 "+ok+" 个"+(failed?"；失败 "+failed+" 个（见上传任务）":"");},c);
};
async function resumable(f,c,row){
  const sample=new Uint8Array(await new Blob([f.slice(0,65536),f.slice(Math.max(0,f.size-65536))]).arrayBuffer());
  const hash=crypto.subtle?Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256",sample)),b=>b.toString(16).padStart(2,"0")).join(""):"local";
  const tag=f.size+":"+f.lastModified+":"+hash,reply=await checkedPost("uploads",{root:c.root,path:join(c.path,f.name),total:f.size,tag});let progress=await reply.json();
  if(progress.offset>0&&!progress.done&&!await confirmAction("继续上传",f.name+"（已上传 "+size(progress.offset)+"）？"))throw Error("已保留断点");
  while(!progress.done){if(c.session!==session)throw Error("会话已改变");row.progress.value=progress.offset;row.state.textContent=Math.floor(progress.offset/f.size*100)+"%";
    const chunk=f.slice(progress.offset,Math.min(f.size,progress.offset+4*1024*1024)),r=await fetch("/api/uploads/"+encodeURIComponent(progress.id)+"?offset="+progress.offset,{method:"PATCH",body:chunk});
    if(r.status===401){await showLogin();throw Error("需要登录");}if(!r.ok)throw Error("上传中断 ("+r.status+")，重新选择同一文件可续传");progress=await r.json();
  }
}
function perform(operation,items,c=context(),targetRoot=c.root){
  task(async()=>{let ok=0,fail=[],done=0;for(let i=0;i<items.length;i+=100){const batch=items.slice(i,i+100);try{const r=await checkedPost("batch",{root:c.root,target_root:targetRoot,operation,items:batch});const results=await r.json();if(!Array.isArray(results)||results.length!==batch.length)throw Error("回执不完整");ok+=results.filter(x=>x.status===200).length;fail.push(...results.filter(x=>x.status!==200));done+=batch.length;}catch(e){return "已确认成功 "+ok+" 项，失败 "+fail.length+" 项；本批 "+batch.length+" 项结果未确认："+e.message+"；未提交 "+(items.length-i-batch.length)+" 项。请检查实际目录，不会自动重试。";}if(c.session!==session)break;}
    return "成功 "+ok+" 项"+(fail.length?"；失败 "+fail.length+" 项："+fail.map(x=>x.path+" ("+x.message+")").join("、"):"")+(done<items.length?"；未提交 "+(items.length-done)+" 项":"");},c);
}
$("rename").onclick=async()=>{const c=context(),source=[...selected][0];if(!source)return;const name=await ask("重命名","新名称",basename(source),"",validName);if(name===null||name===basename(source))return;perform("move",[{path:source,target:join(parent(source),name)}],c);};
function askTransfer(operation,c){return new Promise(resolve=>{
  const d=$("transfer-dialog"),form=$("transfer-form"),select=$("transfer-root"),submit=form.querySelector("button[type=submit]"),list=$("transfer-folders");let dest="",controller=null,valid=false;
  $("transfer-title").textContent=operation==="copy"?"复制到":"移动到";select.replaceChildren();for(const r of roots.filter(r=>!r.read_only)){const o=element("option",r.label);o.value=r.id;select.append(o);}if([...select.options].some(o=>o.value===c.root))select.value=c.root;
  const done=v=>{controller?.abort();controller=null;form.onsubmit=null;d.oncancel=null;d.close();resolve(v);};
  async function browse(p){controller?.abort();const active=new AbortController();controller=active;valid=false;submit.disabled=true;list.replaceChildren(element("p","正在读取…"));$("transfer-status").textContent="不会覆盖同名项目。";try{const data=await getJSON(api("files",p,{root:select.value}),{signal:active.signal});if(controller!==active||!d.open)return;dest=p;$("transfer-path").textContent="/"+dest;$("transfer-up").disabled=!dest;list.replaceChildren();const folders=data.filter(e=>e.kind==="directory").sort((a,b)=>a.name.localeCompare(b.name,undefined,{numeric:true}));for(const f of folders)list.append(button(f.name,()=>browse(join(dest,f.name))));if(!folders.length)list.append(element("p","没有子目录"));valid=true;submit.disabled=false;}catch(e){if(controller===active&&e.name!=="AbortError"){list.replaceChildren(element("p",e.message),button("重试",()=>browse(p)));$("transfer-up").disabled=false;}}}
  select.onchange=()=>{dest="";browse("");};$("transfer-up").onclick=()=>browse(parent(dest));
  form.onsubmit=e=>{e.preventDefault();if(valid&&sameContext(c))done({root:select.value,path:dest});};d.oncancel=e=>{e.preventDefault();done(null);};$("transfer-cancel").onclick=()=>done(null);d.showModal();browse(select.value===c.root?c.path:"");
});}
for(const operation of ["copy","move"]){$(operation).onclick=async()=>{const c=context(),paths=[...selected],dest=await askTransfer(operation,c);if(!dest)return;if(dest.root===c.root&&paths.some(p=>join(dest.path,basename(p))===p)){message("目标包含源文件所在目录，请选择其他目录。");return;}perform(operation,paths.map(p=>({path:p,target:join(dest.path,basename(p))})),c,dest.root);};}
$("delete").onclick=async()=>{const c=context(),items=[...selected].map(p=>({path:p}));if(items.length&&await confirmAction("永久删除 "+items.length+" 项","目录内所有文件将一并删除，无法撤销。"))perform("delete",items,c);};
$("deep-search").onclick=async()=>{const q=$("search").value.trim();if(!q||busy||loading||!ready)return;cancelSearch();const controller=new AbortController(),c=context();searchRequest=controller;searching=true;selected.clear();searchResults=null;message("正在递归搜索…");render();try{const data=await getJSON(api("search",c.path,{q,root:c.root}),{signal:controller.signal});if(searchRequest!==controller||!sameContext(c)||$("search").value.trim()!==q)return;searchResults=data.map(x=>({name:x.path,full:x.path,kind:x.kind}));message("递归搜索最多显示 500 条");}catch(e){if(searchRequest===controller&&e.name!=="AbortError")message(e.message);}finally{if(searchRequest===controller){searchRequest=null;searching=false;render();}}};
$("clear-search").onclick=()=>{if(!busy){cancelSearch();searchResults=null;selected.clear();$("search").value="";message("");render();}};
$("refresh").onclick=()=>{if(!busy){refreshSharing();const t=retryTarget||{root,path};load(t.path,t.root);}};
$("search").oninput=()=>{if(busy||loading)return;cancelSearch();selected.clear();searchResults=null;message("");render();};
$("sort").onchange=()=>{sortDescending=$("sort").value!=="name";render();};for(const b of document.querySelectorAll(".column-sort"))b.onclick=()=>{if($("sort").value===b.dataset.sort)sortDescending=!sortDescending;else{$("sort").value=b.dataset.sort;sortDescending=b.dataset.sort!=="name";}render();};
for(const id of ["select-all","grid-select-all"])$(id).onchange=e=>{if(blocked())return;updateSelected(new Set(e.target.checked?displayedByPath.keys():[]));};
$("clear-selection").onclick=()=>{if(!busy)updateSelected(new Set());};
let gallery=null;
function openGallery(e){
  const images=displayed.filter(isPreviewImage),index=images.findIndex(item=>item.full===e.full);
  if(index<0)return;
  gallery={images,index,c:context(),zoom:1,resize:null};
  editor=null;previewEpoch++;$("preview-dialog").showModal();drawGallery();
}
function drawGallery(){
  const g=gallery;if(!g||!sameContext(g.c)||!$("preview-dialog").open)return;
  const e=g.images[g.index],body=$("preview-body");g.zoom=1;
  $("preview-title").textContent=e.name;
  const download=element("a","下载原文件");download.href=api("download",e.full,{root:g.c.root});
  const previous=button("上一张",()=>stepGallery(-1)),next=button("下一张",()=>stepGallery(1));
  previous.disabled=g.index===0;next.disabled=g.index===g.images.length-1;
  const count=element("span",(g.index+1)+" / "+g.images.length,"gallery-count");
  const minus=button("−",()=>zoomGallery(-1)),plus=button("+",()=>zoomGallery(1)),fit=button("适应",()=>zoomGallery(0));
  minus.setAttribute("aria-label","缩小图片");plus.setAttribute("aria-label","放大图片");
  const tools=element("div",null,"preview-tools gallery-tools");tools.append(previous,count,next,minus,fit,plus,download);
  const viewport=element("div",null,"gallery-viewport"),canvas=element("div",null,"gallery-canvas"),img=element("img"),status=element("p","正在加载原图…");
  img.alt=e.name;img.hidden=true;viewport.tabIndex=0;viewport.setAttribute("aria-label","图片预览");canvas.append(img);viewport.append(canvas);body.replaceChildren(tools,viewport,status);viewport.focus({preventScroll:true});
  g.resize=()=>{
    if(gallery!==g||!img.naturalWidth)return;
    const scale=Math.min(1,(viewport.clientWidth-12)/img.naturalWidth,(viewport.clientHeight-12)/img.naturalHeight)*g.zoom;
    img.style.width=Math.max(1,Math.floor(img.naturalWidth*scale))+"px";
    img.style.height=Math.max(1,Math.floor(img.naturalHeight*scale))+"px";
    fit.textContent=g.zoom===1?"适应":Math.round(g.zoom*100)+"%";minus.disabled=g.zoom<=1;plus.disabled=g.zoom>=4;
  };
  img.onload=()=>{if(gallery===g&&img.isConnected){img.hidden=false;status.textContent=img.naturalWidth+" × "+img.naturalHeight;g.resize();}};
  img.onerror=()=>{if(gallery===g&&img.isConnected)status.textContent="无法预览原图，请下载原文件。";};
  minus.disabled=true;plus.disabled=false;img.src=api("download",e.full,{root:g.c.root,preview:true});
}
function stepGallery(delta){
  if(!gallery)return;const next=gallery.index+delta;
  if(next>=0&&next<gallery.images.length){gallery.index=next;drawGallery();}
}
function zoomGallery(delta){
  if(!gallery)return;
  gallery.zoom=delta===0?1:Math.max(1,Math.min(4,gallery.zoom*(delta>0?1.5:1/1.5)));
  gallery.resize?.();
}
window.addEventListener("resize",()=>gallery?.resize?.());
$("preview-dialog").addEventListener("keydown",e=>{
  if(!gallery||!$("preview-dialog").open)return;
  if(e.key==="ArrowLeft"||e.key==="ArrowRight"){e.preventDefault();stepGallery(e.key==="ArrowLeft"?-1:1);}
  else if(e.key==="+"||e.key==="="||e.key==="-"){e.preventDefault();zoomGallery(e.key==="-"?-1:1);}
});
async function preview(e){
  if(blocked()||$("preview-dialog").open)return;
  if(isPreviewImage(e)){openGallery(e);return;}
  const c=context(),token=++previewEpoch,mime=previewMime(e.full),url=api("download",e.full,{root:c.root,preview:"true"}),body=$("preview-body");
  editor=null;$("preview-title").textContent=e.name;body.replaceChildren();$("preview-dialog").showModal();
  const download=element("a","下载原文件");download.href=api("download",e.full,{root:c.root});
  const tools=element("div",null,"preview-tools");tools.append(download);body.append(tools);
  if(mime==="application/pdf"){const a=element("a","打开 PDF");a.href=url;a.target="_blank";a.rel="noopener";tools.append(a);}
  else if(mime.startsWith("video/")||mime.startsWith("audio/")){
    const tag=mime.startsWith("video/")?"video":"audio",el=element(tag);el.src=url;el.controls=true;el.onerror=()=>{if(token===previewEpoch)body.append(element("p","无法加载预览，请下载原文件。"));};body.append(el);
  }else if(mime.startsWith("text/plain")){
    if(!currentRoot()?.read_only)tools.append(button("编辑",()=>editText(e,c,token),"primary"));
    const pre=element("pre","读取中…");body.append(pre);try{const r=await fetch(url,{headers:{Range:"bytes=0-262143"}});if(token!==previewEpoch||!$("preview-dialog").open)return;if(r.status===416)pre.textContent="";else if(!r.ok)throw responseError(r);else{pre.textContent=await r.text();if(r.status===206&&token===previewEpoch&&!editor)body.append(element("p","仅预览文件前 256 KiB。"));}}catch(err){pre.textContent=err.message;}
  }else body.append(element("p","暂不支持此格式的预览。"));
}
async function closePreview(){if(editor?.saving)return;if(editor?.dirty&&!await confirmAction("放弃未保存的修改？","关闭后未保存的内容将丢失。"))return;$("preview-dialog").close();}
$("preview-close").onclick=closePreview;
$("preview-dialog").addEventListener("cancel",e=>{e.preventDefault();closePreview();});
$("preview-dialog").addEventListener("close",()=>{if(!$("preview-dialog").open){previewEpoch++;editor=null;gallery=null;$("preview-body").replaceChildren();}});
window.addEventListener("beforeunload",e=>{if(editor?.dirty||busy){e.preventDefault();e.returnValue="";}});
async function editText(e,c,token){
  if(editor||!sameContext(c))return;
  const body=$("preview-body"),editButton=body.querySelector("button");if(editButton)editButton.disabled=true;
  try{
    const url=api("text",e.full,{root:c.root}),doc=await getJSON(url);if(token!==previewEpoch||!$("preview-dialog").open||!sameContext(c))return;
    const area=element("textarea");area.value=doc.text;area.spellcheck=false;area.className="text-editor";
    const status=element("p",""),state={dirty:false,saving:false,saved:doc.text,revision:doc.revision,status,save:null};
    const save=button("保存",async()=>{
      if(state.saving||!state.dirty||c.session!==session)return;const submitted=area.value;state.saving=true;save.disabled=true;area.readOnly=true;status.textContent="正在保存…";
      let saved=false;
      try{await checkedPost("text",{root:c.root,path:e.full,revision:state.revision,text:submitted});saved=true;const fresh=await getJSON(url);if(fresh.text!==submitted){state.revision=null;throw Error("保存后文件被其他操作修改，请重新打开文件。");}state.revision=fresh.revision;state.saved=submitted;state.dirty=false;status.textContent="已保存";}
      catch(err){if(saved)state.revision=null;status.textContent=(saved?"已提交保存，但无法确认当前版本；":"")+err.message+"；请保留编辑内容。";}
      finally{state.saving=false;area.readOnly=false;save.disabled=!state.dirty||!state.revision||c.session!==session;}
    },"primary");
    state.save=save;save.disabled=true;area.oninput=()=>{state.dirty=area.value!==state.saved;save.disabled=!state.dirty||!state.revision||state.saving||c.session!==session;status.textContent=state.dirty?"有未保存的修改":"";};editor=state;
    const actions=element("div",null,"dialog-actions");actions.append(save);body.replaceChildren(area,actions,status);area.focus();
  }catch(err){if(token===previewEpoch)body.append(element("p",err.message));}finally{if(editButton)editButton.disabled=false;}
}
$("favorite").onclick=async()=>{if(blocked())return;const c=context(),on=!favorites.some(f=>f.root===c.root&&f.path===c.path);busy=true;selection();try{await checkedPost("favorites",{root:c.root,path:c.path,on});await refreshFavorites();if(c.session===session)message(on?"已收藏":"已取消收藏");}catch(e){if(c.session===session)message(e.message);}finally{if(c.session===session){busy=false;selection();}}};
$("archive").onclick=async()=>{const c=context(),paths=[...selected],name=await ask("压缩选中项目","ZIP 文件名","archive.zip","",validName);if(name==null)return;task(async()=>{await checkedPost("archive",{root:c.root,paths,target:join(c.path,name.toLowerCase().endsWith(".zip")?name:name+".zip")});return "压缩完成";},c);};
$("extract").onclick=async()=>{const c=context(),source=[...selected][0];if(!source)return;const name=await ask("解压 ZIP","新目录名称",basename(source).replace(/\.zip$/i,""),"",validName);if(name==null)return;task(async()=>{await checkedPost("extract",{root:c.root,path:source,target:join(c.path,name)});return "解压完成";},c);};
$("share").onclick=async()=>{if(!sharingEnabled())return;const c=context(),source=[...selected][0];if(!source)return;const hours=await ask("分享文件","有效期（小时）","24","1–168 小时",v=>Number.isInteger(Number(v))&&Number(v)>=1&&Number(v)<=168);if(hours==null||!sharingEnabled()||blocked()||!sameContext(c))return;busy=true;selection();
  try{const r=await checkedPost("shares",{root:c.root,path:source,seconds:Number(hours)*3600}),x=await r.json();if(c.session!==session||!sharingEnabled())return;
    const d=$("preview-dialog"),body=$("preview-body");editor=null;previewEpoch++;$("preview-title").textContent="分享链接";body.replaceChildren();const input=element("input");input.readOnly=true;input.value=new URL(x.url,location.origin).href;input.className="share-url";const status=element("p");body.append(element("p","链接仅显示一次，可在分享管理中撤销。"),input,button("复制链接",async()=>{try{if(navigator.clipboard)await navigator.clipboard.writeText(input.value);else{input.select();if(!document.execCommand("copy"))throw Error("copy");}status.textContent="已复制";}catch{input.select();status.textContent="请手动复制已选链接。";}},"primary"),status);d.showModal();
  }catch(e){if(c.session===session)message(e.message);}finally{if(c.session===session){busy=false;selection();}}
};
let sharesEpoch=0;
async function loadShares(){const token=++sharesEpoch,box=$("shares-content");box.replaceChildren(element("p","正在读取…"));try{const data=await getJSON("/api/shares");if(token!==sharesEpoch||!$("shares-dialog").open)return;box.replaceChildren();if(!data.length)box.append(element("p","暂无有效分享"));for(const x of data){const row=element("div",null,"setting-row"),info=element("div");info.append(element("strong",x.path),element("p",x.root+" · "+new Date(x.expires*1000).toLocaleString()));const revoke=button("撤销",async()=>{revoke.disabled=true;try{await checkedPost("shares/revoke",{id:x.id});if(token===sharesEpoch)await loadShares();}catch(e){if(token===sharesEpoch)row.append(element("p",e.message,"error"));}finally{revoke.disabled=false;}},"danger");row.append(info,revoke);box.append(row);}}catch(e){if(token===sharesEpoch)box.replaceChildren(element("p",e.message),button("重试",loadShares));}}
$("shares").onclick=()=>{if(!sharingEnabled())return;drawer(false);if(!$("shares-dialog").open){$("shares-dialog").showModal();loadShares();}};
$("shares-close").onclick=()=>$("shares-dialog").close();$("shares-dialog").addEventListener("close",()=>sharesEpoch++);
function labeled(form,label,input){const l=element("label",label);l.append(input);form.append(l);return input;}
function field(value="",type="text"){const x=element("input");x.type=type;x.value=value;return x;}
let settingsEpoch=0,settingsBusy=false;
const settingsOpen=token=>token===settingsEpoch&&$("settings-dialog").open;
function setStatus(s){$("settings-status").textContent=s;}
function settingsTab(id){const token=++settingsEpoch,box=$("settings-content");for(const b of document.querySelectorAll(".settings-tabs button"))b.setAttribute("aria-selected",String(b.id===id));box.replaceChildren(element("p","正在读取…"));setStatus("");return {token,box};}
let settingsDisabled=[];
function lockSettings(on){settingsBusy=on;if(on){settingsDisabled=[...document.querySelectorAll(".settings-tabs button,#settings-close,#settings-content button")].map(b=>[b,b.disabled]);for(const [b] of settingsDisabled)b.disabled=true;}else{for(const [b,was] of settingsDisabled)b.disabled=was;settingsDisabled=[];}}
async function settingsWrite(token,fn,success){if(settingsBusy||!settingsOpen(token))return;lockSettings(true);setStatus("正在保存…");try{await fn();if(settingsOpen(token))await success();}catch(e){if(settingsOpen(token))setStatus(e.message);}finally{lockSettings(false);}}
function formActions(form,cancel){const row=element("div",null,"dialog-actions"),submit=element("button","保存","primary");submit.type="submit";row.append(button("取消",cancel),submit);form.append(row);}
async function rootsSettings(){const {token,box}=settingsTab("settings-roots");try{const data=await getJSON("/api/settings/roots");if(!settingsOpen(token))return;box.replaceChildren();
  const edit=(r=null)=>{if(!settingsOpen(token))return;const f=element("form",null,"settings-form");f.append(element("h3",r?"编辑位置":"添加位置"));
    const id=labeled(f,"位置 ID",field(r?.id||"")),label=labeled(f,"显示名称",field(r?.label||"")),dir=labeled(f,"服务器绝对路径",field(r?.path||"")),ro=field("","checkbox");ro.checked=!!r?.read_only;labeled(f,"只读",ro);id.required=label.required=dir.required=true;if(r){id.readOnly=true;dir.readOnly=true;}
    formActions(f,rootsSettings);f.onsubmit=e=>{e.preventDefault();settingsWrite(token,async()=>{await checkedPost("settings/roots",{id:id.value,label:label.value,path:dir.value,read_only:ro.checked});await start();},rootsSettings);};box.replaceChildren(f);
  };
  for(const r of data){const row=element("div",null,"setting-row"),info=element("div");info.append(element("strong",r.label+" ("+r.id+")"),element("p",r.path+(r.read_only?" · 只读":"")));row.append(info);if(r.id!=="local")row.append(button("编辑",()=>edit(r)),button("移除",async()=>{if(!await confirmAction("移除位置","只移除位置配置，不删除文件。"))return;settingsWrite(token,async()=>{await checkedPost("settings/roots/delete",{id:r.id});await start();},rootsSettings);},"danger"));box.append(row);}box.append(button("添加位置",()=>edit(),"primary"));
}catch(e){if(settingsOpen(token))setStatus(e.message);}}
async function usersSettings(){const {token,box}=settingsTab("settings-users");try{const [data,allRoots]=await Promise.all([getJSON("/api/settings/users"),getJSON("/api/settings/roots")]);if(!settingsOpen(token))return;box.replaceChildren();
  const edit=(user=null)=>{if(!settingsOpen(token))return;const f=element("form",null,"settings-form");f.append(element("h3",user?"编辑账户":"添加账户"));const name=labeled(f,"账户名",field(user?.name||"")),pass=labeled(f,user?"新密码（留空保留）":"密码（至少 6 个字符）",field("","password"));name.required=true;name.readOnly=!!user;pass.required=!user;pass.minLength=6;pass.autocomplete="new-password";const grants=[];
    for(const r of allRoots){const g=user?.grants.find(x=>x.root===r.id),select=element("select");for(const [v,t] of [["none","无权限"],["ro","只读"],["rw","读写"]]){const o=element("option",t);o.value=v;o.disabled=r.read_only&&v==="rw";select.append(o);}select.value=g?(g.read_only?"ro":"rw"):"none";labeled(f,r.label,select);grants.push({r,select});}
    formActions(f,usersSettings);f.onsubmit=e=>{e.preventDefault();if((!user||pass.value)&&[...pass.value].length<6){setStatus("密码至少 6 个字符");return;}settingsWrite(token,()=>checkedPost("settings/users",{name:name.value,password:pass.value,grants:grants.filter(x=>x.select.value!=="none").map(x=>({root:x.r.id,read_only:x.select.value==="ro"}))}),usersSettings);};box.replaceChildren(f);
  };
  box.append(element("p","admin · 内置管理员"));for(const u of data){const row=element("div",null,"setting-row"),info=element("div");info.append(element("strong",u.name),element("p",u.grants.map(g=>g.root+(g.read_only?"（只读）":"")).join("、")||"无文件权限"));row.append(info,button("编辑",()=>edit(u)),button("删除",async()=>{if(!await confirmAction("删除账户","该账户的分享和收藏也将删除。"))return;settingsWrite(token,()=>checkedPost("settings/users/delete",{id:u.name}),usersSettings);},"danger"));box.append(row);}box.append(button("添加账户",()=>edit(),"primary"));
}catch(e){if(settingsOpen(token))setStatus(e.message);}}
async function featuresSettings(){
  const {token,box}=settingsTab("settings-features");
  try{
    const data=await getJSON("/api/settings/features");if(!settingsOpen(token))return;
    const row=element("div",null,"setting-row"),info=element("div");
    info.append(element("strong","文件分享"),element("p",data.sharing_enabled?"已启用 · 允许创建及访问分享链接":"已关闭 · 已有链接暂不可访问"));
    const toggle=button(data.sharing_enabled?"关闭":"启用",async()=>{
      const enabled=!data.sharing_enabled;
      if(!enabled&&!await confirmAction("关闭文件分享","已有分享链接将暂停访问，未过期记录会保留。重新启用后恢复；正在传输的下载不会强制中断。"))return;
      settingsWrite(token,async()=>{
        const epoch=session;++capabilityEpoch;
        const response=await checkedPost("settings/features",{sharing_enabled:enabled}),saved=await response.json();
        if(epoch===session){++capabilityEpoch;applySharing(saved.sharing_enabled===true);}
      },featuresSettings);
    },data.sharing_enabled?"danger":"primary");
    toggle.id="sharing-toggle";
    row.append(info,toggle);box.replaceChildren(row,element("p","关闭只影响分享，不影响文件管理、上传下载或 WebDAV。有效期照常计算。"));
  }catch(e){if(settingsOpen(token))setStatus(e.message);}
}
async function updateSettings(){const {token,box}=settingsTab("settings-update");try{const u=await getJSON("/api/update");if(!settingsOpen(token))return;box.replaceChildren(element("h3","FileMint "+u.version),element("p",u.enabled?"签名更新已启用。":"签名发布公钥或恢复组件尚未配置，在线更新未启用。"));if(u.pending)box.append(element("p","已验证候选："+u.pending));
  const stage=button("检查并下载更新",()=>settingsWrite(token,()=>checkedPost("update/stage",{}),updateSettings),"primary");stage.disabled=!u.enabled||u.trial;box.append(stage);
  if(u.pending){const apply=button("应用更新",async()=>{if(!await confirmAction("应用更新","应用已验证更新并重启服务；若健康检查失败，将恢复上一版。"))return;settingsWrite(token,()=>checkedPost("update/apply",{}),()=>{setStatus("正在重启，请稍后刷新页面。");apply.disabled=true;});},"primary");box.append(apply);}
}catch(e){if(settingsOpen(token))setStatus(e.message);}}
$("settings").onclick=()=>{drawer(false);if(!$("settings-dialog").open){$("settings-dialog").showModal();rootsSettings();}};
$("settings-close").onclick=()=>{if(!settingsBusy)$("settings-dialog").close();};$("settings-dialog").addEventListener("cancel",e=>{if(settingsBusy)e.preventDefault();});$("settings-dialog").addEventListener("close",()=>settingsEpoch++);
$("settings-roots").onclick=rootsSettings;$("settings-users").onclick=usersSettings;$("settings-features").onclick=featuresSettings;$("settings-update").onclick=updateSettings;
start();
