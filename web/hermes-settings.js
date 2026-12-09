// Settings → Harnesses: status and sign-in for the Hermes · System and Hermes · Managed harnesses.
// Status comes from Hermes's own CLI on this server (both harnesses are local only).
import {setupTerminal} from './terminal.js';

const SIGN_IN_PROVIDERS = [
  ['openai-codex', 'ChatGPT / Codex subscription'],
  ['nous', 'Nous Portal'],
  ['anthropic', 'Anthropic'],
  ['openrouter', 'OpenRouter API key'],
];

export function setupHermesSettings({$, el, api, socketUrl}) {
  const statusPath = id => `/api/hermes/${encodeURIComponent(id)}/status`;
  const authPath = id => `/api/hermes/${encodeURIComponent(id)}/auth`;
  const views = new Map();
  let auth = null, attempts = 0;
  const terminal = setupTerminal({
    $: id => $(id === 'session-terminal' ? 'hermes-auth-terminal' : id.replace(/^terminal-/, 'hermes-auth-')),
    api, socketUrl, tabs: false, getActive: () => auth,
    runningStatus: 'Sign-in running',
    exitStatus: frame => {
      // A finished sign-in changes what the status lines report.
      if (auth) views.get(auth.harness)?.refresh();
      return frame.code === 0 ? 'Sign-in completed' : frame.code == null ? 'Sign-in stopped' : 'Sign-in failed';
    },
    endpoint: () => authPath(auth.harness) + '?provider=' + encodeURIComponent(auth.provider),
    eventsEndpoint: () => authPath(auth.harness) + '/events?provider=' + encodeURIComponent(auth.provider),
  });
  $('hermes-auth-close').onclick = () => { $('hermes-auth-terminal').hidden = true; };

  function line(parts) {
    const p = el('p', 'hermes-status');
    parts.forEach((part, i) => {
      if (i) p.append(document.createTextNode(' · '));
      if (typeof part === 'string') p.append(document.createTextNode(part));
      else { const span = el('span', '', part.text); span.dataset.ok = String(part.ok); if (part.title) span.title = part.title; p.append(span); }
    });
    return p;
  }

  function describe(provider, status) {
    const managed = provider.id === 'hermes-managed';
    if (!status.installed) return [line(['Hermes isn’t installed on this server. Install Hermes Agent or set AGENTWORKS_HERMES_PATH.'])];
    const home = status.home || (managed ? 'the managed Hermes home' : 'your Hermes home');
    if (status.exists === false)
      return [line([`Home ${home}`]), line([{text: 'Not signed in', ok: false}, {text: 'Login borrowing off', ok: true}, 'set up on first sign-in or session'])];
    const signedIn = status.credentials || [];
    const parts = [signedIn.length
      ? {text: 'Signed in · ' + signedIn.map(c => c.provider).join(', '), ok: true}
      : {text: 'Not signed in', ok: false}];
    if (status.modelProvider) parts.push(`Model provider ${status.modelProvider}`);
    if (status.adoptExternalLogins === true)
      parts.push({text: 'Borrows Claude Code and Codex CLI logins', ok: false,
        title: 'Their refresh tokens rotate, so a Hermes refresh can log out Claude and Codex sessions. Set auth.adopt_external_logins: false in this home’s config.yaml and sign Hermes in with hermes auth add.'});
    else if (status.adoptExternalLogins === false) parts.push({text: 'Login borrowing off', ok: true});
    return [line([`Home ${home}`]), line(parts)];
  }

  function render(provider, body) {
    if (provider.id !== 'hermes' && provider.id !== 'hermes-managed') return;
    const box = el('div', 'hermes-status-box');
    box.setAttribute('aria-live', 'polite');
    body.append(box);
    let generation = 0;
    const refresh = async () => {
      const gen = ++generation;
      box.replaceChildren(line(['Checking Hermes…']));
      try {
        const status = await api(statusPath(provider.id));
        if (gen === generation) box.replaceChildren(...describe(provider, status));
      } catch (error) {
        if (gen === generation) box.replaceChildren(line([{text: 'Could not read Hermes status: ' + error.message, ok: false}]));
      }
    };
    views.set(provider.id, {refresh});
    refresh();
    if (provider.id !== 'hermes-managed') {
      body.append(el('p', 'field-note', 'Sign this home in yourself with hermes auth add; Agentworks never changes it.'));
      return;
    }
    // Sign-in controls share one row: provider choice, then the action.
    const row = el('div', 'hermes-signin'), select = el('select'), button = el('button', 'settings-action', 'Sign in');
    select.id = 'hermes-signin-provider';select.setAttribute('aria-label', 'Hermes sign-in provider');
    for (const [value, name] of SIGN_IN_PROVIDERS) { const option = el('option', '', name); option.value = value; select.append(option); }
    button.type = 'button';button.id = 'hermes-signin';
    button.disabled = !provider.installed;
    button.onclick = () => {
      // A new ID per click makes the terminal ask the server, which reattaches a running
      // sign-in for this provider or starts a fresh one.
      auth = {id: `${provider.id}:${select.value}:${++attempts}`, harness: provider.id, provider: select.value};
      $('hermes-auth-title').textContent = 'Sign in · ' + select.selectedOptions[0].textContent;
      row.after($('hermes-auth-terminal'));
      $('hermes-auth-terminal').hidden = false;
      $('hermes-auth-surface').scrollIntoView({block: 'center'});
      terminal.open();
    };
    row.append(select, button);body.append(row);
  }

  return {render};
}
