// ── BROWSER PREVIEW SHIM (dev only — inert inside Tauri) ──────────
// Lets the frontend run in a plain browser (dev server / preview page)
// without the Tauri runtime: settings read/write go to localStorage.
//
// OPT-IN ONLY (`?preview` in the URL): the app also ships a real browser mode
// (`k2k-packet-desktop --web`), and this fake backend must never hijack it —
// a page served by that server has no __TAURI_INTERNALS__ either, so the old
// "no internals ⇒ preview" test silently replaced the real one.
if(!window.__TAURI_INTERNALS__ && /[?&]preview\b/.test(location.search)){
  window.__K2K_PREVIEW__ = true;
  var _ls=window.localStorage,_key="k2k-preview-settings";
  function _previewSettings(){
    try{var v=JSON.parse(_ls.getItem(_key));if(v&&typeof v==="object")return v}catch(e){}
    return {protocol:"AGWPE",callsign:"",host:"",port:8000,serialPort:"",baud:9600,tncInitKiss:true,openTncMode:"AGWPE",autoConnect:false,beaconEnabled:false,beacon:"",beaconInterval:240,beaconDest:"BEACON",beaconVia:"",appFontSize:18,connFontSize:-2,unprotoFontSize:-2,rawKissDisplay:false,debugTxEnabled:false,deduplicatePackets:false,simpleUnproto:false,onlyUnproto:false,hideVia:false,unprotoIgnoredDestinations:"NODES BEACON ID",unprotoTo:"",unprotoVia:"",theme:"dark",unprotoColors:null,messageBoardEnabled:false,messageBoardCallsign:"",messageBoardSsid:1,messageBoardSysops:"",messageBoardPrivacy:false,messageBoardPublicAliases:"ALL"};
  }
  // Event plumbing: lets the UI actually receive events in preview (frames
  // seeded below, and an echo of anything you "send").
  var _cbs={},_nextCb=1,_listeners={};
  function _emit(ev,payload){
    (_listeners[ev]||[]).forEach(function(h){
      try{var f=_cbs[h];if(f)f({event:ev,id:h,payload:payload})}catch(e){console.error("[preview] handler",ev,e)}
    });
  }
  window.__previewEmit=_emit;
  // Real TNC headers look like: radio: fm KBETH to BEACON via KBETH,KELSO ctl UI^ pid F0
  function _hdr(src,dst,via){return "radio: fm "+src+" to "+dst+(via?" via "+via:"")+" ctl UI^ pid F0"}
  window.__TAURI_INTERNALS__={
    transformCallback:function(fn){var id=_nextCb++;_cbs[id]=fn;return id},
    metadata:{currentWindow:{label:"main"}},
    invoke:function(cmd,args){
      args=args||{};
      switch(cmd){
        case "plugin:event|listen":
          (_listeners[args.event]=_listeners[args.event]||[]).push(args.handler);
          return Promise.resolve(args.handler);
        case "plugin:event|unlisten":{
          var s=_listeners[args.event]||[];var i=s.indexOf(args.handler);if(i>=0)s.splice(i,1);
          return Promise.resolve(null);
        }
        case "load_settings": return Promise.resolve(_previewSettings());
        case "save_settings": try{_ls.setItem(_key,JSON.stringify(args&&args.settings||{}))}catch(e){} return Promise.resolve(null);
        case "reset_settings": try{_ls.removeItem(_key)}catch(e){} return Promise.resolve(null);
        case "kiss_connect": case "agw_connect": case "connect_opentnc": case "connect_serial": return Promise.resolve(null);
        case "ax25_send_ui": case "agw_send_ui":{
          var d=args.destSsid?args.dest+"-"+args.destSsid:args.dest;
          var cs=(_previewSettings().callsign||"N0CALL").toUpperCase();
          setTimeout(function(){_emit("ui-sent",{dest:d,text:args.text,radio_header:_hdr(cs,d,args.via||""),raw_kiss:""})},30);
          return Promise.resolve(null);
        }
        case "ax25_send_iframe": case "agw_send_data":
          setTimeout(function(){_emit("session-sent",{tab:args.tab,text:args.text})},30);
          return Promise.resolve(null);
        case "append_log": return Promise.resolve(null);
        case "open_log_dir": return Promise.resolve(null);
        default: return Promise.resolve(null);
      }
    }
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__={unregisterListener:function(){}};
  // ?demo=1 — sample traffic so a digi path can be clicked in the browser.
  // Also callable anytime from devtools: __previewEmit(...) / __demoSeed()
  if(new URLSearchParams(location.search).get("demo")==="1"){
    window.__demoSeed=function(){
      // Last three are the SAME packet heard three times as it walks its
      // route — dedup on keeps one entry and accumulates the * markers.
      // Placeholder callsigns only — no real stations, digis or node names.
      var beacon = "Sample beacon text - this is demo data, not real traffic";
      [["N0CALL","BEACON","N0CALL,DIGI1","net cycle 3 heard DIGI1 DIGI2 DIGI3"],
       ["N0NODE","ID","","N0NODE/R Sample Node"],
       ["N4TEST-10","APRS","","!0000.00N/00000.00W- demo packet"],
       ["N0CALL","BEACON","DIGI1,DIGI2,DIGI3,DIGI4",beacon],
       ["N0CALL","BEACON","DIGI1*,DIGI2,DIGI3,DIGI4",beacon],
       ["N0CALL","BEACON","DIGI1*,DIGI2*,DIGI3*,DIGI4",beacon],
       // Frame with a zeroed address field on air (seen from a node whose
       // MYCALL is blank): no source, then no destination. Both must keep
       // their normal per-token colours and show ?????? — never one green blob.
       // No info field either: these are RR/control frames, nothing to display.
       ["","K6BER-5","", ""],
       ["K6BER-5","","", ""]]
      .forEach(function(r,i){
        setTimeout(function(){
          _emit("unproto-frame",{source:r[0],dest:r[1],info:r[3],frame_type:"UI-",radio_header:_hdr(r[0],r[1],r[2]),raw_kiss_data:"",sent:false});
        },i*120);
      });
    };
    // The app registers its event listeners during module init, which can take
    // longer than a fixed delay on first load — retry until a frame lands.
    var _seedTries = 0;
    (function seedRetry(){
      if(document.querySelector(".u-entry")) return;
      window.__demoSeed();
      setTimeout(function(){ if(!document.querySelector(".u-entry") && ++_seedTries < 8) seedRetry(); }, 700);
    })();
  }
}
