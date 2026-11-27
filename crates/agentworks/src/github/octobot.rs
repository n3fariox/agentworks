//! Octobot event streams. An octobot server relays GitHub webhooks as thin change
//! hints (repository, kind, PR or issue number) to the GitHub users it notifies.
//!
//! A hint for a pull request fetches that one PR with this host's own credentials
//! and patches it into every cache that shows it: the shared PR pool, branch
//! snapshots, review-request membership and the PR browser. Only sessions that
//! show the PR are woken, and they refresh from those caches without another
//! request. While a stream is connected, polling for that account slows to a
//! reconciliation interval, except for PRs whose CI is still running, since
//! octobot sends no check events.
use super::{
    browser::{PENDING_REVIEW_FIELDS, pending_reviews},
    *,
};
use crate::secrets::ServiceCredentialError;
use agentworks_secrets::protected::Protected;
use futures::StreamExt;
use octobot_events::{
    client::{self, Cause, Update},
    sign::{AgentSigner, Signer},
};
use std::{path::PathBuf, sync::Arc};
use zeroize::Zeroizing;

const MAX_SERVERS: usize = 10;
/// Hints for one PR within this window share a single fetch. A review with many
/// comments arrives as a burst of hints. The window starts at the first hint and
/// is not extended, so a busy PR still refreshes within it.
const DEBOUNCE: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_secs(3)
};
/// PRs waiting for their fetch; beyond this, hints are dropped and polling covers them.
const MAX_PENDING: usize = 1024;
/// A dropped stream usually reconnects within seconds (an octobot deploy, a
/// network blip), so the GitHub tab warns only after this long. Errors only the
/// user can fix are shown at once.
const ALERT_GRACE_MS: u64 = 60_000;
pub(crate) const DEFAULT_POLL_MINUTES: u32 = 30;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Server {
    /// e.g. `https://octobot.example.com`
    pub endpoint: String,
    /// The GitHub connection whose login subscribes; hints name repositories on this host.
    pub host: String,
    pub login: String,
    pub enabled: bool,
    /// ssh-agent socket holding a key registered to `login`; the service's
    /// `SSH_AUTH_SOCK` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_socket: Option<String>,
    /// Reconciliation polling while connected; `DEFAULT_POLL_MINUTES` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_minutes: Option<u32>,
    /// Fingerprint of an SSH key stored with the secrets (a service credential, see
    /// `credential_owner`). It signs first; the agent remains a fallback. Set only by
    /// storing or removing the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_key: Option<String>,
}
/// A server's stored SSH key among the service credentials.
fn credential_owner(server_key: &str) -> String {
    format!("octobot:{server_key}")
}
fn key(endpoint: &str, login: &str) -> String {
    format!(
        "{}|{}",
        endpoint.trim().trim_end_matches('/').to_ascii_lowercase(),
        login.to_ascii_lowercase()
    )
}
impl Server {
    fn key(&self) -> String {
        key(&self.endpoint, &self.login)
    }
    fn poll_ms(&self) -> u64 {
        u64::from(self.poll_minutes.unwrap_or(DEFAULT_POLL_MINUTES)) * 60_000
    }
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    /// connecting, connected, disconnected or disabled
    state: &'static str,
    /// config, unreachable or ended, while disconnected
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connected_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_change_at: Option<u64>,
    changes: u64,
    /// The last hinted PR that could not be fetched; polling covers it.
    #[serde(skip_serializing_if = "Option::is_none")]
    hint_error: Option<String>,
    /// When the stream last stopped delivering hints: since it started or
    /// dropped, until it connects. Retries do not reset it.
    #[serde(skip_serializing_if = "Option::is_none")]
    unhealthy_since: Option<u64>,
}

struct Stream {
    server: Server,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
pub struct Supervisor {
    streams: std::sync::Mutex<HashMap<String, Stream>>,
    statuses: Arc<std::sync::Mutex<HashMap<String, Status>>>,
    /// Stored keys read from the secrets, by credential owner. Held until Agentworks
    /// stops, the server goes away or its key changes, or secrets are locked by hand,
    /// so reconnects work while secrets are idle-locked.
    held: Held,
    /// Raw GraphQL PRs served instead of GitHub, keyed by number, and how often each was fetched.
    #[cfg(test)]
    fake_prs: std::sync::Mutex<HashMap<u64, Value>>,
    #[cfg(test)]
    fetches: std::sync::Mutex<HashMap<u64, u32>>,
}
impl Drop for Supervisor {
    fn drop(&mut self) {
        for stream in self.streams.get_mut().unwrap().values() {
            stream.task.abort();
        }
    }
}

/// The reconciliation interval while a stream for this account is connected:
/// the longer of the server's setting and the host's polling interval.
pub(crate) fn live_interval(app: &App, host: &str, login: &str) -> Option<u64> {
    let supervisor = &app.github.octobot;
    let streams = supervisor.streams.lock().unwrap();
    let statuses = supervisor.statuses.lock().unwrap();
    streams
        .iter()
        .filter(|(key, s)| {
            s.server.host == host
                && s.server.login.eq_ignore_ascii_case(login)
                && statuses.get(*key).is_some_and(|s| s.state == "connected")
        })
        .map(|(_, s)| s.server.poll_ms())
        .max()
        .map(|live| live.max(poll_interval(app, host)))
}

/// Starts, restarts and stops streams to match the saved servers. A stream keeps
/// running only while its server and GitHub connection are both enabled.
pub(crate) fn sync(app: &App) {
    let config = app.catalog.lock().unwrap().data.github.clone();
    let wanted: HashMap<String, Server> = config
        .octobot
        .iter()
        .filter(|s| s.enabled && connection_enabled(&config, s))
        .map(|s| (s.key(), s.clone()))
        .collect();
    let supervisor = &app.github.octobot;
    supervisor.held.lock().unwrap().retain(|owner, held| {
        wanted.values().any(|server| {
            credential_owner(&server.key()) == *owner
                && server.stored_key.as_deref() == Some(held.fingerprint.as_str())
        })
    });
    let mut streams = supervisor.streams.lock().unwrap();
    let mut stopped = Vec::new();
    streams.retain(|key, stream| {
        let keep = wanted.get(key) == Some(&stream.server);
        if !keep {
            stream.task.abort();
            stopped.push(stream.server.clone());
        }
        keep
    });
    let mut statuses = supervisor.statuses.lock().unwrap();
    statuses.retain(|key, _| streams.contains_key(key));
    for (key, server) in wanted {
        if streams.contains_key(&key) {
            continue;
        }
        statuses.insert(
            key.clone(),
            Status {
                state: "connecting",
                unhealthy_since: Some(now()),
                ..Status::default()
            },
        );
        let task = tokio::spawn(run(
            app.clone(),
            server.clone(),
            key.clone(),
            supervisor.statuses.clone(),
        ));
        streams.insert(key, Stream { server, task });
    }
    drop((statuses, streams));
    for server in stopped {
        resume_polling(app, &server);
    }
}

/// Enabled servers whose hints are not arriving, for the GitHub tab's warning.
pub(crate) fn alerts(app: &App) -> Vec<Value> {
    let config = app.catalog.lock().unwrap().data.github.clone();
    let statuses = app.github.octobot.statuses.lock().unwrap().clone();
    let at = now();
    config
        .octobot
        .iter()
        .filter(|server| server.enabled)
        .filter_map(|server| {
            alert(
                server,
                statuses.get(&server.key()),
                connection_enabled(&config, server),
                at,
                poll_interval(app, &server.host),
            )
        })
        .collect()
}
fn alert(
    server: &Server,
    status: Option<&Status>,
    connection_enabled: bool,
    at: u64,
    poll_ms: u64,
) -> Option<Value> {
    let (cause, error, since, retry_at) = match status {
        None if !connection_enabled => (
            "connection",
            Some("The GitHub connection for this account is disabled".to_owned()),
            None,
            None,
        ),
        None => return None,
        Some(status) if status.state == "connected" => return None,
        Some(status) => {
            let since = status.unhealthy_since?;
            if status.cause != Some("config") && at.saturating_sub(since) < ALERT_GRACE_MS {
                return None;
            }
            (
                status.cause.unwrap_or("connecting"),
                status.error.clone(),
                Some(since),
                status.retry_at,
            )
        }
    };
    Some(
        json!({"endpoint":server.endpoint,"host":server.host,"login":server.login,
        "cause":cause,"error":error,"since":since,"retryAt":retry_at,"pollMinutes":poll_ms / 60_000}),
    )
}

fn connection_enabled(config: &Config, server: &Server) -> bool {
    config
        .connections
        .iter()
        .any(|c| c.enabled && c.host == server.host && c.login.eq_ignore_ascii_case(&server.login))
}

/// Sessions scheduled at the slow interval poll again within the normal one.
/// Cache lifetimes follow `live_interval`, so they shorten on their own.
fn resume_polling(app: &App, server: &Server) {
    let due = now() + poll_interval(app, &server.host);
    let _ =
        app.store
            .lock()
            .unwrap()
            .pull_in_account_tracking(&server.host, &server.login, due as i64);
}

/// OpenSSH 10.1+ puts every agent socket here, `ssh-agent`'s and those forwarded
/// into SSH sessions alike, each randomly named and gone when its session ends.
fn default_agent_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("HOME")?).join(".ssh/agent");
    dir.is_dir().then_some(dir)
}

