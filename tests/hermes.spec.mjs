import {test,expect} from '@playwright/test';
import {spawn} from 'node:child_process';
import {mkdtemp,mkdir,writeFile,readFile,rm,chmod} from 'node:fs/promises';
import {resolve,join} from 'node:path';
import {serverReady,stopChild} from './support/cleanup.mjs';
const base='http://127.0.0.1:4472';
const binary=resolve(process.env.AGENTWORKS_TEST_BINARY||'target/debug/agentworks');
let dir,server;
async function api(path,body,method){
 const response=await fetch(base+path,{method:method||(body===undefined?'GET':'POST'),headers:{Origin:base,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body)});
 if(!response.ok)throw Error(await response.text());return response.json();
}
// A stand-in for the Hermes CLI: the config/auth commands Agentworks runs, and a minimal
// ACP agent whose prompt makes one MCP tool call under Hermes's tool naming.
const FAKE_HERMES=`#!/usr/bin/env python3
import sys,json,os,uuid
home=os.environ.get('HERMES_HOME') or os.path.expanduser('~/.hermes')
state_path=os.path.join(home,'fake-state.json')
def load():
 try: return json.load(open(state_path))
 except Exception: return {'config':{},'creds':[]}
def save(state):
 os.makedirs(home,exist_ok=True);json.dump(state,open(state_path,'w'))
 with open(os.path.join(home,'config.yaml'),'w') as f:
  for k,v in state['config'].items(): f.write(k.split('.')[-1]+': '+v+'\\n')
args=sys.argv[1:];state=load()
if args==['config','path']: print(os.path.join(home,'config.yaml'));sys.exit(0)
if args[:2]==['config','get']:
 if args[2] in state['config']: print(state['config'][args[2]]);sys.exit(0)
 print('Config key not set: '+args[2]);sys.exit(1)
if args[:2]==['config','set']: state['config'][args[2]]=args[3];save(state);print('set');sys.exit(0)
if args==['auth','list']:
 for p in state['creds']: print(p+' (1 credentials):');print('  #1 '+p+'-oauth-1 oauth')
 sys.exit(0)
if args[:2]==['auth','add']:
 assert args[3:]==['--no-browser'],args
 print('Open https://auth.example.test/device and enter code WXYZ-1234',flush=True)
 print('Press Enter once approved',flush=True)
 sys.stdin.readline()
 state['creds'].append(args[2]);save(state);print('Signed in to '+args[2],flush=True);sys.exit(0)
assert args==['acp'],args
def send(m): sys.stdout.write(json.dumps(m)+'\\n');sys.stdout.flush()
for line in sys.stdin:
 r=json.loads(line);m=r.get('method');p=r.get('params',{})
 if 'id' not in r: continue
 if m=='initialize': out={'protocolVersion':1,'agentCapabilities':{'loadSession':True,'sessionCapabilities':{'resume':{}}},'authMethods':[]}
 elif m in ('session/new','session/load','session/resume'):
  out={'sessionId':p.get('sessionId') or str(uuid.uuid4()),'configOptions':[{'id':'model','name':'Model','category':'model','type':'select','currentValue':'openai-codex:gpt-6.2-sol','options':[{'value':'openai-codex:gpt-6.2-sol','name':'Codex · gpt-6.2-sol'}]}]}
 elif m=='session/prompt':
  sid=p['sessionId']
  send({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':sid,'update':{'sessionUpdate':'tool_call','toolCallId':'t1','title':'mcp__editor_agentworks_b2502912__send_message','kind':'other','status':'completed','rawInput':{'to':'orchestrator'}}}})
  send({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':sid,'update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'sent'}}}})
  out={'stopReason':'end_turn'}
 else:
  send({'jsonrpc':'2.0','id':r['id'],'error':{'code':-32601,'message':'unsupported'}});continue
 send({'jsonrpc':'2.0','id':r['id'],'result':out})
`;
test.beforeAll(async()=>{
 await mkdir('.cache',{recursive:true});dir=await mkdtemp(resolve('.cache/hermes-fixture-'));
 await writeFile(join(dir,'hermes'),FAKE_HERMES);await chmod(join(dir,'hermes'),0o755);
 await mkdir(join(dir,'system-home'));
 server=spawn(binary,[],{env:{...process.env,AGENTWORKS_LOGIN_ENV:'0',AGENTWORKS_BIND:'127.0.0.1',AGENTWORKS_PORT:'4472',AGENTWORKS_ROOTS:dir,AGENTWORKS_RUNTIME_DIR:dir,AGENTWORKS_CATALOG_PATH:join(dir,'catalog.json'),AGENTWORKS_DB_PATH:join(dir,'sessions.sqlite3'),AGENTWORKS_HERMES_PATH:join(dir,'hermes'),HERMES_HOME:join(dir,'system-home')},stdio:['ignore','pipe','pipe']});
 let log='';server.stdout.on('data',b=>log+=b);server.stderr.on('data',b=>log+=b);
 await expect.poll(async()=>{if(server.exitCode!==null)throw Error(log);return serverReady(server,base);}).toBe(true);
});
test.afterAll(async()=>{await stopChild(server);if(dir)await rm(dir,{recursive:true,force:true});});

