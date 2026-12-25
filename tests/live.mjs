// Real package, two isolated TDLib processes and a local signed webhook receiver.
// No remote response body, identifier, challenge or account state enters CI logs.
import { spawn, execFileSync } from 'node:child_process';
import { createHmac, randomBytes } from 'node:crypto';
import { lstatSync, readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { resolve } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';
import { deviceKey, proof, publicOrigin, thumbprint } from './dpop.mjs';

process.umask(0o077);
const exe = resolve(process.argv[2] || './octogram');
const root = process.argv[3] && resolve(process.argv[3]);
const run = 'og-' + randomBytes(8).toString('hex');
const signing = randomBytes(32).toString('hex');
let phase = 'setup';
const cleanup = new Set();
const events = [];
const verifiedMethods = new Set();
let rejected, restarted = false, retried = false, receiverError = false;
const abort = new AbortController();
const deadline = setTimeout(()=>abort.abort(), 11*60*1000);
for (const signal of ['SIGINT','SIGTERM']) process.once(signal,()=>abort.abort());
let cleaning = false;
const assert = condition => { if (!condition) throw Error('assertion'); };
function step(name) {
  phase = name;
  console.log('LiveTest - ' + name);
}
async function eventually(check, attempts = 60) {
  for (let i = 0; i < attempts; i++) {
    abort.signal.throwIfAborted();
    if (receiverError) throw Error('receiver');
    if (await check()) return;
    await wait(500);
  }
  throw Error('timeout');
}
function receiver(req, res) {
  let body = '';
  req.setEncoding('utf8');
  req.on('data', c => { body += c; });
  req.on('end', () => {
    try {
      const id = req.headers['x-octogram-delivery'];
      const timestamp = req.headers['x-octogram-timestamp'];
      assert(req.method === 'POST' && id && Math.abs(Date.now()/1000 - Number(timestamp)) < 60);
      const mac = createHmac('sha256', signing).update(timestamp + '.' + id + '.' + body).digest('hex');
      assert(req.headers['x-octogram-signature'] === 'sha256=' + mac);
      const event = JSON.parse(body);
      assert(event.event_id);
      if (req.url === '/notice') assert(!event.message);
      // Exercise at-least-once retry once, without posting twice to Telegram.
      if (req.url === '/body' && event.type === 'new' && event.message?.text === run && !retried) {
        if (!rejected) {
          rejected = { id, body };
          res.writeHead(503).end();
          return;
        }
        assert(rejected.id === id && rejected.body === body);
        if (!restarted) {
          res.writeHead(503).end();
          return;
        }
        retried = true;
      }
      events.push({ path:req.url, ...event });
      res.writeHead(204).end();
    } catch {
      receiverError = true;
      res.writeHead(400).end();
    }
  });
}

let manager, closed, origin;

function control(...args) {
  return JSON.parse(execFileSync(exe,['--state-dir',root,'account',...args],{
    encoding:'utf8',timeout:50000,stdio:['ignore','pipe','pipe']
  }));
}

async function launchManager() {
  manager = spawn(exe,['--state-dir',root,'serve','--managed','--listen','127.0.0.1:0'],
    {env:{...process.env,OCTOGRAM_APPLICATIONS_ORIGIN:publicOrigin},stdio:['ignore','ignore','pipe']});
  closed = once(manager,'close');
  let log = '';
  manager.stderr.on('data', buf => {
    log = (log + buf).slice(-2048);
    const addr = log.match(/OctoGram listening on (127\.0\.0\.1:[0-9]+)/);
    if (addr) origin = 'http://' + addr[1];
  });
  await eventually(()=>{assert(manager.exitCode===null); return !!origin;});
}

// Use the existing test application's ID and hash only in this disposable
// workspace. The device never gets either credential or the user's DB key.
async function applicationTest(a, group) {
  const key = deviceKey();
  const app = '/v1/applications/'+run;
  const cli = (args, env = process.env) => JSON.parse(execFileSync(exe,
    ['--state-dir',root,'application',...args],{env,encoding:'utf8',timeout:15000,stdio:['ignore','pipe','pipe']}));
  const path = a.dir+'/credentials.json';
  const meta = lstatSync(path);
  assert(meta.isFile() && (meta.mode & 0o077)===0);
  const {TELEGRAM_API_ID,TELEGRAM_API_HASH} = JSON.parse(readFileSync(path,'utf8'));
  cli(['credentials','--profile',run],{PATH:process.env.PATH,HOME:process.env.HOME,TELEGRAM_API_ID,TELEGRAM_API_HASH});
  cli(['create',run,'--profile',run,'--name','LiveTest','--key-thumbprint',thumbprint(key),
    '--chat',group,'--scope','messages:read,messages:view']);

  async function request(route, body, {token,bearer,expected=200}={}) {
    const path = app+route;
    const method = body ? 'POST' : 'GET';
    const headers = body ? {'content-type':'application/json',DPoP:proof(key,method,path,token)} : {};
    if (bearer) headers.authorization='Bearer '+bearer;
    if (token) headers.authorization='DPoP '+token;
    const response = await fetch(origin+path,{method,headers,body:JSON.stringify(body),redirect:'error',
      signal:route==='/cancel' ? AbortSignal.timeout(45000) : AbortSignal.any([abort.signal,AbortSignal.timeout(15000)])});
    assert(response.status===expected && response.headers.get('cache-control')?.includes('no-store'));
    if (expected===200) return response.json();
    await response.body?.cancel();
  }

  try {
    const info = await request('');
    assert(info.registration_open && info.enrollment==='registered_keys' && !info.chat_ids && !info.profile);
    const revision = info.revision;
    await request('/pair',{method:'phone',revision},{bearer:a.token,expected:401});
    for (const method of ['phone','qr']) {
      const start = await request('/pair',{method,revision});
      const token = start.pairing_token;
      assert(start.state==='starting' && token && !start.access_token && !start.refresh_token);
      try {
        // Poll only. Never submit a number, request a code, display a QR
        // link or authorize a new Telegram session.
        await eventually(async()=>{
          const challenge = await request('/next',{},{token});
          assert(!challenge.access_token && !challenge.refresh_token);
          if (challenge.state==='starting' || challenge.state==='pending') return false;
          assert(challenge.state===method);
          if (method==='qr') assert(/^tg:\/\/login\?token=[\w-]+=*$/.test(challenge.qr_url));
          return true;
        },120);
      } finally {
        await request('/cancel',{},{token,expected:204});
      }
      await request('/next',{},{token,expected:401});
    }
    await eventually(()=>cli(['devices',run]).length===0);
  } finally {
    cli(['disable',run]);
  }
}

async function stopManager() {
  if (!manager || manager.exitCode!==null) return;
  manager.kill('SIGTERM');
  const kill = setTimeout(()=>manager.kill('SIGKILL'),45000);
  try {await closed;} finally {clearTimeout(kill);}
}

class Account {
  constructor(role, id) {
    this.name = role;
    this.dir = root + '/managed/' + role + '/state/session';
    this.prefix = '/v1/accounts/' + role;
    this.id = id;
    this.args = ['--state-dir',root,'--managed-account',role];
    this.grants = [];
    assert(/^[1-9][0-9]*$/.test(id) && Number.isSafeInteger(Number(id)));
    assert(readFileSync(this.dir+'/account','utf8') === id);
  }
  cli(args, input) {
    return execFileSync(exe, [...this.args,...args], {
      encoding:'utf8', timeout:30000, input, stdio:['pipe','pipe','pipe']
    }).trim();
  }
  grant(name, permissions) {
    const label = run + '-' + name;
    const token = this.cli(['token','create','--name',label,...permissions,'--expires','20m']);
    const item = JSON.parse(this.cli(['token','list'])).find(g => g.name === label);
    assert(item && String(item.account_id) === this.id);
    this.grants.push(String(item.id));
    return token;
  }
  async start() {
    this.token = this.grant('client',['--all-chats','--scope',
      'tdlib:client,chats:create,chats:read,chats:manage,members:manage,messages:read,messages:send,messages:edit,messages:delete,messages:forward,media:read,media:send,media:sign,events:read']);
    await this.launch();
  }
  async launch() {
    this.url=origin;
    if (control('status',this.name).status==='disabled') control('add',this.name);
    await eventually(()=>{
      assert(manager.exitCode === null);
      return control('status',this.name).status==='ready';
    },240);
    const health = await fetch(this.url+'/healthz',{signal:AbortSignal.timeout(5000)});
    assert(health.ok);
    await health.body?.cancel();
    const me = await this.td('getMe');
    assert(String(me.id) === this.id && me.phone_number === undefined);
  }
  async request(path, method = 'GET', body, token = this.token, expected = null) {
    const headers = token ? {authorization:'Bearer ' + token} : {};
    if (body && !(body instanceof FormData)) {
      headers['content-type']='application/json';
      body = JSON.stringify(body);
    }
    const response = await fetch(this.url+this.prefix+path,{method,headers,body,
        redirect:'error',signal:cleaning ? AbortSignal.timeout(30000) :
          AbortSignal.any([abort.signal,AbortSignal.timeout(135000)])});
    if (expected !== null) {
      assert(expected.includes(response.status));
      await response.body?.cancel();
      return;
    }
    if (!response.ok) throw Error('HTTP ' + response.status);
    if (response.status === 204) return;
    return response.json();
  }
  async td(method, body = {}) {
    const result=await this.request('/tdlib/'+method,'POST',body);
    verifiedMethods.add(method);
    return result;
  }
  async stop() {
    control('remove',this.name);
  }
  async shutdown() {
    for (const id of this.grants) this.cli(['token','revoke',id]);
  }
}

function track(account, chat, id) {
  assert(/^[1-9][0-9]*$/.test(id));
  const erase = async () => {
    await account.request('/chats/'+chat+'/messages/'+id,'DELETE');
    cleanup.delete(erase);
  };
  cleanup.add(erase);
  return erase;
}
async function observe(account, chat, text) {
  let message;
  await eventually(async () => {
    const page = await account.request('/chats/'+chat+'/messages?limit=20');
    message = page.data.find(m => m.text===text || m.caption===text);
    return !!message;
  });
  return message;
}
async function lifecycle(a,b,chat,peer,text,webhooks) {
  const path = '/chats/'+chat+'/messages';
  const receipt = await a.request(path,'POST',{text});
  const erase = track(a, chat, receipt.id);
  const msg = await observe(b,peer,text);
  const matching = (e,kind) => e.type===kind && e.chat_id===peer && e.message_ids.includes(msg.id);
  if (webhooks) {
    await eventually(()=>rejected && events.some(e=>e.path==='/notice' && matching(e,'new'))
      && events.some(e=>e.path==='/account' && e.update_type==='updateNewMessage'
        && String(e.update?.message?.id)===msg.id && String(e.update?.message?.chat_id)===peer));
    await b.stop();
    assert(JSON.parse(b.cli(['webhook','status'])).pending>0);
    restarted = true;
    await b.launch();
    await eventually(() => retried && events.some(e=>matching(e,'new') && e.path==='/notice')
      && events.some(e=>matching(e,'new') && e.path==='/body' && e.message?.text===run)
      && events.some(e=>e.path==='/account' && e.update_type==='updateNewMessage'
        && String(e.update?.message?.id)===msg.id && String(e.update.message.chat_id)===peer));
    const ids = new Set(events.filter(e=>matching(e,'new') && e.message?.text===run).map(e=>e.event_id));
    assert(ids.size===1);
    assert(events.some(e=>e.path==='/notice' && ids.has(e.event_id)));
    // Report only the channel message created and observed in this run.
    const viewed = '/chats/'+peer+'/viewed';
    const visible = {message_ids:[msg.id]};
    await b.request(viewed,'POST',visible,b.token,[403]);
    const viewer = b.grant('viewer',['--chat',peer,'--scope','messages:read,messages:view']);
    await b.request(viewed,'POST',visible,viewer,[204]);
    const forwarded = await a.request('/chats/'+b.id+'/forwards','POST',{
      from_chat_id:chat,message_id:receipt.id,silent:true
    });
    const removeForward=track(a,b.id,forwarded.id);
    await observe(b,a.id,run);
    await removeForward();
  }
  const item = path+'/'+receipt.id;
  assert((await a.request(item)).text===text);
  await a.request(item,'PATCH',{text:text+' edited'});
  assert((await observe(b,peer,text+' edited')).id===msg.id);
  if (webhooks) await eventually(()=>events.some(e=>matching(e,'edited')));
  await erase();
  await eventually(async () => !(await b.request('/chats/'+peer+'/messages?limit=20')).data.some(m=>m.id===msg.id));
  if (webhooks) await eventually(()=>events.some(e=>matching(e,'deleted')));
}
async function documentTest(a,b,group) {
  const form = new FormData();
  form.set('kind','document');
  form.set('file',new Blob([run]),'octogram.txt');
  form.set('caption',run+' file');
  const receipt = await a.request('/chats/'+group+'/media','POST',form);
  const erase = track(a,group,receipt.id);
  const peer = await observe(b,group,run+' file');
  const path = '/chats/'+group+'/messages/'+peer.id+'/media';
  const signed = await b.request(path+'/sign','POST',{kind:'download',expires_in:60});
  assert(signed.url.startsWith(b.prefix+path+'?ticket='));
  const response = await fetch(b.url+signed.url,{redirect:'error',signal:AbortSignal.timeout(90000)});
  assert(response.ok && await response.text()===run);
  await erase();
}
async function pollTest(a,b,group) {
  const url=b.url+b.prefix+'/chats/'+group+'/events';
  const stream=await fetch(url,{headers:{authorization:'Bearer '+b.token},
      signal:AbortSignal.any([abort.signal,AbortSignal.timeout(90000)])});
  assert(stream.ok);
  const reader=stream.body.pipeThrough(new TextDecoderStream()).getReader();
  try {
    const question=run+' poll';
    const poll = await a.request('/chats/'+group+'/messages','POST',{
      content:{type:'poll',question,options:['First','Second'],anonymous:true}
    });
    const erase=track(a,group,poll.id);
    const peer=await observe(b,group,question);
    assert(peer.type==='poll');
    let buffer='';
    let received=false;
    while (!received) {
      const {value,done}=await reader.read();
      assert(!done);
      buffer+=value;
      const lines=buffer.split('\n');
      buffer=lines.pop();
      for(const line of lines.filter(s=>s.startsWith('data:'))) {
        const update=JSON.parse(line.slice(5));
        if (update.type==='new' && update.message_ids?.includes(peer.id)) received=true;
      }
    }
    await b.td('setPollAnswer',{chat_id:group,message_id:peer.id,option_ids:[0]});
    await a.td('stopPoll',{chat_id:group,message_id:poll.id});
    await eventually(async()=>{
      const msg=await b.td('getMessage',{chat_id:group,message_id:peer.id});
      return msg.content?.poll?.is_closed===true;
    });
    await erase();
  } finally {
    await reader.cancel();
  }
}
async function administration(a,b,channel) {
  const title = run+(channel?'-channel':'-group');
  const created = await a.td('createNewSupergroupChat',{
    title,is_channel:channel,is_forum:false,description:'OctoGram integration test',
    message_auto_delete_time:0,for_import:false
  });
  const chat_id = created.id;
  assert(Number.isSafeInteger(chat_id) && chat_id<0 && created.title===title);
  const erase = async () => {
    await a.td('deleteChat',{chat_id});
    cleanup.delete(erase);
  };
  cleanup.add(erase);
  await a.request('/chats/'+chat_id,'PATCH',{title:title+' updated'});
  assert((await a.td('getChat',{chat_id})).title===title+' updated');
  await a.td('setChatDescription',{chat_id,description:'Created by OctoGram LiveTest'});
  if (!channel && created.permissions?.can_change_info) {
    await a.td('setChatPermissions',{chat_id,permissions:{...created.permissions,can_change_info:false}});
  }
  const added = await a.td('addChatMember',{chat_id,user_id:Number(b.id),forward_limit:0});
  assert(added.failed_to_add_members.length===0);
  const member = await a.td('getChatMember',{chat_id,member_id:{'@type':'messageSenderUser',user_id:Number(b.id)}});
  assert(member.status['@type']==='chatMemberStatusMember');
  // Confirm the invitation independently before checking Telegram member rights.
  await eventually(async()=> (await b.request('/chats?limit=100')).data.some(c=>c.id===String(chat_id)));
  await b.request('/chats/'+chat_id,'PATCH',{title:title+' unauthorized'},b.token,[400,403]);
  assert((await a.td('getChat',{chat_id})).title===title+' updated');
  await erase();
}

async function main() {
  assert(root && process.argv.length===4 && Number(process.versions.node.split('.')[0])>=20);
  assert(lstatSync(root).isDirectory() && (lstatSync(root).mode & 0o077)===0);
  const cfg=JSON.parse(readFileSync(root+'/targets.json','utf8'));
  const {channel,group}=cfg;
  assert(cfg.a!==cfg.b && channel!==group);
  for (const id of [group,channel]) assert(/^-[1-9][0-9]*$/.test(id) && Number.isSafeInteger(Number(id)));
  const a=new Account('alice',cfg.a), b=new Account('bob',cfg.b);
  const socket=b.dir+'/receiver.sock';
  assert(Buffer.byteLength(socket)<108);
  const server=createServer(receiver);
  const hook=(name,policy)=>({name,url:'http+unix://localhost/'+name,secret:signing,...policy});
  const common={chat:Number(channel),events:['new','edited','deleted']};
  let failed=false;
  try {
    step('managed listener and two independent authorizations');
    await launchManager();
    await a.start(); await b.start();
    step('account and chat authorization boundaries');
    await a.request('/chats?limit=1','GET',undefined,null,[401]);
    const feed=a.grant('feed',['--chat',channel,'--scope','messages:read']);
    await a.request('/chats/'+group+'/messages','GET',undefined,feed,[403]);
    await a.request('/tdlib/getMe','POST',{},feed,[403]);
    await b.request('/tdlib/getMe','POST',{},a.token,[401]);
    await a.request('/chats/'+channel+'/messages','POST',{},feed,[403]);
    step('test chat membership and existing history');
    for (const user of [a,b]) {
      await user.request('/chats?limit=10');
      const state=await user.td('getCurrentState');
      assert(Array.isArray(state.updates));
      for (const [id,kind] of [[channel,'channel'],[group,'supergroup']]) {
        assert((await user.request('/chats/'+id)).type===kind);
        const chat = await user.td('getChat',{chat_id:id});
        const info = await user.td('getSupergroup',{supergroup_id:chat.type.supergroup_id});
        assert(!info.usernames?.active_usernames?.length && !info.has_location);
        assert(info.status['@type']===(user===a?'chatMemberStatusCreator':'chatMemberStatusMember'));
        if (user===a) {
          const full=await user.td('getSupergroupFullInfo',{supergroup_id:chat.type.supergroup_id});
          assert(full.member_count===2 && !full.linked_chat_id);
        }
        const page=await user.request('/chats/'+id+'/messages?limit=5');
        assert(page.data.length>0);
      }
    }
    for(const [from,to] of [[a,b],[b,a]]) {
      const dm=await from.td('createPrivateChat',{user_id:to.id,force:false});
      assert(String(dm.id)===to.id);
    }
    await a.request('/chats/'+channel+'/messages?limit=1','GET',undefined,feed);
    step('restricted application, bearer denial and cancelled phone and QR challenges');
    await applicationTest(a,group);
    step('signed webhook receiver');
    await b.stop();
    server.listen(socket);
    await once(server,'listening');
    b.cli(['webhook','configure'],JSON.stringify([hook('body',{...common,payload:'message'}),
      hook('notice',common),hook('group',{chat:Number(group),events:common.events}),
      hook('account',{account_updates:true,payload:'update'})]));
    await b.launch();
    step('channel create, read, scoped view, edit, delete and signed webhook retry');
    await lifecycle(a,b,channel,channel,run,true);
    step('group and two-way direct messages');
    await lifecycle(a,b,group,group,run+' group',false);
    await lifecycle(a,b,b.id,a.id,run+' dm',false);
    await lifecycle(b,a,a.id,b.id,run+' reply',false);
    step('media upload and independent signed download');
    await documentTest(a,b,group);
    step('group event stream, poll vote, close and removal');
    await pollTest(a,b,group);
    step('create, rename, invite, verify and delete disposable group and channel');
    await administration(a,b,false);
    await administration(a,b,true);
    assert(!receiverError);
  } finally {
    cleaning=true;
    for (const erase of [...cleanup].reverse()) {
      try {await erase();} catch {failed=true;}
    }
    await stopManager();
    for (const user of [b,a]) {
      try {await user.shutdown();} catch {failed=true;}
    }
    if (server.listening) {
      server.closeAllConnections();
      server.close();
    }
    if (failed) console.error('LiveTest cleanup incomplete. Inspect dedicated test accounts.');
    assert(!failed);
  }
  console.log('Successful bridge calls: '+[...verifiedMethods].sort().join(', '));
  console.log('LiveTest passed');
}
main().catch(e=>{
  // Avoid stack traces or CLI stderr, which could contain private data.
  console.error('LiveTest failed during '+phase+(/^HTTP [0-9]{3}$/.test(e.message)?' ('+e.message+')':''));
  process.exitCode=1;
}).finally(()=>clearTimeout(deadline));