/// Windows' OpenSSH agent service; the agent client speaks to it like a socket.
const WINDOWS_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

/// The agent a server signs through: its own setting, else the service's
/// `SSH_AUTH_SOCK`, else every agent in `~/.ssh/agent`, or on Windows the
/// OpenSSH agent service.
fn agent_path(socket: Option<&str>) -> Option<PathBuf> {
    socket
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("SSH_AUTH_SOCK")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(default_agent_dir)
        .or_else(|| cfg!(windows).then(|| PathBuf::from(WINDOWS_AGENT_PIPE)))
}

/// How a stream signs, and why its stored key was unusable at the last connect.
struct Signing {
    signer: Arc<dyn Signer>,
    stored_problem: Arc<std::sync::Mutex<Option<String>>>,
}

fn signing(app: &App, server: &Server) -> Result<Signing, String> {
    let agent = agent_path(server.agent_socket.as_deref()).map(|path| -> Arc<dyn Signer> {
        if path.is_dir() {
            Arc::new(AgentDirectory::new(path))
        } else {
            Arc::new(AgentSigner::new(path))
        }
    });
    let stored_problem = Arc::default();
    if server.stored_key.is_none() {
        let agent = agent.ok_or(
            "No ssh-agent found: this service has no SSH_AUTH_SOCK and there is no ~/.ssh/agent directory. Store an SSH key for this octobot server, or choose an agent socket or directory.",
        )?;
        return Ok(Signing {
            signer: agent,
            stored_problem,
        });
    }
    let owner = credential_owner(&server.key());
    let load: Load = {
        let (app, owner) = (app.clone(), owner.clone());
        Arc::new(move || crate::secrets::service_credential(&app, &owner))
    };
    Ok(Signing {
        signer: Arc::new(StoredKey {
            owner,
            load,
            held: app.github.octobot.held.clone(),
            agent,
            problem: Arc::clone(&stored_problem),
        }),
        stored_problem,
    })
}

type Held = Arc<std::sync::Mutex<HashMap<String, Arc<HeldKey>>>>;
type Load = Arc<dyn Fn() -> Result<Zeroizing<String>, ServiceCredentialError> + Send + Sync>;

/// A stored SSH key read from the secrets. Only its OpenSSH text is held, in
/// protected memory; a usable private key exists only while signing.
struct HeldKey {
    public: ssh_key::PublicKey,
    fingerprint: String,
    openssh: Protected,
}
impl HeldKey {
    fn new(openssh: &str) -> Result<Self, String> {
        let key = ssh_key::PrivateKey::from_openssh(openssh)
            .map_err(|_| "The stored SSH key could not be read; store it again.".to_owned())?;
        if key.is_encrypted() {
            return Err(
                "The stored SSH key is still encrypted; store it again with its passphrase.".into(),
            );
        }
        Ok(Self {
            fingerprint: key
                .public_key()
                .fingerprint(ssh_key::HashAlg::Sha256)
                .to_string(),
            public: key.public_key().clone(),
            openssh: Protected::new(openssh.as_bytes())?,
        })
    }
    fn sign(&self, msg: &[u8]) -> anyhow::Result<ssh_key::SshSig> {
        self.openssh.with(|bytes| {
            let key = ssh_key::PrivateKey::from_openssh(std::str::from_utf8(bytes)?)?;
            Signer::sign(&key, key.public_key(), msg)
        })
    }
}

/// Signs with the server's stored key, read from the secrets once and then held, and
/// falls back to an agent when there is one.
struct StoredKey {
    owner: String,
    load: Load,
    held: Held,
    agent: Option<Arc<dyn Signer>>,
    problem: Arc<std::sync::Mutex<Option<String>>>,
}
/// Starts the error a connect fails with when only the stored key could have signed.
const STORED_KEY_ERROR: &str = "stored SSH key unavailable: ";
impl StoredKey {
    fn key(&self) -> Result<Arc<HeldKey>, String> {
        if let Some(held) = self.held.lock().unwrap().get(&self.owner) {
            return Ok(held.clone());
        }
        let text = (self.load)().map_err(|error| match error {
            ServiceCredentialError::Locked => "Secrets are locked, so octobot cannot read its stored SSH key. Unlock secrets and the stream reconnects.".to_owned(),
            ServiceCredentialError::Missing => "The stored SSH key is missing; store it again.".into(),
            ServiceCredentialError::NeedsReentry => "The stored SSH key was saved under a different secrets key; store it again.".into(),
            ServiceCredentialError::Unavailable(error) => format!("Secret storage is unavailable: {error}"),
        })?;
        let key = Arc::new(HeldKey::new(&text)?);
        self.held
            .lock()
            .unwrap()
            .insert(self.owner.clone(), key.clone());
        Ok(key)
    }
}
impl Signer for StoredKey {
    fn keys(&self) -> anyhow::Result<Vec<ssh_key::PublicKey>> {
        let stored = self.key();
        *self.problem.lock().unwrap() = stored.as_ref().err().cloned();
        let mut keys: Vec<_> = stored.iter().map(|key| key.public.clone()).collect();
        // An unreachable agent only matters when the stored key is unusable too.
        if let Some(Ok(found)) = self.agent.as_ref().map(|agent| agent.keys()) {
            keys.extend(found);
        }
        match stored {
            Err(problem) if keys.is_empty() => anyhow::bail!("{STORED_KEY_ERROR}{problem}"),
            _ => Ok(keys),
        }
    }
    fn sign(&self, key: &ssh_key::PublicKey, msg: &[u8]) -> anyhow::Result<ssh_key::SshSig> {
        let held = self.held.lock().unwrap().get(&self.owner).cloned();
        match (held, &self.agent) {
            (Some(held), _) if held.public.key_data() == key.key_data() => held.sign(msg),
            (_, Some(agent)) => agent.sign(key, msg),
            _ => anyhow::bail!("the stored SSH key is no longer held"),
        }
    }
}

/// Lock now: drop every stored key held in memory. Open streams stay up; the next
/// connect needs secrets unlocked or an agent.
pub(crate) fn secrets_locked(app: &App) {
    app.github.octobot.held.lock().unwrap().clear();
}
/// Secrets were unlocked: streams waiting to read a stored key connect now rather
/// than at their next retry.
pub(crate) fn secrets_unlocked(app: &App) {
    let waiting: Vec<String> = {
        let supervisor = &app.github.octobot;
        let streams = supervisor.streams.lock().unwrap();
        let statuses = supervisor.statuses.lock().unwrap();
        streams
            .iter()
            .filter(|(key, stream)| {
                stream.server.stored_key.is_some()
                    && statuses.get(*key).is_none_or(|s| s.state != "connected")
            })
            .map(|(key, _)| key.clone())
            .collect()
    };
    for key in waiting {
        restart(app, &key);
    }
}
/// Restarts one running stream now; false when it is not running.
fn restart(app: &App, key: &str) -> bool {
    let removed = app.github.octobot.streams.lock().unwrap().remove(key);
    let Some(stream) = removed else {
        return false;
    };
    stream.task.abort();
    resume_polling(app, &stream.server);
    sync(app);
    true
}

#[cfg(unix)]
fn is_socket(path: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
}
#[cfg(not(unix))]
fn is_socket(path: &std::path::Path) -> bool {
    path.exists()
}

/// Every live agent in a directory. Sockets come and go with SSH sessions, so
/// each connect rescans: dead sockets are skipped, and each key signs through
/// the newest agent that holds it.
struct AgentDirectory {
    dir: PathBuf,
    holders: std::sync::Mutex<HashMap<String, PathBuf>>,
}
impl AgentDirectory {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            holders: Default::default(),
        }
    }
}
impl Signer for AgentDirectory {
    fn keys(&self) -> anyhow::Result<Vec<ssh_key::PublicKey>> {
        let mut sockets: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&self.dir)?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_socket(path))
            .map(|path| {
                let modified = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (modified, path)
            })
            .collect();
        if sockets.is_empty() {
            anyhow::bail!("no ssh-agent sockets in {}", self.dir.display());
        }
        sockets.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        let mut keys = Vec::new();
        let mut holders = HashMap::new();
        for (_, socket) in sockets {
            // A socket left behind by a closed session refuses connections.
            let Ok(found) = AgentSigner::new(&socket).keys() else {
                continue;
            };
            for key in found {
                let fingerprint = key.fingerprint(ssh_key::HashAlg::Sha256).to_string();
                if let std::collections::hash_map::Entry::Vacant(holder) =
                    holders.entry(fingerprint)
                {
                    holder.insert(socket.clone());
                    keys.push(key);
                }
            }
        }
        *self.holders.lock().unwrap() = holders;
        Ok(keys)
    }
    fn sign(&self, key: &ssh_key::PublicKey, msg: &[u8]) -> anyhow::Result<ssh_key::SshSig> {
        let fingerprint = key.fingerprint(ssh_key::HashAlg::Sha256).to_string();
        let socket = self.holders.lock().unwrap().get(&fingerprint).cloned();
        let socket = socket.ok_or_else(|| {
            anyhow::anyhow!("no agent in {} holds that key now", self.dir.display())
        })?;
        AgentSigner::new(socket).sign(key, msg)
    }
}

