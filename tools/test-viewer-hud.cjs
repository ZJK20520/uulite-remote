// Run from the repository root with Node. Exercises the embedded HUD without WebView2.
const fs = require("fs"),vm=require("vm"),assert=require("assert");
const html=fs.readFileSync("crates/app/src/viewer_hud.html","utf8");
const js=html.split("<script>")[1].split("</script>")[0];
for(const lang of ['zh','en']){
 const updates=[],elems={};
 const el=id=>elems[id]??={value:"",childNodes:[],style:{setProperty(){}},listeners:{},classList:{add(){},remove(){},toggle(){},contains(){return false}},setAttribute(){},querySelectorAll:()=>[],addEventListener(ev,f){this.listeners[ev]=f;},matches(){return !!this.dragging}};
 const codecButtons=["auto","hevc","h264","tile"].map(codec=>Object.assign(el(codec),{dataset:{codec}}));
 for (const id of ["lossless","h264Compat"]) codecButtons.push(Object.assign(el(id), {dataset:{}}));
 const doc={getElementById:el,body:el("body"),documentElement:el("root"),addEventListener(){},querySelectorAll:sel=>sel==='#codecPills .pill'?codecButtons:[]};
 const win={addEventListener(){},ipc:{postMessage(msg){updates.push(JSON.parse(msg))}}};
 vm.runInNewContext(js.replaceAll("__UULITE_LANG__",lang),{document:doc,window:win,setTimeout(){},clearTimeout(){},setInterval(){},console});
 win.__updateHud({desktop_gain:75,game_gain:115,w:1920,view_only:false,codec:"TileJpeg/多核",codec_pref:"h264",target_fps:60});
 assert(!el('codecRetry').hidden);assert(!el('codecMismatch').hidden);
 assert(el('codecReason').textContent.includes('TileJpeg'));
 const n=updates.length; el('codecRetry').onclick();
 assert.equal(updates.length,n+2);assert.deepEqual(updates[n],{action:'set_fps',arg:'30'});assert.equal(updates[n+1].action,'set_codec');
 win.__updateHud({view_only:true});assert(el('codecRetry').hidden);el('codecRetry').onclick();assert.equal(updates.length,n+2);
 win.__updateHud({view_only:false,codec:"H.264/SW",target_fps:30});assert(el("codecMismatch").hidden);assert(el('codecRetry').hidden);
 win.__updateHud({codec:"TileJpeg/多核",target_fps:120,codec_pref:"auto"});assert(el('codecRetry').hidden);assert.equal(updates.length,n+2);
 assert.equal(el("desktop_gain").value,"75");assert.equal(el("game_gain_val").textContent,"115%");
 assert(el("lossless").disabled); el("lossless").onclick();assert.equal(updates.length,n+2);
 win.__updateHud({lossless_available:true,quality_mode:4});assert(!el("lossless").disabled);assert(el("codecHelp").textContent.includes("4:4:4"));
 el("lossless").onclick();assert.deepEqual(updates.at(-1),{action:"set_codec",arg:"lz4"});
 win.__updateHud({codec:"LZ4/无损",codec_pref:"lz4"});assert(el("codecMismatch").hidden);assert(el("codecHelp").textContent.includes("12"));
 el("h264Compat").onclick();assert.deepEqual(updates.slice(-2),[{action:"set_fps",arg:"30"},{action:"set_codec",arg:"h264"}]);
 win.__updateHud({view_only:true});assert(el("lossless").disabled);assert(el("h264Compat").disabled);
 win.__updateHud({view_only:false}); el("tile").onclick();assert.deepEqual(updates.at(-1),{action:"set_codec",arg:"tile"});
 console.log(lang,"OK")
}