test('Hermes harnesses are opt in, report their homes and sign the managed home in',async({page})=>{
 await page.goto(base+'/?settings');
 await page.locator('#settings-tab-models').click();
 const system=page.locator('section[aria-labelledby="harness-title-hermes"]');
 const managed=page.locator('section[aria-labelledby="harness-title-hermes-managed"]');
 await expect(system.locator('.harness-state')).toHaveText('Off · opt in to offer in new sessions');
 await expect(managed.locator('.harness-state')).toHaveText('Off · opt in to offer in new sessions');
 await system.locator('[data-visible="hermes"]').click();
 await managed.locator('[data-visible="hermes-managed"]').click();
 // System: the user's own home, read without changing it. Unset borrowing is Hermes's default: on.
 await expect(system.locator('.hermes-status').first()).toHaveText('Home '+join(dir,'system-home'));
 await expect(system.getByText('Not signed in')).toBeVisible();
 await expect(system.getByText('Borrows Claude Code and Codex CLI logins')).toBeVisible();
 await expect(system.locator('#hermes-signin')).toHaveCount(0);
 // Managed: nothing exists until first use, and reading status must not create it.
 await expect(managed.getByText('set up on first sign-in or session')).toBeVisible();
 await expect(readFile(join(dir,'.agentworks/hermes/config.yaml'))).rejects.toThrow();
 await managed.locator('#hermes-signin-provider').selectOption('openai-codex');
 await managed.locator('#hermes-signin').click();
 await expect(page.locator('#hermes-auth-terminal')).toBeVisible();
 await expect(page.locator('#hermes-auth-title')).toHaveText('Sign in · ChatGPT / Codex subscription');
 await expect(page.locator('#hermes-auth-surface')).toContainText('WXYZ-1234');
 await page.locator('#hermes-auth-surface').click();await page.keyboard.press('Enter');
 await expect(page.locator('#hermes-auth-status')).toHaveText('Sign-in completed');
 // The finished sign-in refreshes the status; the home was prepared before it ran.
 await expect(managed.getByText('Signed in · openai-codex')).toBeVisible();
 await expect(managed.getByText('Login borrowing off')).toBeVisible();
 await expect(managed.locator('.hermes-status').first()).toHaveText('Home '+join(dir,'.agentworks/hermes'));
 // Signing in again starts a fresh run rather than showing the finished one.
 await managed.locator('#hermes-signin-provider').selectOption('nous');
 await managed.locator('#hermes-signin').click();
 await expect(page.locator('#hermes-auth-status')).toHaveText('Sign-in running');
 await page.locator('#hermes-auth-surface').click();await page.keyboard.press('Enter');
 await expect(managed.getByText('Signed in · openai-codex, nous')).toBeVisible();
 await managed.locator('#hermes-signin-provider').selectOption('nous');
 await managed.locator('#hermes-signin').click();
 await expect(page.locator('#hermes-auth-status')).toHaveText('Sign-in running');
 await page.locator('#hermes-auth-stop').click();
 await expect(page.locator('#hermes-auth-status')).toHaveText('Sign-in stopped');
 const config=await readFile(join(dir,'.agentworks/hermes/config.yaml'),'utf8');
 expect(config).toContain('adopt_external_logins: false');expect(config).toContain('unmanaged_idle_exit_seconds: 60');
 await page.locator('#save-settings').click();
 await expect.poll(async()=>(await api('/api/settings')).shownProviders.sort()).toEqual(['hermes','hermes-managed']);
});

test('Hermes MCP tool cards are readable and the picker follows opt-in',async({page})=>{
 await api('/api/settings',{roots:[dir],shownProviders:['hermes']},'PUT');
 const created=await api('/api/sessions',{provider:'hermes',cwd:dir,title:'Hermes tools'});
 await expect.poll(async()=>(await api('/api/sessions/'+created.id)).session.status).toBe('idle');
 await api(`/api/sessions/${created.id}/prompt`,{text:'Send a message',requestId:crypto.randomUUID()});
 await expect.poll(async()=>(await api('/api/sessions/'+created.id)).events.some(e=>(e.data?.update??e.data)?.sessionUpdate==='tool_call')).toBe(true);
 // Headers are derived and never stored; the browser receives them with its live snapshot.
 await page.goto(base+'/?session='+created.id);
 // Tool cards may sit in a collapsed group; the heading text is what matters here.
 await expect(page.locator('.tool-title',{hasText:'agentworks · send_message'})).toBeAttached();
 await expect(page.locator('.tool-title',{hasText:'agentworks · send_message'})).toHaveAttribute('title','mcp__editor_agentworks_b2502912__send_message');
 // The picker lists the opted-in harness and leaves the other out.
 await page.locator('#new-session').click();await expect(page.locator('#create-dialog')).toBeVisible();
 const options=await page.locator('#provider option').evaluateAll(list=>list.map(o=>o.value));
 expect(options).toContain('hermes');expect(options).not.toContain('hermes-managed');
});