/// Agents worth offering on this host, the service's own first. Sockets inside
/// `~/.ssh/agent` change with every session, so that directory is offered instead.
fn agent_sockets() -> Vec<String> {
    let mut found_pipe = false;
    let mut candidates: Vec<PathBuf> = std::env::var_os("SSH_AUTH_SOCK")
        .filter(|s| !s.is_empty())
        .map(Into::into)
        .into_iter()
        .collect();
    candidates.extend(default_agent_dir());
    if cfg!(windows) {
        // A pipe is not a file to probe; offer it and let connecting tell.
        found_pipe = true;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        candidates.push(runtime.join("ssh-agent.socket"));
    }
    candidates.extend(home.map(|home| home.join(".1password/agent.sock")));
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        for name in ["gcr/ssh", "keyring/ssh", "gnupg/S.gpg-agent.ssh"] {
            candidates.push(runtime.join(name));
        }
    }
    let mut found = Vec::new();
    if found_pipe {
        found.push(WINDOWS_AGENT_PIPE.to_owned());
    }
    for path in candidates {
        let usable = path.is_dir() || is_socket(&path);
        let path = path.display().to_string();
        if usable && !found.contains(&path) {
            found.push(path);
        }
    }
    found
}

/// Turns a signing failure into what the user can do about it. A
/// passphrase-protected key works once it is unlocked into the agent;
/// Agentworks never asks for or stores the passphrase.
async fn explain(
    error: String,
    server: &Server,
    signer: &Arc<dyn Signer>,
    stored_problem: Option<String>,
) -> String {
    // The stored key signs first, so its problem is the one to fix.
    if let Some(problem) = stored_problem
        && (error.contains(STORED_KEY_ERROR) || error.contains("none of the signer's keys"))
    {
        return problem;
    }
    let agent = agent_path(server.agent_socket.as_deref())
        .map_or_else(String::new, |p| p.display().to_string());
    if error.contains("no ssh-agent sockets in") {
        return format!(
            "No ssh-agent is running in {agent}. Each SSH login with a forwarded agent, or ssh-agent started there, adds one. Log in or start ssh-agent, add your key with ssh-add, then reconnect."
        );
    }
    if error.contains("connecting to ssh-agent") {
        return format!(
            "Cannot reach the ssh-agent at {agent}. Start ssh-agent (for example the systemd user ssh-agent.socket), add your key with ssh-add, then reconnect."
        );
    }
    if error.contains("none of the signer's keys are registered") {
        let probe = signer.clone();
        let loaded = tokio::task::spawn_blocking(move || probe.keys().map(|keys| keys.len()))
            .await
            .ok()
            .and_then(Result::ok);
        return match loaded {
            Some(0) => format!(
                "The ssh-agent at {agent} has no keys loaded. Add your key with ssh-add (ssh-add -X if the agent is locked), then reconnect. A passphrase stays with the agent; Agentworks never asks for it."
            ),
            count => format!(
                "None of the {} in the ssh-agent at {agent} is registered on GitHub for {}. Add the right key with ssh-add, or register one under GitHub → Settings → SSH keys, then reconnect.",
                count.map_or("keys".into(), |n| format!(
                    "{n} key{}",
                    if n == 1 { "" } else { "s" }
                )),
                server.login
            ),
        };
    }
    error
}

async fn run(
    app: App,
    server: Server,
    key: String,
    statuses: Arc<std::sync::Mutex<HashMap<String, Status>>>,
) {
    match signing(&app, &server) {
        Ok(signing) => {
            follow(
                app,
                server,
                key,
                statuses,
                signing.signer,
                signing.stored_problem,
            )
            .await
        }
        Err(error) => {
            if let Some(status) = statuses.lock().unwrap().get_mut(&key) {
                status.state = "disconnected";
                status.cause = Some("config");
                status.error = Some(error);
                status.unhealthy_since.get_or_insert_with(now);
            }
        }
    }
}

async fn follow(
    app: App,
    server: Server,
    key: String,
    statuses: Arc<std::sync::Mutex<HashMap<String, Status>>>,
    signer: Arc<dyn Signer>,
    stored_problem: Arc<std::sync::Mutex<Option<String>>>,
) {
    let set = |f: &dyn Fn(&mut Status)| {
        if let Some(status) = statuses.lock().unwrap().get_mut(&key) {
            f(status);
        }
    };
    let probe = signer.clone();
    let mut updates = client::subscribe(
        client::Config {
            endpoint: server.endpoint.clone(),
            username: server.login.clone(),
            kinds: Vec::new(),
        },
        signer,
    );
    // Reading the stream never waits on GitHub: a stream that falls behind is
    // aborted by octobot. Fetches run beside it, one PR at a time.
    let (hints, queue) = tokio::sync::mpsc::channel::<(Repository, u64)>(MAX_PENDING);
    let read = async {
        let mut connected = false;
        while let Some(update) = updates.next().await {
            match update {
                // Polling ran at the normal interval while disconnected, so there is
                // nothing to resync: the slower interval applies from the next refresh.
                Update::Reset => {
                    connected = true;
                    set(&|s| {
                        s.state = "connected";
                        s.cause = None;
                        s.error = None;
                        s.retry_at = None;
                        s.connected_at = Some(now());
                        s.unhealthy_since = None;
                    });
                }
                Update::Change(change) => {
                    set(&|s| {
                        s.changes += 1;
                        s.last_change_at = Some(now());
                    });
                    // Pushes and commit comments outside a PR change nothing that is tracked.
                    let Some(number) = change.number.filter(|n| *n > 0 && *n <= i32::MAX as u64)
                    else {
                        continue;
                    };
                    let Some((owner, name)) = change
                        .repo
                        .split_once('/')
                        .filter(|(o, n)| valid_name(o) && valid_name(n))
                    else {
                        continue;
                    };
                    let repo = Repository {
                        host: server.host.clone(),
                        owner: owner.into(),
                        name: name.into(),
                    };
                    // A full queue means a storm; polling covers what is dropped.
                    let _ = hints.try_send((repo, number));
                }
                Update::Disconnected {
                    cause,
                    error,
                    retry_in,
                } => {
                    if std::mem::take(&mut connected) {
                        resume_polling(&app, &server);
                    }
                    let cause = match cause {
                        Cause::Config => "config",
                        Cause::Unreachable => "unreachable",
                        Cause::Ended => "ended",
                    };
                    let mut error = agentworks_runtime::provider::safe_error(&error);
                    if cause == "config" {
                        let stored = stored_problem.lock().unwrap().clone();
                        error = explain(error, &server, &probe, stored).await;
                    }
                    set(&|s| {
                        s.state = "disconnected";
                        s.cause = Some(cause);
                        s.error = Some(error.clone());
                        s.retry_at = Some(now() + retry_in.as_millis() as u64);
                        s.unhealthy_since.get_or_insert_with(now);
                    });
                }
            }
        }
        drop(hints);
    };
    let (app, login, set) = (&app, &server.login, &set);
    let fetch = async {
        debounce(queue, |repo, number| async move {
            let result = hinted(app, login, &repo, number).await;
            set(&|s| s.hint_error = result.clone().err());
        })
        .await
    };
    tokio::join!(read, fetch);
}

/// Calls `fetch` once per PR, `DEBOUNCE` after its first hint, however many
/// hints arrive meanwhile. A hint during or after the fetch starts a new
/// window, since it may describe a change the fetch did not see.
async fn debounce<F, Fut>(mut queue: tokio::sync::mpsc::Receiver<(Repository, u64)>, fetch: F)
where
    F: Fn(Repository, u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut pending: Vec<(tokio::time::Instant, Repository, u64)> = Vec::new();
    let mut open = true;
    while open || !pending.is_empty() {
        let next = pending.iter().map(|(at, _, _)| *at).min();
        tokio::select! {
            hint = queue.recv(), if open => match hint {
                Some((repo, number)) => {
                    let key = repo.key();
                    if !pending.iter().any(|(_, r, n)| r.key() == key && *n == number) {
                        pending.push((tokio::time::Instant::now() + DEBOUNCE, repo, number));
                    }
                }
                None => open = false,
            },
            _ = tokio::time::sleep_until(next.unwrap_or_else(tokio::time::Instant::now)), if next.is_some() => {
                let now = tokio::time::Instant::now();
                let (due, waiting): (Vec<_>, Vec<_>) = pending.into_iter().partition(|(at, _, _)| *at <= now);
                pending = waiting;
                for (_, repo, number) in due {
                    fetch(repo, number).await;
                }
            }
        }
    }
}

