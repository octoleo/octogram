// Real package, two isolated TDLib processes and a local signed webhook receiver.
// No remote response body, identifier, challenge or account state enters CI logs.
import { spawn, execFileSync } from 'node:child_process';
import { createHmac, randomBytes } from 'node:crypto';
import { existsSync, lstatSync, readFileSync, unlinkSync } from 'node:fs';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { resolve } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';

process.umask(0o077);
const root = resolve(process.env.HOME, '.local/state/octogram-live');
const exe = resolve(process.argv[2] || './octogram');
const run = 'og-' + randomBytes(8).toString('hex');
const signing = randomBytes(32).toString('hex');
let phase = 'setup';
const cleanup = new Set();
const events = [];
let rejected, retried = false, receiverError = false;
const assert = condition => { if (!condition) throw Error('assertion'); };
function step(name) {
  phase = name;
  console.log('LiveTest - ' + name);
}
async function eventually(check) {
  for (let i = 0; i < 60; i++) {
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

class Account {
  constructor(role, id) {
    this.dir = root + '/' + role;
    this.id = id;
    this.args = ['--state-dir',this.dir];
    this.grants = [];
    assert(/^[1-9][0-9]+$/.test(id) && Number.isSafeInteger(Number(id)));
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
      'tdlib:client,chats:create,chats:read,chats:manage,members:manage,messages:read,messages:send,messages:edit,messages:delete,media:read,media:send,media:sign,events:read']);
    this.child = spawn(exe,[...this.args,'serve','--listen','127.0.0.1:0'],{stdio:['ignore','ignore','pipe']});
    this.exited = once(this.child, 'exit');
    let log = '';
    this.child.stderr.on('data', buf => {
      log = (log + buf).slice(-2048);
      const addr = log.match(/OctoGram listening on (127\.0\.0\.1:[0-9]+)/);
      if (addr) this.url = 'http://' + addr[1];
    });
    await eventually(() => { assert(this.child.exitCode === null); return !!this.url; });
    const me = await this.td('getMe');
    assert(String(me.id) === this.id && me.phone_number === undefined);
  }
  async request(path, method = 'GET', body, token = this.token, expected = null) {
    const headers = token ? {authorization:'Bearer ' + token} : {};
    if (body && !(body instanceof FormData)) {
      headers['content-type']='application/json';
      body = JSON.stringify(body);
    }
    const response = await fetch(this.url+'/v1'+path,{method,headers,body,
        redirect:'error',signal:AbortSignal.timeout(135000)});
    if (expected !== null) {
      assert(expected.includes(response.status));
      await response.body?.cancel();
      return;
    }
    if (!response.ok) throw Error('HTTP ' + response.status);
    if (response.status === 204) return;
    return response.json();
  }
  td(method, body = {}) {return this.request('/tdlib/'+method,'POST',body);}
  async shutdown() {
    if (this.child && this.child.exitCode === null) {
      this.child.kill('SIGTERM');
      const kill = setTimeout(() => this.child.kill('SIGKILL'),45000);
      try { await this.exited; } finally { clearTimeout(kill); }
    }
    for (const id of this.grants) this.cli(['token','revoke',id]);
  }
}

function track(account, chat, id) {
  assert(/^[1-9][0-9]+$/.test(id));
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
    await eventually(() => retried && events.some(e=>matching(e,'new') && e.path==='/notice')
      && events.some(e=>matching(e,'new') && e.path==='/body' && e.message?.text===run)
      && events.some(e=>e.path==='/account' && e.update_type==='updateNewMessage'
        && String(e.update?.message?.id)===msg.id && String(e.update.message.chat_id)===peer));
    const ids = new Set(events.filter(e=>matching(e,'new')).map(e=>e.event_id));
    assert(ids.size===1);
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
  assert(signed.url.startsWith('/v1'+path+'?ticket='));
  const response = await fetch(b.url+signed.url,{redirect:'error',signal:AbortSignal.timeout(90000)});
  assert(response.ok && await response.text()===run);
  await erase();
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
  const added = await a.td('addChatMember',{chat_id,user_id:Number(b.id),forward_limit:0});
  assert(added.failed_to_add_members.length===0);
  const member = await a.td('getChatMember',{chat_id,member_id:{'@type':'messageSenderUser',user_id:Number(b.id)}});
  assert(member.status['@type']==='chatMemberStatusMember');
  await erase();
}

