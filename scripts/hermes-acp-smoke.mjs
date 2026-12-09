// Opt-in integration with an installed Hermes Agent (`hermes acp`).
// Uses isolated Agentworks state on port 4462. No model calls unless --prompt is supplied.
//
//   --managed   use `hermes-managed`, with its home under .cache/hermes-acp-managed-runtime. It is
//               kept between runs: a new Hermes home installs its own Python runtime in a detached
//               background process. The home is signed out, so only session creation and resume
//               are checked unless you sign it in.
//   --prompt    send real turns, check the reply and that context survives suspend/resume
//               (consumes usage on the Hermes home's provider)
//
// The system entry uses the caller's HERMES_HOME (or ~/.hermes). Point HERMES_HOME at a test
// home with `auth.adopt_external_logins: false` to keep borrowed CLI logins out of it.
import assert from 'node:assert/strict';
import {spawn, spawnSync} from 'node:child_process';
import {mkdtemp, mkdir, readFile} from 'node:fs/promises';
import {resolve, join} from 'node:path';
import {serverReady, stopChild, removeFixture} from '../tests/support/cleanup.mjs';

const provider = process.argv.includes('--managed') ? 'hermes-managed' : 'hermes';
await mkdir('.cache', {recursive: true});
const fixture = await mkdtemp(resolve('.cache/hermes-acp-'));
const work = join(fixture, 'work');
const runtime = provider === 'hermes-managed' ? resolve('.cache/hermes-acp-managed-runtime') : fixture;
await mkdir(runtime, {recursive: true});
await mkdir(work);
const base = 'http://127.0.0.1:4462';
const binary = resolve(process.env.AGENTWORKS_TEST_BINARY || 'target/debug/agentworks');
let server, log = '';
async function api(path, body, method) {
  const response = await fetch(base + path, {method: method || (body === undefined ? 'GET' : 'POST'), headers: {Origin: base, 'Content-Type': 'application/json'}, body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(120000)});
  const result = await response.text(); assert(response.ok, result); return JSON.parse(result);
}
async function until(fn, ms = 180000) {
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) { const value = await fn(); if (value) return value; await new Promise(ok => setTimeout(ok, 250)); }
  throw Error('Hermes check timed out: ' + log.slice(-4000));
}
const snapshot = id => api('/api/sessions/' + id);
async function ready(id) { return until(async () => { const s = await snapshot(id); assert.notEqual(s.session.status, 'error', JSON.stringify(s.events.slice(-5))); return s.session.status === 'idle' && s; }); }
const replies = s => s.events.filter(e => e.kind === 'acp').map(e => e.data.update ?? e.data).filter(u => u.sessionUpdate === 'agent_message_chunk').map(u => u.content?.text || '').join('');
const native = s => s.events.findLast(e => e.kind === 'provider_session')?.data.id;
async function turn(id, text) {
  const before = replies(await snapshot(id)).length;
  await api(`/api/sessions/${id}/prompt`, {text, requestId: crypto.randomUUID()});
  const s = await ready(id);
  assert(!s.events.some(e => e.kind === 'error'), JSON.stringify(s.events.slice(-10)));
  return replies(s).slice(before);
}
try {
  server = spawn(binary, [], {env: {...process.env, AGENTWORKS_BIND: '127.0.0.1', AGENTWORKS_PORT: '4462', AGENTWORKS_ROOTS: work, AGENTWORKS_RUNTIME_DIR: runtime, AGENTWORKS_CATALOG_PATH: join(fixture, 'catalog.json'), AGENTWORKS_DB_PATH: join(fixture, 'sessions.sqlite3')}, stdio: ['ignore', 'pipe', 'pipe']});
  server.stdout.on('data', b => log += b); server.stderr.on('data', b => log += b);
  await until(() => { assert.equal(server.exitCode, null, log); return serverReady(server, base); });

  const entry = s => s.providers.find(p => p.id === provider);
  let status = await api('/api/status');
  assert(entry(status)?.installed, `${provider} is not installed: put hermes on PATH or set AGENTWORKS_HERMES_PATH`);
  assert.equal(entry(status).optIn, true); assert.equal(entry(status).localOnly, true);
  assert.equal(entry(status).hidden, true, 'Hermes must be hidden until opted in');
  await api('/api/settings', {roots: [work], shownProviders: [provider]}, 'PUT');
  status = await api('/api/status');
  assert.equal(entry(status).hidden, false);
  assert.equal(status.providers.find(p => p.id === (provider === 'hermes' ? 'hermes-managed' : 'hermes')).hidden, true);
  console.log('PASS: opt-in visibility');

  const started = Date.now();
  const created = await api('/api/sessions', {provider, cwd: work, title: 'Hermes ACP smoke'});
  let current = await ready(created.id); const id = native(current);
  assert(id, 'ACP must supply a native session ID');
  console.log(`PASS: native ACP session created in ${Date.now() - started} ms`, id);
  if (provider === 'hermes-managed') {
    const config = await readFile(join(runtime, '.agentworks/hermes/config.yaml'), 'utf8');
    assert.match(config, /adopt_external_logins: false/); assert.match(config, /unmanaged_idle_exit_seconds: 60/);
    console.log('PASS: managed home configured');
  }
  if (process.argv.includes('--prompt')) {
    assert((await turn(created.id, 'Remember the marker amber-orchid-731. Reply with only that marker. Do not use any tools.')).includes('amber-orchid-731'));
    console.log('PASS: real reply');
  }
  await api(`/api/sessions/${created.id}/suspend`, {});
  assert.equal((await snapshot(created.id)).session.status, 'suspended');
  await api(`/api/sessions/${created.id}/resume`, {});
  current = await ready(created.id); assert.equal(native(current), id, 'Resume must retain native session ID');
  console.log('PASS: suspend/resume preserves ACP session ID');
  if (process.argv.includes('--prompt')) {
    assert((await turn(created.id, 'What marker did I ask you to remember? Reply with only the marker. Do not use tools.')).includes('amber-orchid-731'));
    console.log('PASS: resumed conversation remembers prior context');
  }
} finally {
  await stopChild(server);
  // The managed home's gateway outlives the ACP process. The system home's may be the user's
  // own, so it is left alone.
  if (provider === 'hermes-managed')
    spawnSync(process.env.AGENTWORKS_HERMES_PATH || 'hermes', ['gateway', 'stop'], {env: {...process.env, HERMES_HOME: join(runtime, '.agentworks/hermes')}, stdio: 'ignore', timeout: 60000});
  await removeFixture(fixture);
}
