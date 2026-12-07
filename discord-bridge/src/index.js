const API="https://api.github.com";
const REPO="strideproject77-lgtm/Stride-Official";
const DEFAULT_MODEL="gemini-3.5-flash-lite";
const MODELS=[
 {name:"Gemini 3.5 Flash Lite",value:"gemini-3.5-flash-lite"},
 {name:"Gemini 3.8 Flash",value:"gemini-3.8-flash"}
];
function out(data,status=200){return new Response(JSON.stringify(data),{status,headers:{"content-type":"application/json"}});}
function clean(v,n=1600){return String(v||"").replace(/@everyone|@here/g,"@\u200b$&").slice(0,n);}
function bytes(h){if(!/^[0-9a-f]+$/i.test(h)||h.length%2)throw Error("bad hex");return Uint8Array.from(h.match(/.{2}/g),x=>parseInt(x,16));}
async function verify(req,body,env){
 const sig=req.headers.get("X-Signature-Ed25519"),ts=req.headers.get("X-Signature-Timestamp");
 if(!sig||!ts)return false;
 try{const key=await crypto.subtle.importKey("raw",bytes(env.DISCORD_PUBLIC_KEY),{name:"Ed25519"},false,["verify"]);return await crypto.subtle.verify({name:"Ed25519"},key,bytes(sig),new TextEncoder().encode(ts+body));}catch{return false;}
}
async function readState(env){return await env.STRIDE_STATE.get("control","json")||{paused:false,stopped:false,model:DEFAULT_MODEL,revision:0,status:"idle",lastTask:"",lastError:""};}
async function writeState(env,s){s.revision=(s.revision||0)+1;await env.STRIDE_STATE.put("control",JSON.stringify(s));return s;}
async function dispatch(env,payload){
 const r=await fetch(API+"/repos/"+REPO+"/dispatches",{method:"POST",headers:{"Authorization":"Bearer "+env.GITHUB_TOKEN,"Accept":"application/vnd.github+json","X-GitHub-Api-Version":"2022-11-28","Content-Type":"application/json"},body:JSON.stringify({event_type:"discord_chat_command",client_payload:payload})});
 if(!r.ok)throw Error("GitHub dispatch HTTP "+r.status+": "+(await r.text()).slice(0,300));
}
async function editOriginal(env,i,content){await fetch("https://discord.com/api/v10/webhooks/"+i.application_id+"/"+i.token+"/messages/@original",{method:"PATCH",headers:{"Content-Type":"application/json"},body:JSON.stringify({content:clean(content)})});}
function definitions(){return [{name:"stride",description:"Control the Stride autonomous engineering agent",options:[
 {type:1,name:"task",description:"Queue an implementation task",options:[{type:3,name:"instruction",description:"What should Stride implement?",required:true}]},
 {type:1,name:"status",description:"Show worker status and Gemini model"},
 {type:1,name:"model",description:"View or change Gemini model",options:[{type:3,name:"name",description:"Gemini model ID",required:false,choices:MODELS}]},
 {type:1,name:"pause",description:"Pause at next safe checkpoint"},
 {type:1,name:"resume",description:"Resume the worker"},
 {type:1,name:"stop",description:"Request a safe stop"}
]}];}
async function register(env){
 const suffix=env.DISCORD_GUILD_ID?"/guilds/"+env.DISCORD_GUILD_ID:"";
 const url="https://discord.com/api/v10/applications/"+env.DISCORD_APPLICATION_ID+suffix+"/commands";
 const r=await fetch(url,{method:"PUT",headers:{"Authorization":"Bot "+env.DISCORD_BOT_TOKEN,"Content-Type":"application/json"},body:JSON.stringify(definitions())});
 if(!r.ok)throw Error("Discord command registration HTTP "+r.status+": "+(await r.text()).slice(0,400));
 return await r.json();
}
async function command(i,env,ctx){
 const opt=i.data.options||[],sub=opt[0]&&opt[0].name;
 const arg=opt[0]&&opt[0].options&&opt[0].options[0]&&opt[0].options[0].value;
 const s=await readState(env);
 if(sub==="status")return {type:4,data:{flags:64,content:"Stride Agent\nStatus: "+(s.stopped?"stopped":s.paused?"paused":s.status||"idle")+"\nModel: "+s.model+"\nRevision: "+s.revision+"\nLast task: "+(clean(s.lastTask,400)||"None")+"\nLast error: "+(clean(s.lastError,250)||"None")}};
 if(sub==="model"){
  if(!arg)return {type:4,data:{flags:64,content:"Current model: "+s.model+"\nAvailable: "+MODELS.map(x=>x.value).join(", ")}};
  s.model=arg;await writeState(env,s);
  return {type:4,data:{flags:64,content:"Gemini model set to "+s.model+". Active workers adopt it at their next control poll."}};
 }
 if(sub==="pause"){s.paused=true;s.stopped=false;s.status="pausing";await writeState(env,s);return {type:4,data:{flags:64,content:"Pause requested; worker pauses at its next safe checkpoint."}};}
 if(sub==="resume"){s.paused=false;s.stopped=false;s.status="running";await writeState(env,s);return {type:4,data:{flags:64,content:"Resume requested; worker continues at its next checkpoint."}};}
 if(sub==="stop"){s.paused=false;s.stopped=true;s.status="stopping";await writeState(env,s);return {type:4,data:{flags:64,content:"Safe stop requested. An in-progress validation/build step finishes before stopping."}};}
 if(sub==="task"){
  s.paused=false;s.stopped=false;s.status="starting";s.lastTask=clean(arg,1800);s.lastError="";await writeState(env,s);
  ctx.waitUntil((async()=>{try{await dispatch(env,{command_title:"Discord task",command_body:s.lastTask,model:s.model,requested_by:(i.member&&i.member.user&&i.member.user.id)||(i.user&&i.user.id)||"unknown"});s.status="queued";s.lastError="";}catch(e){s.status="dispatch_failed";s.lastError=clean(e.message,400);}await writeState(env,s);await editOriginal(env,i,s.status==="queued"?"Task queued on main. Model: "+s.model+".":"Task dispatch failed: "+s.lastError);})());
  return {type:5,data:{flags:64}};
 }
 return {type:4,data:{flags:64,content:"Unknown Stride command."}};
}
export default {async fetch(req,env,ctx){
 const u=new URL(req.url);
 if(u.pathname==="/health")return out({ok:true,service:"stride-discord-bridge"});
 if(u.pathname==="/register"&&req.method==="POST"){
  if(req.headers.get("Authorization")!=="Bearer "+env.BRIDGE_ADMIN_SECRET)return out({error:"unauthorized"},401);
  try{return out({registered:(await register(env)).length});}catch(e){return out({error:clean(e.message,500)},500);}
 }
 if(u.pathname==="/agent/control"&&req.method==="GET"){
  if(req.headers.get("Authorization")!=="Bearer "+env.STRIDE_BRIDGE_SECRET)return out({error:"unauthorized"},401);
  const s=await readState(env);return out({paused:!!s.paused,stopped:!!s.stopped,model:s.model,revision:s.revision});
 }
 if(u.pathname!=="/discord/interactions"||req.method!=="POST")return out({error:"not found"},404);
 const body=await req.text();if(!(await verify(req,body,env)))return new Response("invalid request signature",{status:401});
 let i;try{i=JSON.parse(body);}catch{return out({error:"invalid json"},400);}
 if(i.type===1)return out({type:1});
 if(i.type!==2)return out({type:4,data:{content:"Unsupported interaction.",flags:64}});
 const uid=(i.member&&i.member.user&&i.member.user.id)||(i.user&&i.user.id);
 const allowed=(env.ALLOWED_DISCORD_USER_IDS||"").split(",").map(x=>x.trim()).filter(Boolean);
 if(allowed.length&&!allowed.includes(uid))return out({type:4,data:{content:"Not authorized to control Stride.",flags:64}});
 try{return out(await command(i,env,ctx));}catch(e){return out({type:4,data:{content:"Bridge error: "+clean(e.message,450),flags:64}});}
}};
