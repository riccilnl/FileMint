const { chromium } = require("playwright");
const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const web = process.env.FM_WEB || path.join(__dirname,"../web");
const sleep = ms => new Promise(r=>setTimeout(r,ms));
(async()=>{
  const browser=await chromium.launch({headless:true,args:["--no-sandbox"]});
  const page=await browser.newPage({viewport:{width:1440,height:900}}),errors=[],writes=[];
  page.on("pageerror",e=>errors.push(e.message));
  let failOther=true,failLocal=false,delayLocal=0,thumbnailRequests=0,busyThumbnail=true;
  const jpeg=Buffer.from(await page.evaluate(()=>{const c=document.createElement("canvas");c.width=32;c.height=32;return c.toDataURL("image/jpeg").split(",")[1]}),"base64");
  const rows=Array.from({length:105},(_,i)=>({name:i===0?"same.txt":i===1?"long-file-name-".repeat(20)+".txt":i===2?"folder":"file-"+i+".txt",kind:i===2?"directory":"file",size:1234,modified:1700000000}));
  const iconFixtures=[["PHOTO.JPG","file","image"],["movie.mkv","file","video"],["song.flac","file","audio"],["book.epub","file","book"],["paper.PDF","file","pdf"],["report.docx","file","document"],["sheet.xlsx","file","data"],["bundle.tar.gz","file","archive"],["main.ts","file","code"],["installer.apk","file","application"],["unknown.xyz","file","file"],["README","file","file"],[".gitignore","file","file"],["folder.mp4","directory","directory"],["link.pdf","symlink","symlink"],["special","other","other"]];
  for(const [i,[name,kind]] of iconFixtures.entries())Object.assign(rows[i+3],{name,kind});

  const roots=[{id:"local",label:"Local",read_only:false},{id:"other",label:"Other",read_only:false},{id:"readonly",label:"Read only",read_only:true}];
  try {
    await page.route("http://audit.test/**",async r=>{
      const u=new URL(r.request().url()),x=u.pathname;
      const out=(json,status=200)=>r.fulfill({status,json});
      if(x==="/")return r.fulfill({contentType:"text/html",body:fs.readFileSync(path.join(web,"index.html"))});
      if(x==="/style.css"||x==="/app.js")return r.fulfill({contentType:x.endsWith(".css")?"text/css":"application/javascript",body:fs.readFileSync(path.join(web,x.slice(1)))});
      if(x==="/api/me")return out({name:"audit",admin:true,sharing_enabled:true,preview_mimes:{txt:"text/plain; charset=utf-8",jpg:"image/jpeg",png:"image/png"},thumbnail_exts:["jpg","png"]});
      if(x==="/api/roots")return out(roots);
      if(x==="/api/favorites")return out([{root:"local",path:"folder"}]);
      if(x==="/api/files"){
        const root=u.searchParams.get("root"),p=u.searchParams.get("path");
        if(root==="other"){await sleep(300);if(failOther)return out({},500);return out(p==="target"?[]:[{name:"target",kind:"directory"}]);}
        if(root==="readonly")return out([{name:"readonly.txt",kind:"file",size:10}]);
        if(delayLocal)await sleep(delayLocal);if(failLocal)return out({},500);
        return out(p?[]:rows);
      }
      if(x==="/api/search"){await sleep(600);return out([{path:"old-search-result.txt",kind:"file"}]);}
      if(x==="/api/batch"){const data=r.request().postDataJSON();writes.push(data);return out(data.items.map(i=>({path:i.path,status:200,message:"ok"})));}
      if(x==="/api/settings/roots"){await sleep(500);return out([{id:"local",label:"Local",path:"/fixture",read_only:false}]);}
      if(x==="/api/settings/users")return out([]);
      if(x==="/api/update")return out({version:"0.4.7",enabled:false});
      if(x==="/api/thumbnail"){thumbnailRequests++;if(busyThumbnail){busyThumbnail=false;return r.fulfill({status:429,headers:{"Retry-After":"1"},body:"busy"});}return r.fulfill({contentType:"image/jpeg",body:jpeg});}
      if(x==="/api/download")return r.fulfill({body:"fixture"});
      if(x==="/api/text")return out({text:"fixture",revision:"test"});
      return out([]);
    });
    const row=()=>page.getByRole("button",{name:"same.txt",exact:true});
    const pick=()=>page.getByRole("checkbox",{name:"选择 same.txt",exact:true});
    const location=name=>page.locator("#roots").getByRole("button",{name,exact:true});
    const waitReady=()=>page.waitForFunction(()=>document.querySelector("#file-region").getAttribute("aria-busy")==="false"&&!document.querySelector("#search").disabled);
    await page.goto("http://audit.test/");await row().waitFor();await waitReady();
    for(const [name,kind,type] of iconFixtures){
      const icon=page.locator("#entries tr").filter({has:page.getByRole("checkbox",{name:"选择 "+name,exact:true})}).locator(".file-icon");
      assert.equal(await icon.getAttribute("data-file-type"),type);
      assert.equal(await icon.locator("svg path").count(),1);
      assert.equal(await icon.textContent(),"");
    }
    assert.equal(await page.locator("#entries .kind").count(),0);
    console.log("PASS: file type icons, case-insensitive suffixes, compound archives, no suffix, folder/link priority");

    for(const width of [1440,1024,768,390,320]){
      await page.setViewportSize({width,height:844});
      const m=await page.evaluate(()=>{const rect=s=>document.querySelector(s).getBoundingClientRect(),reg=document.querySelector("#file-region");return {width:innerWidth,docWidth:document.documentElement.scrollWidth,docHeight:document.documentElement.scrollHeight,viewport:innerHeight,listTop:Math.round(rect("#file-region").top),listHeight:Math.round(rect("#file-region").height),scrollHeight:reg.scrollHeight,footBottom:Math.round(rect(".foot").bottom),rowHeight:Math.round(rect("tbody tr").height)};});
      assert.equal(m.docWidth,width);assert.equal(m.docHeight,m.viewport);assert(m.listHeight>300);assert(m.rowHeight<=46);assert(await page.locator(".row-action").first().evaluate(b=>{const r=b.getBoundingClientRect();return b.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));}),"row action must be clickable at "+width);assert(m.scrollHeight>m.listHeight);assert(m.footBottom<=m.viewport);console.log("layout",JSON.stringify(m));
    }
    await page.locator("#nav-toggle").click();assert.equal(await page.locator("#nav-toggle").getAttribute("aria-expanded"),"true");await page.locator("#nav-backdrop").click({position:{x:310,y:400}});assert.equal(await page.locator("#nav-toggle").getAttribute("aria-expanded"),"false");
    await page.setViewportSize({width:1440,height:900});
    await pick().check();await location("Other").click();
    await page.getByText("无法读取目录",{exact:true}).waitFor();
    assert.equal(await row().count(),0);assert(await page.locator("#delete").isDisabled());assert.equal(writes.length,0);assert.equal(await page.locator("#roots .active").count(),0);
    failOther=false;await page.locator("#retry").click();await page.getByRole("button",{name:"target",exact:true}).waitFor();assert.equal(await page.locator("#roots .active").textContent(),"Other");
    await location("Local").click();await row().waitFor();await waitReady();
    await page.locator("#search").fill("old");await page.locator("#deep-search").click();await page.locator("#search").fill("new");await sleep(750);assert.equal(await page.getByRole("button",{name:"old-search-result.txt"}).count(),0);assert.equal(await page.locator("#search").inputValue(),"new");
    await page.locator("#search").fill("");await row().waitFor();
    await page.locator("#settings").click();await page.locator("#settings-update").click();await page.getByText("FileMint 0.4.7",{exact:true}).waitFor();await sleep(600);assert.equal(await page.getByRole("button",{name:"添加位置",exact:true}).count(),0);assert(await page.getByRole("button",{name:"检查并下载更新"}).isDisabled());await page.locator("#settings-close").click();
    await page.getByRole("button",{name:"操作 same.txt",exact:true}).click();assert(await page.getByRole("menuitem",{name:"重命名",exact:true}).isEnabled());await page.keyboard.press("Escape");assert(await page.locator("#file-menu").isHidden());assert(!(await pick().isChecked()));await pick().check();
    const rowIdentity=await row().elementHandle();
    await page.locator("#select-all").check();
    assert(await rowIdentity.evaluate(el=>el.isConnected),"select all must preserve row DOM");
    await page.locator("#clear-selection").click();
    assert(await rowIdentity.evaluate(el=>el.isConnected),"clear selection must preserve row DOM");
    assert(!(await pick().isChecked()));
    await pick().check();
    assert(await rowIdentity.evaluate(el=>el.isConnected),"single selection must preserve row DOM");
    await rowIdentity.dispose();
    await page.locator("#copy").click();await page.locator("#transfer-root").selectOption("other");await page.locator("#transfer-folders").getByRole("button",{name:"target",exact:true}).click();await page.waitForFunction(()=>document.querySelector("#transfer-path").textContent==="/target"&&!document.querySelector("#transfer-form button[type=submit]").disabled);await page.locator("#transfer-form button[type=submit]").click();await waitReady();assert.equal(writes[0].root,"local");assert.equal(writes[0].target_root,"other");assert.equal(writes[0].items[0].target,"target/same.txt");
    await page.locator("#select-all").check();await page.locator("#delete").click();await page.locator("#operation-form button[type=submit]").click();await waitReady();assert.deepEqual(writes.slice(1).map(w=>w.items.length),[100,5]);
    await row().click();await page.getByRole("button",{name:"编辑",exact:true}).click();await page.locator(".text-editor").fill("changed");await page.locator("#preview-close").click();await page.locator("#operation-cancel").click();assert(await page.locator("#preview-dialog").evaluate(d=>d.open));assert.equal(await page.locator(".text-editor").inputValue(),"changed");await page.locator("#preview-close").click();await page.locator("#operation-form button[type=submit]").click();await page.locator("#preview-dialog").waitFor({state:"hidden"});
    await location("Read only · 只读").click();await page.getByRole("button",{name:"readonly.txt",exact:true}).waitFor();assert(await page.locator("#mkdir").isDisabled());assert(await page.locator("#upload").isDisabled());await page.locator("#select-all").check();assert(await page.locator("#delete").isDisabled());assert(await page.locator("#move").isDisabled());assert(await page.locator("#copy").isEnabled());await page.getByRole("button",{name:"操作 readonly.txt",exact:true}).click();assert(await page.getByRole("menuitem",{name:"重命名",exact:true}).isDisabled());assert(await page.getByRole("menuitem",{name:"删除",exact:true}).isDisabled());assert(await page.getByRole("menuitem",{name:"复制到…",exact:true}).isEnabled());await page.keyboard.press("Escape");
    // The same visible photo must survive filters and a no-op sort.
    await location("Local").click();await row().waitFor();await waitReady();
    await page.locator("#search").fill("PHOTO");
    await page.locator("#view-grid").click();
    const picture=page.locator("#file-grid .file-tile").filter({has:page.getByRole("button",{name:"PHOTO.JPG",exact:true})});
    const image=picture.locator("img");
    await image.waitFor({state:"visible"});
    assert.equal(thumbnailRequests,2,"one busy response and one successful retry");
    const identity=await picture.elementHandle(),url=await image.getAttribute("src");
    await page.locator("#search").fill("PHOT");
    await page.locator("#search").fill("PHOTO");
    await page.locator("#sort").selectOption("size");
    assert(await identity.evaluate(e=>e.isConnected));
    assert.equal(await image.getAttribute("src"),url);
    await sleep(250);assert.equal(thumbnailRequests,2,"unchanged visible image must not be requested again");
    await page.locator("#search").fill("nothing");
    assert(!(await identity.evaluate(e=>e.isConnected)));
    await identity.dispose();
    await page.locator("#search").fill("PHOTO");
    await image.waitFor({state:"visible"});assert.equal(thumbnailRequests,3);
    await page.locator("#refresh").click();await waitReady();
    await page.locator("#search").fill("PHOTO");
    await image.waitFor({state:"visible"});
    assert.notEqual(await image.getAttribute("src"),url,"directory reload invalidates old thumbnail URL");
    await page.locator("#view-list").click();
    await page.locator("#search").fill("");await row().waitFor();
    console.log("PASS: thumbnail retry, unchanged row/object URL reuse, filtered removal and reload invalidation");
    assert.deepEqual(errors,[]);
    console.log("PASS: 5 viewport sizes, drawer, failed-root isolation and retry, search race, settings race, transfer picker, 100+5 batch, unsaved editor, readonly controls");
  } finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