fn pr_query() -> String {
    format!(
        r#"query($owner:String!,$name:String!,$number:Int!,$login:String!) {{ repository(owner:$owner,name:$name) {{ issueOrPullRequest(number:$number) {{ ... on PullRequest {{ {PR_FIELDS} {PENDING_REVIEW_FIELDS}
 assignees(first:100) {{ pageInfo {{ hasNextPage }} nodes {{ login }} }}
 reviewRequests(first:100) {{ pageInfo {{ hasNextPage }} nodes {{ requestedReviewer {{ __typename ... on User {{ login }} }} }} }}
 repository {{ name owner {{ login }} }}
 }} }} }} }}"#
    )
}

/// Fetches one hinted PR, patches it into the caches and wakes the sessions
/// that show it. Issues are left to polling: only their title and state are shown.
async fn hinted(app: &App, login: &str, repo: &Repository, number: u64) -> Result<(), String> {
    let connection = app
        .catalog
        .lock()
        .unwrap()
        .data
        .github
        .connections
        .iter()
        .find(|c| c.enabled && c.host == repo.host && c.login.eq_ignore_ascii_case(login))
        .cloned()
        .ok_or("The GitHub connection for this octobot server is disabled")?;
    let account = format!(
        "{}:{}",
        connection.host,
        connection.login.to_ascii_lowercase()
    );
    let mut hub = app.github.state.lock().await;
    if let Some((_, message)) = hub
        .failures
        .get(&account)
        .filter(|(until, _)| *until > now())
    {
        return Err(message.clone());
    }
    let fetched = fetch(app, &connection, repo, number).await;
    let raw = match fetched {
        Ok(raw) => raw,
        Err(failure) => {
            // Only a rate limit holds the account back. A PR this account cannot
            // read must not pause its other GitHub reads.
            if failure.limited {
                hub.failures
                    .insert(account, (failure.retry_at, failure.message.clone()));
            }
            return Err(failure.message);
        }
    };
    if raw["headRefOid"].is_null() {
        return Ok(());
    }
    // GitHub's spelling of the repository, for the URLs shown; the hint's may differ in case.
    let (Some(owner), Some(name)) = (
        raw["repository"]["owner"]["login"].as_str(),
        raw["repository"]["name"].as_str(),
    ) else {
        return Err("GitHub returned a PR without its repository".into());
    };
    if !owner.eq_ignore_ascii_case(&repo.owner) || !name.eq_ignore_ascii_case(&repo.name) {
        return Err("GitHub returned a PR from another repository".into());
    }
    let repo = &Repository {
        host: repo.host.clone(),
        owner: owner.into(),
        name: name.into(),
    };
    let pr = normalize(&raw, "pullRequest", false, None);
    apply(&mut hub, repo, &connection, &raw, &pr);
    drop(hub);
    wake(
        app,
        repo,
        &connection.login,
        number,
        pr["headBranch"].as_str(),
    );
    Ok(())
}

async fn fetch(
    app: &App,
    connection: &Connection,
    repo: &Repository,
    number: u64,
) -> Result<Value, Failure> {
    #[cfg(test)]
    if let Some(raw) = app.github.octobot.fake_prs.lock().unwrap().get(&number) {
        *app.github
            .octobot
            .fetches
            .lock()
            .unwrap()
            .entry(number)
            .or_default() += 1;
        return Ok(raw.clone());
    }
    let _ = app;
    tokio::time::timeout(Duration::from_secs(50), async {
        let client = client(connection).await?;
        let data = graphql(
            &client,
            &repo.host,
            pr_query(),
            json!({"owner":repo.owner,"name":repo.name,"number":number,"login":connection.login}),
        )
        .await?;
        Ok(data["repository"]["issueOrPullRequest"].clone())
    })
    .await
    .unwrap_or_else(|_| Err("GitHub PR refresh timed out".into()))
}

/// `(authored, assigned, review requested)` for `login`, or None when one PR
/// cannot tell: a team review request may include them, and only a search
/// resolves team membership.
fn membership(raw: &Value, login: &str) -> Option<(bool, bool, bool)> {
    let is = |v: &Value| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(login));
    let assignees = &raw["assignees"];
    let requests = &raw["reviewRequests"];
    if assignees["pageInfo"]["hasNextPage"] != false || requests["pageInfo"]["hasNextPage"] != false
    {
        return None;
    }
    let assigned = assignees["nodes"]
        .as_array()?
        .iter()
        .any(|n| is(&n["login"]));
    let requests = requests["nodes"].as_array()?;
    let requested = requests
        .iter()
        .any(|n| is(&n["requestedReviewer"]["login"]));
    if !requested
        && requests
            .iter()
            .any(|n| n["requestedReviewer"]["__typename"] != "User")
    {
        return None;
    }
    Some((is(&raw["author"]["login"]), assigned, requested))
}

/// Patches one freshly fetched PR into every cache that shows it.
fn apply(hub: &mut HubState, repo: &Repository, connection: &Connection, raw: &Value, pr: &Value) {
    let login = connection.login.to_ascii_lowercase();
    let number = &pr["number"];
    let open = pr["state"] == "OPEN";
    remember_prs(hub, repo, &login, &json!({"resources":[pr]}));
    let url = json!(format!(
        "https://{}/{}/{}/pull/{number}",
        repo.host, repo.owner, repo.name
    ));

    // Branch snapshots: the overlay already updates PRs they list, but a PR
    // newly opened from a tracked branch must be added.
    let same_repo = pr["headRepository"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case(&format!("{}/{}", repo.owner, repo.name)));
    for (key, (_, snapshot)) in hub.snapshots.iter_mut() {
        let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(key) else {
            continue;
        };
        if parts.first().and_then(Value::as_str) != Some(&repo.key())
            || parts.get(1).and_then(Value::as_str) != Some(&login)
        {
            continue;
        }
        let Some(resources) = snapshot["resources"].as_array_mut() else {
            continue;
        };
        if let Some(existing) = resources
            .iter_mut()
            .find(|r| r["kind"] == "pullRequest" && r["number"] == *number)
        {
            let explicit = existing["explicit"].clone();
            *existing = pr.clone();
            existing["explicit"] = explicit;
        } else if same_repo && parts.get(2) == Some(&pr["headBranch"]) {
            resources.push(pr.clone());
        }
    }

    // Review-request membership for automations, for every account watching this repository.
    let sha_ok = pr["headSha"]
        .as_str()
        .is_some_and(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|c| c.is_ascii_hexdigit()));
    let mut unresolved = Vec::new();
    for (key, (_, rows)) in hub.review_requests.iter_mut() {
        let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(key) else {
            continue;
        };
        let parts: Vec<_> = parts.iter().filter_map(Value::as_str).collect();
        let [host, owner, name, scope_login] = parts.as_slice() else {
            continue;
        };
        if !host.eq_ignore_ascii_case(&repo.host)
            || !owner.eq_ignore_ascii_case(&repo.owner)
            || !name.eq_ignore_ascii_case(&repo.name)
        {
            continue;
        }
        let (Some((_, assigned, requested)), true, Some(rows)) =
            (membership(raw, scope_login), sha_ok, rows.as_object_mut())
        else {
            unresolved.push(key.clone());
            continue;
        };
        if open && (assigned || requested) {
            let mut pr = pr.clone();
            pr["url"] = url.clone();
            rows.insert(
                number.to_string(),
                json!({"pr":pr,"assigned":assigned,"requested":requested,"headSha":pr["headSha"]}),
            );
        } else {
            rows.remove(&number.to_string());
        }
    }
    for key in unresolved {
        hub.review_requests.remove(&key);
    }

    // The PR browser lists the subscribing account's own PRs and pending reviews.
    let account = format!("{}:{}", connection.host, login);
    let Some((_, listing)) = hub.browser.get_mut(&account) else {
        return;
    };
    let Some((authored, assigned, requested)) = membership(raw, &login) else {
        hub.browser.remove(&account);
        return;
    };
    let Some(rows) = listing["rows"].as_array_mut() else {
        return;
    };
    let position = rows.iter().position(|row| {
        row["pr"]["number"] == *number
            && row["repository"]["owner"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&repo.owner))
            && row["repository"]["name"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&repo.name))
    });
    let member = open && (authored || assigned || requested);
    let mut resource = pr.clone();
    resource["url"] = url;
    resource["title"] = json!(
        pr["title"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(256)
            .collect::<String>()
    );
    let row = json!({"repository":{"host":repo.host,"owner":repo.owner,"name":repo.name},"pr":resource,
        "authored":authored,"assigned":assigned,"reviewRequested":requested,"login":connection.login,
        "pendingReviews":pending_reviews(raw,&connection.login)});
    match (position, member) {
        (Some(i), true) => rows[i] = row,
        (Some(i), false) => {
            rows.remove(i);
        }
        (None, true) => rows.insert(0, row),
        (None, false) => {}
    }
}

/// Makes PR tracking due for sessions that show this PR or track its branch.
/// They refresh from the patched caches.
fn wake(app: &App, repo: &Repository, login: &str, number: u64, branch: Option<&str>) {
    let _ = app.store.lock().unwrap().wake_pr_tracking(
        &repo.host,
        &repo.owner,
        &repo.name,
        login,
        number,
        branch,
    );
}