async function main() {
  assert(process.env.OCTOGRAM_GITHUB_LIVE==='1' && Number(process.versions.node.split('.')[0])>=20);
  const cfg=JSON.parse(readFileSync(root+'/targets.json','utf8'));
  const {channel,group}=cfg;
  assert(cfg.a!==cfg.b && channel!==group);
  for (const id of [group,channel]) assert(/^-[1-9][0-9]+$/.test(id) && Number.isSafeInteger(Number(id)));
  const a=new Account('a',cfg.a), b=new Account('b',cfg.b);
  const socket=b.dir+'/receiver.sock';
  assert(Buffer.byteLength(socket)<108);
  if (existsSync(socket)) {assert(lstatSync(socket).isSocket());unlinkSync(socket);}
  const server=createServer(receiver);
  server.listen(socket);
  await once(server,'listening');
  const hook=(name,policy)=>({name,url:'http+unix://localhost/'+name,secret:signing,...policy});
  const common={chat:Number(channel),events:['new','edited','deleted']};
  let failed=false;
  try {
    // Both state directories belong exclusively to these tests.
    b.cli(['webhook','configure'],JSON.stringify([hook('body',{...common,payload:'message'}),
      hook('notice',common),hook('account',{account_updates:true,payload:'update'})]));
    step('two independent authorizations');
    await a.start(); await b.start();
    for (const user of [a,b]) {
      await user.request('/chats?limit=10');
      const state=await user.td('getCurrentState');
      assert(Array.isArray(state.updates));
      for (const [id,kind] of [[channel,'channel'],[group,'supergroup']]) {
        assert((await user.request('/chats/'+id)).type===kind);
        const page=await user.request('/chats/'+id+'/messages?limit=5');
        assert(page.data.length>0);
      }
    }
    step('account and chat authorization boundaries');
    const feed=a.grant('feed',['--chat',channel,'--scope','messages:read']);
    await a.request('/chats/'+channel+'/messages?limit=1','GET',undefined,feed);
    await a.request('/chats/'+group+'/messages','GET',undefined,feed,[403]);
    await a.request('/tdlib/getMe','POST',{},feed,[403]);
    await b.request('/tdlib/getMe','POST',{},a.token,[401]);
    await a.request('/chats/'+channel+'/messages','POST',{text:run},feed,[403]);
    step('channel create, read, edit, delete and signed webhook retry');
    await lifecycle(a,b,channel,channel,run,true);
    step('group and two-way direct messages');
    await lifecycle(a,b,group,group,run+' group',false);
    await lifecycle(a,b,b.id,a.id,run+' dm',false);
    await lifecycle(b,a,a.id,b.id,run+' reply',false);
    step('media upload and independent signed download');
    await documentTest(a,b,group);
    step('create, rename, invite, verify and delete disposable group and channel');
    await administration(a,b,false);
    await administration(a,b,true);
    assert(!receiverError);
  } finally {
    for (const erase of [...cleanup].reverse()) {
      try {await erase();} catch {failed=true;}
    }
    for (const user of [b,a]) {
      try {await user.shutdown();} catch {failed=true;}
    }
    server.closeAllConnections();
    server.close();
    try {b.cli(['webhook','configure'],'[]');} catch {failed=true;}
    if (failed) console.error('LiveTest cleanup incomplete. Inspect dedicated test accounts.');
    assert(!failed);
  }
  console.log('LiveTest passed');
}
main().catch(e=>{
  // Avoid stack traces or CLI stderr, which could contain private data.
  console.error('LiveTest failed during '+phase+(/^HTTP [0-9]{3}$/.test(e.message)?' ('+e.message+')':''));
  process.exitCode=1;
});