pub fn validate(config: &Config, servers: &mut [Server]) -> Result<(), &'static str> {
    if servers.len() > MAX_SERVERS {
        return Err("At most 10 octobot servers are supported");
    }
    for server in servers.iter_mut() {
        server.endpoint = server.endpoint.trim().trim_end_matches('/').to_owned();
        server.host = server.host.to_ascii_lowercase();
        server.agent_socket = server
            .agent_socket
            .take()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let uri: Result<axum::http::Uri, _> = server.endpoint.parse();
        let valid_uri = uri.as_ref().is_ok_and(|uri| {
            matches!(uri.scheme_str(), Some("https" | "http"))
                && uri.path() == "/"
                && uri.query().is_none()
                && octobot_events::signed_authority(uri).is_ok()
        });
        if server.endpoint.len() > 2048 || !valid_uri {
            return Err("Enter an octobot address like https://octobot.example.com");
        }
        if !valid_host(&server.host) || !valid_name(&server.login) {
            return Err("Choose a GitHub account for each octobot server");
        }
        if !config
            .connections
            .iter()
            .any(|c| c.host == server.host && c.login.eq_ignore_ascii_case(&server.login))
        {
            return Err("Each octobot server needs a configured GitHub connection");
        }
        if server
            .agent_socket
            .as_deref()
            .is_some_and(|s| s.len() > 1024 || !std::path::Path::new(s).is_absolute())
        {
            return Err("The ssh-agent socket must be an absolute path");
        }
        if server.poll_minutes.is_some_and(|m| !(5..=240).contains(&m)) {
            return Err("Poll every 5 to 240 minutes while connected");
        }
    }
    let mut keys: Vec<_> = servers.iter().map(Server::key).collect();
    keys.sort();
    keys.dedup();
    if keys.len() != servers.len() {
        return Err("Each octobot server and account can be added once");
    }
    Ok(())
}

pub async fn list(State(app): State<App>) -> ApiResult {
    let config = app.catalog.lock().unwrap().data.github.clone();
    let statuses = app.github.octobot.statuses.lock().unwrap().clone();
    let held: HashMap<String, ()> = app
        .github
        .octobot
        .held
        .lock()
        .unwrap()
        .keys()
        .map(|owner| (owner.clone(), ()))
        .collect();
    let servers: Vec<_> = config
        .octobot
        .iter()
        .map(|server| {
            let status = statuses.get(&server.key()).cloned().unwrap_or(Status {
                state: "disabled",
                error: (server.enabled && !connection_enabled(&config, server))
                    .then(|| "Enable this GitHub connection to connect".into()),
                ..Status::default()
            });
            let held = held.contains_key(&credential_owner(&server.key()));
            json!({"server":server,"status":status,"keyHeld":held})
        })
        .collect();
    let socket = std::env::var_os("SSH_AUTH_SOCK").is_some_and(|s| !s.is_empty());
    Ok(Json(
        json!({"servers":servers,"serviceAgent":socket,"agentSockets":agent_sockets(),"defaultAgent":agent_path(None).map(|p|p.display().to_string()),"defaultPollMinutes":DEFAULT_POLL_MINUTES,"secretsLocked":crate::secrets::is_locked()}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Save {
    servers: Vec<Server>,
}
pub async fn save(State(app): State<App>, Json(Save { mut servers }): Json<Save>) -> ApiResult {
    let kept: Vec<String> = {
        let mut catalog = app.catalog.lock().unwrap();
        let mut config = catalog.data.github.clone();
        validate(&config, &mut servers).map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
        // Only storing or removing a key changes it; the list cannot claim one.
        for server in &mut servers {
            server.stored_key = config
                .octobot
                .iter()
                .find(|old| old.key() == server.key())
                .and_then(|old| old.stored_key.clone());
        }
        config.octobot = servers;
        catalog.github(config.clone()).map_err(|_| {
            fail(
                StatusCode::INSUFFICIENT_STORAGE,
                "Could not save octobot servers",
            )
        })?;
        config
            .octobot
            .iter()
            .filter(|s| s.stored_key.is_some())
            .map(|s| credential_owner(&s.key()))
            .collect()
    };
    // A removed server's key goes with it.
    for owner in crate::secrets::service_credential_owners(&app, "octobot:") {
        if !kept.contains(&owner) {
            crate::secrets::delete_service_credential(&app, &owner)?;
        }
    }
    sync(&app);
    list(State(app)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreKey {
    endpoint: String,
    login: String,
    /// OpenSSH private key text.
    key: Zeroizing<String>,
    /// For a passphrase-protected key; used once to decrypt it and never stored.
    #[serde(default)]
    passphrase: Zeroizing<String>,
}
/// Stores a server's SSH key with the secrets, decrypted, so the secrets' unlock
/// stands in for its passphrase. Needs secrets unlocked.
pub async fn store_key(State(app): State<App>, Json(input): Json<StoreKey>) -> ApiResult {
    let server_key = key(&input.endpoint, &input.login);
    if !app
        .catalog
        .lock()
        .unwrap()
        .data
        .github
        .octobot
        .iter()
        .any(|s| s.key() == server_key)
    {
        return Err(fail(StatusCode::NOT_FOUND, "Add this octobot server first"));
    }
    // Decrypting a protected key is deliberately slow.
    let (openssh, fingerprint) =
        tokio::task::spawn_blocking(move || decode_key(&input.key, &input.passphrase))
            .await
            .map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "Could not read the key"))??;
    let owner = credential_owner(&server_key);
    crate::secrets::set_service_credential(&app, &owner, &openssh)?;
    set_stored_key(&app, &server_key, Some(fingerprint))?;
    app.github.octobot.held.lock().unwrap().remove(&owner);
    sync(&app);
    list(State(app)).await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveKey {
    endpoint: String,
    login: String,
}
/// Removes a server's stored key; it signs through the agent again.
pub async fn remove_key(State(app): State<App>, Json(input): Json<RemoveKey>) -> ApiResult {
    let server_key = key(&input.endpoint, &input.login);
    let owner = credential_owner(&server_key);
    crate::secrets::delete_service_credential(&app, &owner)?;
    set_stored_key(&app, &server_key, None)?;
    app.github.octobot.held.lock().unwrap().remove(&owner);
    sync(&app);
    list(State(app)).await
}
fn set_stored_key(
    app: &App,
    server_key: &str,
    fingerprint: Option<String>,
) -> Result<(), (StatusCode, String)> {
    let mut catalog = app.catalog.lock().unwrap();
    let mut config = catalog.data.github.clone();
    let Some(server) = config.octobot.iter_mut().find(|s| s.key() == server_key) else {
        return Err(fail(StatusCode::NOT_FOUND, "Add this octobot server first"));
    };
    server.stored_key = fingerprint;
    catalog.github(config).map_err(|_| {
        fail(
            StatusCode::INSUFFICIENT_STORAGE,
            "Could not save octobot servers",
        )
    })
}
/// An OpenSSH private key, decrypted with `passphrase` when it has one, as unencrypted
/// OpenSSH text and its fingerprint.
fn decode_key(
    text: &str,
    passphrase: &str,
) -> Result<(Zeroizing<String>, String), (StatusCode, String)> {
    let key = ssh_key::PrivateKey::from_openssh(text.trim()).map_err(|_| {
        fail(
            StatusCode::BAD_REQUEST,
            "Paste an OpenSSH private key: the text from -----BEGIN OPENSSH PRIVATE KEY----- to -----END OPENSSH PRIVATE KEY-----",
        )
    })?;
    let key = if key.is_encrypted() {
        if passphrase.is_empty() {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "This key has a passphrase. Enter it once: the key is stored decrypted with your secrets, which protect it instead.",
            ));
        }
        key.decrypt(passphrase.as_bytes())
            .map_err(|_| fail(StatusCode::FORBIDDEN, "The passphrase is not correct"))?
    } else {
        key
    };
    let openssh = key
        .to_openssh(ssh_key::LineEnding::LF)
        .map_err(|_| fail(StatusCode::BAD_REQUEST, "This key cannot be stored"))?;
    let fingerprint = key
        .public_key()
        .fingerprint(ssh_key::HashAlg::Sha256)
        .to_string();
    Ok((openssh, fingerprint))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reconnect {
    endpoint: String,
    login: String,
}
/// Restarts one stream now, for example right after `ssh-add`, instead of
/// waiting out the client's backoff.
pub async fn reconnect(State(app): State<App>, Json(input): Json<Reconnect>) -> ApiResult {
    if !restart(&app, &key(&input.endpoint, &input.login)) {
        return Err(fail(
            StatusCode::CONFLICT,
            "This octobot server is not enabled",
        ));
    }
    list(State(app)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            connections: vec![Connection {
                host: "github.example.com".into(),
                login: "Octo".into(),
                enabled: true,
            }],
            ..Config::default()
        }
    }
    fn server(endpoint: &str) -> Server {
        Server {
            endpoint: endpoint.into(),
            host: "GitHub.example.com".into(),
            login: "octo".into(),
            enabled: true,
            agent_socket: Some("  ".into()),
            poll_minutes: None,
            stored_key: None,
        }
    }

    #[test]
    fn validation_normalizes_and_requires_a_connection() {
        let mut servers = vec![server(" https://octobot.example.com/ ")];
        validate(&config(), &mut servers).unwrap();
        assert_eq!(servers[0].endpoint, "https://octobot.example.com");
        assert_eq!(servers[0].host, "github.example.com");
        assert_eq!(servers[0].agent_socket, None);

        for endpoint in [
            "octobot.example.com",
            "ftp://octobot.example.com",
            "https://octobot.example.com/events",
            "https://octobot.example.com?x=1",
        ] {
            assert!(
                validate(&config(), &mut [server(endpoint)]).is_err(),
                "{endpoint}"
            );
        }
        let mut other = server("https://octobot.example.com");
        other.login = "someone".into();
        assert!(validate(&config(), &mut [other]).is_err());
        let mut relative = server("https://octobot.example.com");
        relative.agent_socket = Some("agent.sock".into());
        assert!(validate(&config(), &mut [relative]).is_err());
        for minutes in [4, 241] {
            let mut polling = server("https://octobot.example.com");
            polling.poll_minutes = Some(minutes);
            assert!(validate(&config(), &mut [polling]).is_err());
        }
        assert!(
            validate(
                &config(),
                &mut [
                    server("https://octobot.example.com"),
                    server("https://Octobot.example.com/")
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn old_configs_without_octobot_servers_still_load() {
        let config: Config = serde_json::from_value(json!({"connections":[]})).unwrap();
        assert!(config.octobot.is_empty());
    }

    fn raw(number: u64, branch: &str, review: &str, reviewers: Value) -> Value {
        json!({"id":"PR","number":number,"title":"Change","url":format!("https://github.com/team/repo/pull/{number}"),
            "state":"OPEN","isDraft":false,"headRefName":branch,"headRefOid":"a".repeat(40),
            "headRepository":{"nameWithOwner":"team/repo"},"baseRefName":"main","reviewDecision":review,
            "author":{"login":"author"},"updatedAt":"2026-11-10T00:00:00Z","createdAt":"2026-11-10T00:00:00Z",
            "latestOpinionatedReviews":{"pageInfo":{"hasNextPage":false},"nodes":[]},
            "commits":{"nodes":[{"commit":{"oid":"a".repeat(40),"statusCheckRollup":{"state":"SUCCESS","contexts":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}]},
            "pendingReview":{"totalCount":0,"nodes":[]},
            "assignees":{"pageInfo":{"hasNextPage":false},"nodes":[]},
            "reviewRequests":{"pageInfo":{"hasNextPage":false},"nodes":reviewers},"repository":{"name":"repo","owner":{"login":"team"}}})
    }
    fn user(login: &str) -> Value {
        json!({"requestedReviewer":{"__typename":"User","login":login}})
    }

    #[test]
    fn membership_is_unknown_only_when_a_team_may_include_the_login() {
        let direct = raw(1, "b", "REVIEW_REQUIRED", json!([user("Fixture")]));
        assert_eq!(membership(&direct, "fixture"), Some((false, false, true)));
        let team = raw(
            1,
            "b",
            "REVIEW_REQUIRED",
            json!([{"requestedReviewer":{"__typename":"Team"}}]),
        );
        assert_eq!(membership(&team, "fixture"), None);
        let both = raw(
            1,
            "b",
            "REVIEW_REQUIRED",
            json!([user("fixture"),{"requestedReviewer":{"__typename":"Team"}}]),
        );
        assert_eq!(membership(&both, "fixture"), Some((false, false, true)));
        assert_eq!(membership(&direct, "author"), Some((true, false, false)));
        let mut paged = direct.clone();
        paged["assignees"]["pageInfo"]["hasNextPage"] = json!(true);
        assert_eq!(membership(&paged, "fixture"), None);
    }

    type Events = tokio::sync::mpsc::Receiver<Result<pb::Event, tonic::Status>>;
    /// Octobot with one user whose stream the test drives.
    struct FakeOctobot {
        events: tokio::sync::Mutex<Option<Events>>,
        authority: String,
    }
    use octobot_events::pb::{self, events_server};
    // A throwaway key generated for this test; it is registered nowhere.
    const KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAY6eYR0AOJFcfgYciH/jusjjglY5qxlVsCejjl2jeVTQAAAJCTvXRDk710
QwAAAAtzc2gtZWQyNTUxOQAAACAY6eYR0AOJFcfgYciH/jusjjglY5qxlVsCejjl2jeVTQ
AAAEBiNWuksllrEioWWlX2zvNlR6CrLBijajCdQ0EtXqpUdBjp5hHQA4kVx+BhyIf+O6yO
OCVjmrGVWwJ6OOXaN5VNAAAADG9jdG9ib3QtdGVzdAE=
-----END OPENSSH PRIVATE KEY-----
";
    const FINGERPRINT: &str = "SHA256:+9DRjKaVcDTyTFaK2V8/nuA+vm1g7CHjTcNH+Yf02Y8";
    #[tonic::async_trait]
    impl events_server::Events for FakeOctobot {
        async fn challenge(
            &self,
            request: tonic::Request<pb::ChallengeRequest>,
        ) -> Result<tonic::Response<pb::ChallengeResponse>, tonic::Status> {
            assert_eq!(request.into_inner().username, "fixture");
            Ok(tonic::Response::new(pb::ChallengeResponse {
                nonce: b"nonce".to_vec(),
                expires_unix: i64::MAX,
                key_fingerprints: vec![FINGERPRINT.into()],
            }))
        }
        type SubscribeStream =
            tokio_stream::wrappers::ReceiverStream<Result<pb::Event, tonic::Status>>;
        async fn subscribe(
            &self,
            request: tonic::Request<pb::SubscribeRequest>,
        ) -> Result<tonic::Response<Self::SubscribeStream>, tonic::Status> {
            let auth = request.into_inner().auth.unwrap();
            let signature: ssh_key::SshSig = auth.signature.parse().unwrap();
            let key = ssh_key::PublicKey::from(signature.public_key().clone());
            key.verify(
                octobot_events::NAMESPACE,
                &octobot_events::signed_message(&self.authority, &auth.nonce),
                &signature,
            )
            .map_err(|_| tonic::Status::unauthenticated("bad signature"))?;
            let events = self
                .events
                .lock()
                .await
                .take()
                .ok_or_else(|| tonic::Status::unavailable("one stream per test"))?;
            Ok(tonic::Response::new(
                tokio_stream::wrappers::ReceiverStream::new(events),
            ))
        }
    }
    fn change(repo: &str, number: Option<u64>) -> Result<pb::Event, tonic::Status> {
        Ok(pb::Event {
            body: Some(pb::event::Body::Change(pb::Change {
                repo: repo.into(),
                kind: pb::Kind::PullRequestReview as i32,
                action: "submitted".into(),
                number,
            })),
        })
    }

    #[tokio::test]
    async fn a_hint_fetches_one_pr_patches_caches_and_wakes_only_sessions_showing_it() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let pr = |review: &str| {
            normalize(
                &raw(17, "main", review, json!([])),
                "pullRequest",
                false,
                None,
            )
        };
        f.app
            .github
            .seed_pr_snapshot(
                "main",
                json!({"fetchedAt":now(),"complete":true,"resources":[pr("REVIEW_REQUIRED")]}),
            )
            .await;
        crate::github_tracking::tick(&f.app).await.unwrap();
        let next_poll = || -> i64 {
            f.app
                .store
                .lock()
                .unwrap()
                .test_connection()
                .query_row(
                    "SELECT next_poll FROM github_pr_tracking WHERE session_id=?1",
                    [&f.s.id],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let base = next_poll();
        assert!(
            base > now() as i64,
            "the seeded refresh scheduled the next poll"
        );
        assert_eq!(
            crate::session_badges::stored_payload(&f.s)["badges"][0]["label"],
            "PR#17"
        );
        // Automation membership and the PR browser listing for the same repository.
        let scope: crate::automations::GithubReview = serde_json::from_value(
            json!({"host":"github.com","owner":"team","repo":"repo","login":"fixture"}),
        )
        .unwrap();
        f.app.github.seed_review_requests(&scope, json!({})).await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (events, rx) = tokio::sync::mpsc::channel(8);
        let octobot = FakeOctobot {
            events: tokio::sync::Mutex::new(Some(rx)),
            authority: authority.clone(),
        };
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(events_server::EventsServer::new(octobot))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let server = Server {
            endpoint: format!("http://{authority}"),
            host: "github.com".into(),
            login: "fixture".into(),
            enabled: true,
            agent_socket: None,
            poll_minutes: Some(45),
            stored_key: None,
        };
        let key = server.key();
        let statuses = f.app.github.octobot.statuses.clone();
        statuses
            .lock()
            .unwrap()
            .insert(key.clone(), Status::default());
        // Registered like `sync` would, so `live_interval` sees it.
        let signer = Arc::new(ssh_key::PrivateKey::from_openssh(KEY).unwrap());
        let task = tokio::spawn(follow(
            f.app.clone(),
            server.clone(),
            key.clone(),
            statuses.clone(),
            signer,
            Arc::default(),
        ));
        f.app.github.octobot.streams.lock().unwrap().insert(
            key.clone(),
            Stream {
                server,
                task: tokio::spawn(async {}),
            },
        );
        let state = || statuses.lock().unwrap()[&key].clone();
        let wait = async |done: &dyn Fn() -> bool| {
            for _ in 0..200 {
                if done() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!(
                "timed out; status {}",
                serde_json::to_value(state()).unwrap()
            );
        };

        assert_eq!(live_interval(&f.app, "github.com", "fixture"), None);
        wait(&|| state().state == "connected").await;
        assert_eq!(next_poll(), base, "connecting does not resync");
        assert_eq!(
            live_interval(&f.app, "github.com", "fixture"),
            Some(45 * 60_000)
        );
        assert_eq!(live_interval(&f.app, "github.com", "other"), None);

        // Neither another repository, another PR nor a hint without a PR wakes the session.
        let mut other = raw(3, "elsewhere", "APPROVED", json!([]));
        other["headRepository"]["nameWithOwner"] = json!("team/other");
        other["repository"]["name"] = json!("other");
        f.app
            .github
            .octobot
            .fake_prs
            .lock()
            .unwrap()
            .insert(3, other);
        f.app
            .github
            .octobot
            .fake_prs
            .lock()
            .unwrap()
            .insert(18, raw(18, "unrelated", "APPROVED", json!([])));
        events.send(change("team/other", Some(3))).await.unwrap();
        events.send(change("team/repo", Some(18))).await.unwrap();
        events.send(change("team/repo", None)).await.unwrap();
        let fetched = |n: u64| {
            f.app
                .github
                .octobot
                .fetches
                .lock()
                .unwrap()
                .get(&n)
                .copied()
                .unwrap_or(0)
        };
        wait(&|| state().changes == 3 && fetched(3) == 1 && fetched(18) == 1).await;
        assert_eq!(next_poll(), base);

        // The tracked PR is approved and the account's review is requested.
        f.app
            .github
            .octobot
            .fake_prs
            .lock()
            .unwrap()
            .insert(17, raw(17, "main", "APPROVED", json!([user("fixture")])));
        // A burst of hints for it (a review with comments) shares one fetch.
        for repo in ["Team/Repo", "team/repo", "team/repo", "TEAM/REPO"] {
            events.send(change(repo, Some(17))).await.unwrap();
        }
        wait(&|| next_poll() == 0).await;
        tokio::time::sleep(DEBOUNCE * 3).await;
        assert_eq!(fetched(17), 1, "one fetch for the burst");
        assert_eq!(state().changes, 7);
        assert_eq!(state().hint_error, None);
        {
            let hub = f.app.github.state.lock().await;
            assert_eq!(
                hub.snapshots.len(),
                1,
                "the snapshot is patched, not dropped"
            );
            let rows = hub.review_requests.values().next().unwrap().1.clone();
            assert_eq!(rows["17"]["requested"], true);
            assert_eq!(
                rows["17"]["pr"]["url"],
                "https://github.com/team/repo/pull/17"
            );
            assert!(
                rows.get("18").is_none(),
                "PR 18 does not involve this account"
            );
        }
        // The woken session refreshes from the patched cache, without fetching.
        crate::github_tracking::tick(&f.app).await.unwrap();
        let events_after: Vec<String> = f
            .app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .prepare("SELECT payload FROM github_pr_events WHERE session_id=?1 ORDER BY id")
            .unwrap()
            .query_map([&f.s.id], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        let last: Value = serde_json::from_str(events_after.last().unwrap()).unwrap();
        assert_eq!(last["kind"], "pr.status_changed");
        assert_eq!(last["after"]["review"], "APPROVED");
        // With CI settled, the next poll uses the reconciliation interval.
        let scheduled = next_poll() - now() as i64;
        assert!(scheduled > 40 * 60_000, "scheduled in {scheduled} ms");

        // A team request cannot be resolved from one PR, so that membership is re-searched.
        f.app.github.octobot.fake_prs.lock().unwrap().insert(
            17,
            raw(
                17,
                "main",
                "APPROVED",
                json!([{"requestedReviewer":{"__typename":"Team"}}]),
            ),
        );
        events.send(change("team/repo", Some(17))).await.unwrap();
        // A hint after the window fetches again.
        wait(&|| fetched(17) == 2).await;
        wait(&|| {
            f.app
                .github
                .state
                .try_lock()
                .is_ok_and(|hub| hub.review_requests.is_empty())
        })
        .await;

        // Losing the stream returns to normal polling right away.
        drop(events);
        wait(&|| state().state == "disconnected").await;
        assert!(next_poll() - (now() as i64) <= 300_000);
        task.abort();
    }

    struct Agent(usize);
    impl Signer for Agent {
        fn keys(&self) -> anyhow::Result<Vec<ssh_key::PublicKey>> {
            let key = ssh_key::PrivateKey::from_openssh(KEY).unwrap();
            Ok(vec![key.public_key().clone(); self.0])
        }
        fn sign(&self, _: &ssh_key::PublicKey, _: &[u8]) -> anyhow::Result<ssh_key::SshSig> {
            anyhow::bail!("unused")
        }
    }
    #[tokio::test]
    async fn signing_failures_say_how_to_load_a_passphrase_protected_key() {
        let mut server = server("https://octobot.example.com");
        server.agent_socket = Some("/run/agent.sock".into());
        let none = "none of the signer's keys are registered on GitHub for octo".to_owned();
        let empty: Arc<dyn Signer> = Arc::new(Agent(0));
        let message = explain(none.clone(), &server, &empty, None).await;
        assert!(
            message.contains("/run/agent.sock has no keys loaded"),
            "{message}"
        );
        assert!(message.contains("ssh-add"));
        let two: Arc<dyn Signer> = Arc::new(Agent(2));
        let message = explain(none, &server, &two, None).await;
        assert!(message.contains("None of the 2 keys"), "{message}");
        let message = explain(
            "connecting to ssh-agent at /run/agent.sock: No such file or directory".into(),
            &server,
            &empty,
            None,
        )
        .await;
        assert!(message.starts_with("Cannot reach the ssh-agent at /run/agent.sock"));
        let other = explain("PERMISSION_DENIED".into(), &server, &empty, None).await;
        assert_eq!(other, "PERMISSION_DENIED");
    }

    /// A real ssh-agent among the sockets a closed session leaves behind.
    #[cfg(unix)]
    #[test]
    fn agent_directories_skip_dead_sockets_and_sign_through_a_live_agent() {
        use std::os::unix::fs::PermissionsExt;
        if std::process::Command::new("ssh-agent")
            .arg("-h")
            .output()
            .is_err()
        {
            eprintln!("skipped: ssh-agent is not installed");
            return;
        }
        let root = std::env::temp_dir().join(format!("octobot-agents-{}", uuid::Uuid::new_v4()));
        let dir = root.join("agent");
        std::fs::create_dir_all(&dir).unwrap();
        let empty = AgentDirectory::new(dir.clone());
        assert!(format!("{:#}", empty.keys().unwrap_err()).contains("no ssh-agent sockets in"));

        drop(std::os::unix::net::UnixListener::bind(dir.join("s.closed")).unwrap());
        std::fs::write(dir.join("not-a-socket"), "").unwrap();
        let live = dir.join("s.live");
        let mut agent = std::process::Command::new("ssh-agent")
            .arg("-D")
            .arg("-a")
            .arg(&live)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if is_socket(&live) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let key_file = root.join("id");
        std::fs::write(&key_file, KEY).unwrap();
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let added = std::process::Command::new("ssh-add")
            .arg(&key_file)
            .env("SSH_AUTH_SOCK", &live)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(added.success());

        let signer = AgentDirectory::new(dir.clone());
        let keys = signer.keys().unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(
            keys[0].fingerprint(ssh_key::HashAlg::Sha256).to_string(),
            FINGERPRINT
        );
        let msg = octobot_events::signed_message("octobot.example.com", b"nonce");
        let signature = signer.sign(&keys[0], &msg).unwrap();
        keys[0]
            .verify(octobot_events::NAMESPACE, &msg, &signature)
            .unwrap();

        // The session ends: its socket is gone at the next connect.
        agent.kill().unwrap();
        agent.wait().unwrap();
        let _ = std::fs::remove_file(&live);
        assert!(signer.keys().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_github_tab_warns_after_a_grace_period_or_at_once_when_action_is_needed() {
        let server = server("https://octobot.example.com");
        let status = |state, cause, since| Status {
            state,
            cause,
            unhealthy_since: since,
            error: Some("boom".into()),
            ..Status::default()
        };
        let alert =
            |status: Option<&Status>, enabled, at| alert(&server, status, enabled, at, 300_000);
        let start = 1_000_000;
        // A brief drop or a slow first connect is not worth a warning.
        let blip = status("disconnected", Some("ended"), Some(start));
        assert_eq!(alert(Some(&blip), true, start + ALERT_GRACE_MS - 1), None);
        let long = alert(Some(&blip), true, start + ALERT_GRACE_MS).unwrap();
        assert_eq!(long["cause"], "ended");
        assert_eq!(long["since"], start);
        assert_eq!(long["pollMinutes"], 5);
        let connecting = status("connecting", None, Some(start));
        assert_eq!(alert(Some(&connecting), true, start + 1000), None);
        assert_eq!(
            alert(Some(&connecting), true, start + ALERT_GRACE_MS).unwrap()["cause"],
            "connecting"
        );
        // Something only the user can fix is shown at once.
        let key = status("disconnected", Some("config"), Some(start));
        assert_eq!(alert(Some(&key), true, start).unwrap()["error"], "boom");
        assert_eq!(alert(None, false, start).unwrap()["cause"], "connection");
        assert_eq!(alert(None, true, start), None);
        assert_eq!(
            alert(Some(&status("connected", None, None)), true, start),
            None
        );
    }

    // A throwaway key with the passphrase "correct horse"; registered nowhere.
    const ENCRYPTED_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABDx68fXYM
DRslL4BZ+PBrCMAAAABAAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIBUsUoqHbn9djNQ4
wpfald6ow01ajTR/w/u5+cWFacK+AAAAoB9LNlr05exibvRAeil5q+h1T1IEM9clFFc63Z
FUpKn4irUm2f9+iTWk5TWt2plz1JgE8CkP5ugyzenjPY000EYd0453hpd0HuiIKHOiiCbw
DGlAsZl6pVY4KvqZBjwycczcEoKNzos3oYIgSbg5VRLERs1MFdgRShFcU5BYs1DAAJSlI9
oOdUc9VH9zdk9jFNV07OzT8ttIocm9KTfBjwE=
-----END OPENSSH PRIVATE KEY-----
";
    const ENCRYPTED_FINGERPRINT: &str = "SHA256:hyaL7x11Sg4BH93spnd5NAPg8HiWm97N/JH7SZUtC4s";

    #[test]
    fn a_stored_key_is_read_once_held_and_reports_locked_secrets_before_agent_advice() {
        let answer: Arc<std::sync::Mutex<Result<Zeroizing<String>, ServiceCredentialError>>> =
            Arc::new(std::sync::Mutex::new(Err(ServiceCredentialError::Locked)));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let load: Load = {
            let (answer, reads) = (answer.clone(), reads.clone());
            Arc::new(move || {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                answer.lock().unwrap().clone()
            })
        };
        let held: Held = Arc::default();
        let signer = |agent: Option<Arc<dyn Signer>>| StoredKey {
            owner: "octobot:test".into(),
            load: load.clone(),
            held: held.clone(),
            agent,
            problem: Arc::default(),
        };

        // Locked, no agent: the error names the stored key, not an agent.
        let alone = signer(None);
        let error = format!("{:#}", alone.keys().unwrap_err());
        assert!(error.starts_with(STORED_KEY_ERROR), "{error}");
        assert!(error.contains("Secrets are locked"), "{error}");

        // Locked with an agent: the agent still offers its keys, and if none is
        // registered, the status says to unlock rather than to ssh-add.
        let with_agent = signer(Some(Arc::new(Agent(1))));
        assert_eq!(with_agent.keys().unwrap().len(), 1);
        let problem = with_agent.problem.lock().unwrap().clone();
        assert!(problem.as_deref().unwrap().contains("Secrets are locked"));
        let none = "none of the signer's keys are registered on GitHub for octo".to_owned();
        let agent: Arc<dyn Signer> = Arc::new(Agent(1));
        let message = futures::executor::block_on(explain(
            none,
            &server("https://octobot.example.com"),
            &agent,
            problem,
        ));
        assert!(message.starts_with("Secrets are locked"), "{message}");

        // Unlocked: read once, then held; it signs without another read.
        *answer.lock().unwrap() = Ok(Zeroizing::new(KEY.to_owned()));
        let keys = alone.keys().unwrap();
        assert_eq!(
            keys[0].fingerprint(ssh_key::HashAlg::Sha256).to_string(),
            FINGERPRINT
        );
        assert_eq!(*alone.problem.lock().unwrap(), None);
        let reads_after_load = reads.load(std::sync::atomic::Ordering::SeqCst);
        let msg = octobot_events::signed_message("octobot.example.com", b"nonce");
        let signature = alone.sign(&keys[0], &msg).unwrap();
        keys[0]
            .verify(octobot_events::NAMESPACE, &msg, &signature)
            .unwrap();
        *answer.lock().unwrap() = Err(ServiceCredentialError::Locked);
        assert_eq!(alone.keys().unwrap().len(), 1, "held across an idle lock");
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            reads_after_load
        );

        // Lock now drops it; the next connect needs secrets again.
        held.lock().unwrap().clear();
        assert!(alone.keys().is_err());
        assert!(alone.sign(&keys[0], &msg).is_err());
    }

    #[test]
    fn stored_keys_are_decrypted_once_with_their_passphrase() {
        let (plain, fingerprint) = decode_key(KEY, "").unwrap();
        assert_eq!(fingerprint, FINGERPRINT);
        assert!(plain.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
        let refused = |passphrase| decode_key(ENCRYPTED_KEY, passphrase).unwrap_err();
        assert_eq!(refused("").0, StatusCode::BAD_REQUEST);
        assert!(refused("").1.contains("has a passphrase"));
        assert_eq!(refused("wrong").0, StatusCode::FORBIDDEN);
        let (decrypted, fingerprint) = decode_key(ENCRYPTED_KEY, "correct horse").unwrap();
        assert_eq!(fingerprint, ENCRYPTED_FINGERPRINT);
        assert!(
            !ssh_key::PrivateKey::from_openssh(&*decrypted)
                .unwrap()
                .is_encrypted()
        );
        assert_eq!(
            decode_key("not a key", "").unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn keys_are_stored_as_service_credentials_and_go_with_their_server() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let dir = std::env::temp_dir().join(format!("octobot-vault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::secrets::init(dir.join("secrets.key"));
        let app = f.app.clone();
        // Disabled, so no stream starts; storing a key does not need one.
        let server = json!({"endpoint":"http://127.0.0.1:9","host":"github.com","login":"fixture","enabled":false,"storedKey":"SHA256:claimed"});
        let Json(saved) = save(
            State(app.clone()),
            Json(serde_json::from_value(json!({"servers":[server]})).unwrap()),
        )
        .await
        .unwrap();
        assert!(
            saved["servers"][0]["server"].get("storedKey").is_none(),
            "the list cannot claim a key"
        );

        let store = |key: &str, passphrase: &str| {
            store_key(
                State(app.clone()),
                Json(serde_json::from_value(json!({"endpoint":"http://127.0.0.1:9/","login":"Fixture","key":key,"passphrase":passphrase})).unwrap()),
            )
        };
        assert_eq!(
            store(ENCRYPTED_KEY, "wrong").await.unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        let Json(stored) = store(ENCRYPTED_KEY, "correct horse").await.unwrap();
        assert_eq!(
            stored["servers"][0]["server"]["storedKey"],
            ENCRYPTED_FINGERPRINT
        );
        let owner = credential_owner(&key("http://127.0.0.1:9", "fixture"));
        let value = crate::secrets::service_credential(&app, &owner).unwrap();
        assert!(
            !ssh_key::PrivateKey::from_openssh(&*value)
                .unwrap()
                .is_encrypted()
        );
        assert!(
            app.store.lock().unwrap().secrets().unwrap().is_empty(),
            "not a session secret"
        );
        let catalog = serde_json::to_string(&app.catalog.lock().unwrap().data.github).unwrap();
        assert!(
            !catalog.contains("PRIVATE KEY"),
            "only the fingerprint is in the config"
        );

        // A connect reads and holds it; Lock now drops it.
        let config: Server =
            serde_json::from_value(stored["servers"][0]["server"].clone()).unwrap();
        let signing = signing(&app, &config).unwrap();
        let keys = tokio::task::spawn_blocking(move || signing.signer.keys())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            keys[0].fingerprint(ssh_key::HashAlg::Sha256).to_string(),
            ENCRYPTED_FINGERPRINT
        );
        assert!(app.github.octobot.held.lock().unwrap().contains_key(&owner));
        secrets_locked(&app);
        assert!(app.github.octobot.held.lock().unwrap().is_empty());

        // Removing the server removes its key.
        let _ = save(
            State(app.clone()),
            Json(serde_json::from_value(json!({"servers":[]})).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(
            crate::secrets::service_credential(&app, &owner).unwrap_err(),
            ServiceCredentialError::Missing
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn running_ci_keeps_the_normal_interval() {
        let mut pending = normalize(
            &raw(1, "b", "APPROVED", json!([])),
            "pullRequest",
            false,
            None,
        );
        assert!(!ci_running(&pending));
        pending["checks"]["state"] = json!("PENDING");
        assert!(ci_running(&pending));
        pending["state"] = json!("MERGED");
        assert!(!ci_running(&pending));
    }
}
