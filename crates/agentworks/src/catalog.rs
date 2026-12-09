use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default, rename = "tasksEnabled")]
    pub tasks_enabled: bool,
    #[serde(default, rename = "workspacePolicy")]
    pub workspace_policy: crate::worktrees::Policy,
    #[serde(
        default,
        rename = "defaultCommunicationRole",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_communication_role: Option<crate::communication::Role>,
    #[serde(
        default,
        rename = "sessionRouting",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_routing: Option<crate::routing::ProjectSettings>,
    #[serde(default, rename = "locationIds")]
    pub location_ids: Vec<String>,
    /// Explicit project folders in preference order. The first is the default
    /// for new sessions; location_ids also includes historical session folders.
    #[serde(default, rename = "directoryIds")]
    pub directory_ids: Vec<String>,
    /// Where new sessions in this project start on each host, keyed by host
    /// id, unless the request names a directory. Set only explicitly; grouping
    /// never depends on it.
    #[serde(
        default,
        rename = "defaultLocations",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub default_locations: BTreeMap<String, String>,
    /// Pre-per-host catalogs saved one directory; `Catalog::open` moves it
    /// into `default_locations` under its location's host.
    #[serde(default, rename = "defaultLocationId", skip_serializing)]
    legacy_default_location_id: Option<String>,
    #[serde(default)]
    pub archived: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    pub id: String,
    pub host_id: String,
    pub path: PathBuf,
}
pub use agentworks_runtime::remote::{DEFAULT_REMOTE_COMMAND, Host};
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<crate::mcp_upstreams::Server>,
    /// Stdio servers each local session's harness launches itself, beside the
    /// Agentworks bridge. Absent in a settings request keeps the saved list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_mcp_servers: Option<Vec<crate::mcp::SessionServer>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<agentworks_workspace::config::Settings>,
    pub roots: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub default_models: HashMap<String, String>,
    /// Goose profile used for new sessions unless the request chooses otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_communication_role: Option<crate::communication::Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_default_permission_mode: Option<crate::permission_modes::ClaudeDefault>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_default_permission_mode: Option<crate::permission_modes::CodexDefault>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity_default_permission_mode: Option<crate::permission_modes::AntigravityDefault>,
    /// Goose asks its session model for a short label per tool call; absent is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goose_tool_labels: Option<bool>,
    /// Prefer ACP v2 when a Claude connection next starts. Absent uses the
    /// service's initial environment default; saved false overrides that default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_acp_v2: Option<bool>,
    /// Prefer ACP v2 when a Codex connection next starts. Absent uses the
    /// service's initial environment default; saved false overrides that default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_acp_v2: Option<bool>,
    /// L-07 saved default; absent keeps the built-in default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeouts: Option<crate::timeouts::Policy>,
    /// U-02 saved notification policy; absent keeps the default (off).
    #[serde(default)]
    pub notifications: crate::notifications::Settings,
    /// Harnesses allowed to run at once; absent keeps the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_sessions: Option<u32>,
    /// Minutes an idle harness runs before it is put to sleep; 0 never sleeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_sleep_minutes: Option<u32>,
    /// Harnesses left out of the new-session picker; their sessions still run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_providers: Option<Vec<String>>,
    /// Opt-in harnesses (`provider::OPT_IN`) offered in the new-session picker;
    /// the rest stay hidden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_providers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_routing: Option<crate::routing::Settings>,
    /// Minutes without use before password-protected secrets lock; 0 never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets_lock_minutes: Option<u32>,
}
pub const DEFAULT_SECRETS_LOCK_MINUTES: u32 = 60;
pub const MAX_SECRETS_LOCK_MINUTES: u32 = 24 * 60;
pub const DEFAULT_ACTIVE_SESSIONS: u32 = 32;
pub const MAX_ACTIVE_SESSIONS: u32 = 256;
/// Longer than the 1-hour extended prompt-cache lifetime, so sleeping never
/// discards a cache that is still warm.
pub const DEFAULT_IDLE_SLEEP_MINUTES: u32 = 120;
pub const MIN_IDLE_SLEEP_MINUTES: u32 = 60;
pub const MAX_IDLE_SLEEP_MINUTES: u32 = 7 * 24 * 60;
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct CatalogData {
    #[serde(default)]
    pub notification_inbox: Vec<crate::notifications::Alert>,
    #[serde(default)]
    pub github: crate::github::Config,
    pub projects: Vec<Project>,
    pub locations: Vec<Location>,
    #[serde(default)]
    pub hosts: Vec<Host>,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub tasks: HashMap<String, crate::tasks::ProjectTasks>,
    /// The orchestrator slot: one ungrouped session that manages every project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<String>,
    /// Set once `adopt_session_directories` has run, so a folder list the
    /// person later clears is never refilled from session history.
    #[serde(default, rename = "sessionDirectoriesAdopted")]
    pub session_directories_adopted: bool,
}
pub struct Catalog {
    path: PathBuf,
    pub data: CatalogData,
}
impl Catalog {
    pub fn notification_inbox(
        &mut self,
        alerts: Vec<crate::notifications::Alert>,
    ) -> io::Result<()> {
        let mut data = self.data.clone();
        data.notification_inbox = alerts;
        self.save(data)
    }
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let mut data: CatalogData = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => CatalogData::default(),
            Err(e) => return Err(e),
        };
        // The retired npm harnesses' default models carry over to their Rust bridges.
        let models = &mut data.settings.default_models;
        for (legacy, native) in [("claude", "claude-rust"), ("codex", "codex-rust")] {
            if let Some(model) = models.get(legacy).cloned() {
                models.entry(native.into()).or_insert(model);
            }
        }
        migrate_slugs(&mut data)?;
        migrate_default_locations(&mut data);
        crate::tasks::validate_catalog(&data)?;
        crate::mcp_upstreams::validate(&data.settings.mcp_servers)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Self { path, data })
    }
    pub(crate) fn save(&mut self, data: CatalogData) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, serde_json::to_vec_pretty(&data)?)?;
        std::fs::rename(temporary, &self.path)?;
        self.data = data;
        Ok(())
    }
    pub fn set_orchestrator(&mut self, id: Option<String>) -> io::Result<()> {
        let mut data = self.data.clone();
        data.orchestrator = id;
        self.save(data)
    }
    pub fn settings(&mut self, settings: Settings) -> io::Result<()> {
        let mut data = self.data.clone();
        data.settings = settings;
        self.save(data)
    }
    /// U-02 updates only the notification policy, leaving other settings untouched.
    pub fn notifications(
        &mut self,
        notifications: crate::notifications::Settings,
    ) -> io::Result<()> {
        let mut data = self.data.clone();
        data.settings.notifications = notifications;
        self.save(data)
    }
    pub fn github(&mut self, github: crate::github::Config) -> io::Result<()> {
        let mut data = self.data.clone();
        data.github = github;
        self.save(data)
    }
    pub fn contains(&self, id: &str) -> bool {
        self.data.projects.iter().any(|p| p.id == id)
    }
    pub fn communication_role(&self, project_id: Option<&str>) -> crate::communication::Role {
        project_id
            .and_then(|id| self.data.projects.iter().find(|p| p.id == id))
            .and_then(|p| p.default_communication_role)
            .or(self.data.settings.default_communication_role)
            .unwrap_or_default()
    }
    #[cfg(test)]
    pub fn project(
        &mut self,
        id: Option<&str>,
        name: &str,
        role: Option<Option<crate::communication::Role>>,
    ) -> Result<Project, String> {
        self.project_with_slug(id, name, role, None)
    }
    #[cfg(test)]
    pub fn project_with_slug(
        &mut self,
        id: Option<&str>,
        name: &str,
        role: Option<Option<crate::communication::Role>>,
        slug: Option<&str>,
    ) -> Result<Project, String> {
        self.project_with_options(id, name, role, slug, None)
    }
    /// Save project identity and the optional ticket opt-in in one atomic write.
    pub fn project_with_options(
        &mut self,
        id: Option<&str>,
        name: &str,
        role: Option<Option<crate::communication::Role>>,
        slug: Option<&str>,
        tasks_enabled: Option<bool>,
    ) -> Result<Project, String> {
        if let Some(slug) = slug
            && (!valid_slug(slug)
                || self
                    .data
                    .projects
                    .iter()
                    .any(|p| Some(p.id.as_str()) != id && p.slug == slug))
        {
            return Err(
                "Use a unique uppercase project slug (2-20 letters/digits, starting with a letter)"
                    .into(),
            );
        }
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err("Use a project name between 1 and 80 characters".into());
        }
        if name.eq_ignore_ascii_case("ungrouped") {
            return Err("Ungrouped is reserved for sessions without a project".into());
        }
        if self
            .data
            .projects
            .iter()
            .any(|p| Some(p.id.as_str()) != id && p.name.to_lowercase() == name.to_lowercase())
        {
            return Err("A project with that name already exists".into());
        }
        let mut data = self.data.clone();
        let project = if let Some(id) = id {
            let project = data
                .projects
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or("Project not found")?;
            project.name = name.into();
            if let Some(role) = role {
                project.default_communication_role = role;
            }
            project.clone()
        } else {
            let project = Project {
                id: Uuid::new_v4().to_string(),
                name: name.into(),
                slug: unique_slug(&data, name),
                location_ids: Vec::new(),
                directory_ids: Vec::new(),
                default_locations: BTreeMap::new(),
                legacy_default_location_id: None,
                workspace_policy: Default::default(),
                archived: false,
                tasks_enabled: false,
                default_communication_role: role.flatten(),
                session_routing: None,
            };
            data.projects.push(project.clone());
            project
        };
        let mut project = project;
        if let Some(slug) = slug {
            project.slug = slug.into();
            data.projects
                .iter_mut()
                .find(|p| p.id == project.id)
                .unwrap()
                .slug = slug.into();
        }
        if let Some(enabled) = tasks_enabled {
            project.tasks_enabled = enabled;
            data.projects
                .iter_mut()
                .find(|p| p.id == project.id)
                .unwrap()
                .tasks_enabled = enabled;
        }
        self.save(data)
            .map_err(|_| "Could not save project metadata")?;
        Ok(project)
    }
    pub fn workspace_policy(
        &mut self,
        id: &str,
        policy: crate::worktrees::Policy,
    ) -> Result<(), String> {
        let mut data = self.data.clone();
        data.projects
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or("Project not found")?
            .workspace_policy = policy;
        self.save(data)
            .map_err(|_| "Could not save workspace policy".into())
    }
    pub fn set_project_session_routing(
        &mut self,
        id: &str,
        routing: Option<crate::routing::ProjectSettings>,
    ) -> Result<Project, String> {
        let mut data = self.data.clone();
        let project = data
            .projects
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or("Project not found")?;
        project.session_routing = routing;
        let updated = project.clone();
        self.save(data)
            .map_err(|_| "Could not save project routing settings".to_owned())?;
        Ok(updated)
    }
    pub fn set_archived(&mut self, id: &str, archived: bool) -> Result<Project, String> {
        let mut data = self.data.clone();
        let project = data
            .projects
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or("Project not found")?;
        project.archived = archived;
        let project = project.clone();
        self.save(data)
            .map_err(|_| "Could not save project metadata")?;
        Ok(project)
    }
    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        if !self.contains(id) {
            return Err("Project not found".into());
        }
        let mut data = self.data.clone();
        data.projects.retain(|p| p.id != id);
        data.tasks.remove(id);
        self.save(data)
            .map_err(|_| "Could not save project metadata".into())
    }
    /// Sets or clears the project's default location on one host, recording
    /// a new location as one of the project's locations. Other hosts keep
    /// theirs, and clearing leaves the location list untouched.
    pub fn set_default_location(
        &mut self,
        project_id: &str,
        host_id: &str,
        location_id: Option<&str>,
    ) -> Result<Project, String> {
        let mut data = self.data.clone();
        if let Some(id) = location_id
            && !data
                .locations
                .iter()
                .any(|l| l.id == id && l.host_id == host_id)
        {
            return Err("Directory not found".into());
        }
        let project = data
            .projects
            .iter_mut()
            .find(|p| p.id == project_id)
            .ok_or("Project not found")?;
        match location_id {
            Some(id) => {
                let old = project.default_locations.get(host_id);
                let position = project
                    .directory_ids
                    .iter()
                    .position(|value| Some(value) == old)
                    .unwrap_or(project.directory_ids.len());
                project
                    .directory_ids
                    .retain(|value| Some(value) != old && value != id);
                project
                    .directory_ids
                    .insert(position.min(project.directory_ids.len()), id.into());
                project.default_locations.insert(host_id.into(), id.into());
                if !project.location_ids.iter().any(|l| l == id) {
                    project.location_ids.push(id.into());
                }
            }
            None => {
                project.directory_ids.retain(|id| {
                    !data
                        .locations
                        .iter()
                        .any(|l| &l.id == id && l.host_id == host_id)
                });
                project.default_locations.remove(host_id);
            }
        }
        let project = project.clone();
        self.save(data)
            .map_err(|_| "Could not save project directory")?;
        Ok(project)
    }
    pub fn set_directories(
        &mut self,
        project_id: &str,
        ids: Vec<String>,
    ) -> Result<Project, String> {
        let mut data = self.data.clone();
        if ids
            .iter()
            .any(|id| !data.locations.iter().any(|l| &l.id == id))
        {
            return Err("Directory not found".into());
        }
        let project = data
            .projects
            .iter_mut()
            .find(|p| p.id == project_id)
            .ok_or("Project not found")?;
        project.directory_ids.clear();
        project.default_locations.clear();
        for id in ids {
            if project.directory_ids.contains(&id) {
                continue;
            }
            let location = data.locations.iter().find(|l| l.id == id).unwrap();
            project
                .default_locations
                .entry(location.host_id.clone())
                .or_insert(id.clone());
            if !project.location_ids.contains(&id) {
                project.location_ids.push(id.clone());
            }
            project.directory_ids.push(id);
        }
        let project = project.clone();
        self.save(data)
            .map_err(|_| "Could not save project directories")?;
        Ok(project)
    }
    /// One-time carry-over for catalogs saved before explicit project folders.
    /// Earlier builds started a project's new sessions in its newest session's
    /// source checkout when no directory was saved; the explicit-only folder
    /// list dropped that, so those projects appeared to lose their folders.
    /// A project with no saved folders adopts, per host, the newest source
    /// among `sources` (project id, host id, source path, created), local
    /// host first. Projects with any saved folder are never touched, and the
    /// catalog records that this ran so later clears are respected.
    pub fn adopt_session_directories(
        &mut self,
        sources: &[(String, String, PathBuf, u64)],
    ) -> io::Result<Vec<String>> {
        if self.data.session_directories_adopted {
            return Ok(Vec::new());
        }
        let mut data = self.data.clone();
        let mut adopted = Vec::new();
        for project in &mut data.projects {
            if !project.directory_ids.is_empty() || !project.default_locations.is_empty() {
                continue;
            }
            let mut newest: BTreeMap<&str, (&Path, u64)> = BTreeMap::new();
            for (project_id, host_id, path, created) in sources {
                if project_id != &project.id || path.as_os_str().is_empty() {
                    continue;
                }
                let entry = newest.entry(host_id).or_insert((path, *created));
                if *created > entry.1 {
                    *entry = (path, *created);
                }
            }
            let mut picks: Vec<_> = newest.into_iter().collect();
            picks.sort_by_key(|(host, (_, created))| {
                (*host != "local", std::cmp::Reverse(*created))
            });
            for (host_id, (path, _)) in picks {
                let id = match data
                    .locations
                    .iter()
                    .find(|l| l.host_id == host_id && l.path == path)
                {
                    Some(location) => location.id.clone(),
                    None => {
                        let id = Uuid::new_v4().to_string();
                        data.locations.push(Location {
                            id: id.clone(),
                            host_id: host_id.into(),
                            path: path.into(),
                        });
                        id
                    }
                };
                project
                    .default_locations
                    .entry(host_id.into())
                    .or_insert(id.clone());
                if !project.location_ids.contains(&id) {
                    project.location_ids.push(id.clone());
                }
                project.directory_ids.push(id);
            }
            if !project.directory_ids.is_empty() {
                adopted.push(project.id.clone());
            }
        }
        data.session_directories_adopted = true;
        self.save(data)?;
        Ok(adopted)
    }
    pub fn first_directory(&self, project_id: Option<&str>) -> Option<Location> {
        let project = self
            .data
            .projects
            .iter()
            .find(|p| Some(p.id.as_str()) == project_id)?;
        let id = project.directory_ids.first()?;
        self.data.locations.iter().find(|l| &l.id == id).cloned()
    }
    /// The project's default location on a host, if one is set.
    pub fn default_location(&self, project_id: Option<&str>, host_id: &str) -> Option<Location> {
        let project = self
            .data
            .projects
            .iter()
            .find(|p| Some(p.id.as_str()) == project_id)?;
        let id = project.default_locations.get(host_id)?;
        self.data
            .locations
            .iter()
            .find(|l| &l.id == id && l.host_id == host_id)
            .cloned()
    }
    pub fn attach_location(&mut self, project_id: &str, location_id: &str) -> io::Result<()> {
        let mut data = self.data.clone();
        if let Some(project) = data.projects.iter_mut().find(|p| p.id == project_id)
            && !project.location_ids.iter().any(|id| id == location_id)
        {
            project.location_ids.push(location_id.into());
            self.save(data)?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub fn location(&mut self, path: &Path) -> io::Result<Location> {
        self.location_on("local", path)
    }
    pub fn location_on(&mut self, host_id: &str, path: &Path) -> io::Result<Location> {
        if let Some(location) = self
            .data
            .locations
            .iter()
            .find(|l| l.host_id == host_id && l.path == path)
        {
            return Ok(location.clone());
        }
        let location = Location {
            id: Uuid::new_v4().to_string(),
            host_id: host_id.into(),
            path: path.into(),
        };
        let mut data = self.data.clone();
        data.locations.push(location.clone());
        self.save(data)?;
        Ok(location)
    }
    pub fn credentials_dir(&self) -> PathBuf {
        self.path
            .parent()
            .unwrap_or(Path::new("."))
            .join("host-keys")
    }
    pub fn add_host(
        &mut self,
        name: &str,
        destination: &str,
        command: &str,
    ) -> Result<Host, String> {
        self.add_managed_host(name, destination, command, None, None)
    }
    pub fn add_managed_host(
        &mut self,
        name: &str,
        destination: &str,
        command: &str,
        identity_file: Option<PathBuf>,
        known_hosts_file: Option<PathBuf>,
    ) -> Result<Host, String> {
        let mut host = self.prepare_host(name, destination, command)?;
        host.identity_file = identity_file;
        host.known_hosts_file = known_hosts_file;
        let mut data = self.data.clone();
        data.hosts.push(host.clone());
        self.save(data).map_err(|_| "Could not save host")?;
        Ok(host)
    }
    pub fn prepare_host(
        &self,
        name: &str,
        destination: &str,
        command: &str,
    ) -> Result<Host, String> {
        let (name, destination, command) = self.check_host(None, name, destination, command)?;
        Ok(Host {
            id: Uuid::new_v4().to_string(),
            name,
            destination,
            identity_file: None,
            known_hosts_file: None,
            command,
            roots: Vec::new(),
            tools: Default::default(),
            environment: Default::default(),
        })
    }
    /// Validates a host's editable fields; `id` is the host being edited, whose
    /// own name does not count as taken.
    fn check_host(
        &self,
        id: Option<&str>,
        name: &str,
        destination: &str,
        command: &str,
    ) -> Result<(String, String, String), String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err("Use a host name between 1 and 80 characters".into());
        }
        if name.eq_ignore_ascii_case("local") {
            return Err("Local is reserved for this machine".into());
        }
        if self
            .data
            .hosts
            .iter()
            .any(|h| Some(h.id.as_str()) != id && h.name.to_lowercase() == name.to_lowercase())
        {
            return Err("A host with that name already exists".into());
        }
        let destination = destination.trim();
        // Passed to ssh as an argument, so refuse anything ssh could read as an option.
        if destination.is_empty()
            || destination.len() > 255
            || destination.starts_with('-')
            || !destination
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-@:/[]%".contains(c))
        {
            return Err("Use an SSH destination such as user@host, a ~/.ssh/config alias, or ssh://user@host:port".into());
        }
        let command = match command.trim() {
            "" => DEFAULT_REMOTE_COMMAND,
            c => c,
        };
        if command.len() > 400 || command.chars().any(char::is_control) {
            return Err("Use a single-line remote command under 400 characters".into());
        }
        Ok((name.into(), destination.into(), command.into()))
    }
    /// Renames a host or changes how it is reached. A host this server
    /// installed keeps its own launch command; `command` applies to others.
    pub fn update_host(
        &mut self,
        id: &str,
        name: &str,
        destination: &str,
        command: Option<&str>,
    ) -> Result<Host, String> {
        let current = self
            .data
            .hosts
            .iter()
            .find(|h| h.id == id)
            .ok_or("Host not found")?;
        let command = match command {
            Some(c) if current.identity_file.is_none() => c,
            _ => current.command.as_str(),
        }
        .to_owned();
        let (name, destination, command) =
            self.check_host(Some(id), name, destination, &command)?;
        let mut data = self.data.clone();
        let host = data.hosts.iter_mut().find(|h| h.id == id).unwrap();
        host.name = name;
        host.destination = destination;
        host.command = command;
        let host = host.clone();
        self.save(data).map_err(|_| "Could not save host")?;
        Ok(host)
    }
    pub fn set_host_roots(&mut self, id: &str, roots: Vec<String>) -> Result<Host, String> {
        let mut cleaned: Vec<String> = Vec::new();
        for root in roots {
            if root.trim().is_empty() {
                return Err("Working directory cannot be empty".into());
            }
            // Stored `/`-separated for every host OS; Windows workers accept that form.
            let Some(root) = agentworks_workspace::paths::normalize(&root)
                .filter(|r| r.len() <= 4096 && !r.chars().any(char::is_control))
            else {
                return Err(format!(
                    "Use absolute paths (/srv/work, C:/work) or ~/… paths, not {}",
                    root.trim()
                ));
            };
            if !cleaned.contains(&root) {
                cleaned.push(root);
            }
        }
        if cleaned.len() > 50 {
            return Err("Use at most 50 working directories per host".into());
        }
        let mut data = self.data.clone();
        let host = data
            .hosts
            .iter_mut()
            .find(|h| h.id == id)
            .ok_or("Host not found")?;
        host.roots = cleaned;
        let host = host.clone();
        self.save(data).map_err(|_| "Could not save host")?;
        Ok(host)
    }
    /// Sets the harness tool paths and extra environment a host's worker uses.
    pub fn set_host_environment(
        &mut self,
        id: &str,
        tools: BTreeMap<String, String>,
        environment: BTreeMap<String, String>,
    ) -> Result<Host, String> {
        let value_ok = |v: &str| v.len() <= 4096 && !v.chars().any(char::is_control);
        let mut cleaned_tools = BTreeMap::new();
        for (tool, path) in tools {
            if !agentworks_runtime::remote::TOOL_VARIABLES
                .iter()
                .any(|(known, _)| *known == tool)
            {
                return Err(format!("{tool} is not a harness tool"));
            }
            let path = path.trim();
            if path.is_empty() {
                continue;
            }
            if !value_ok(path) {
                return Err(format!("Use a single-line path for {tool}"));
            }
            cleaned_tools.insert(tool, path.to_owned());
        }
        let mut cleaned = BTreeMap::new();
        for (name, value) in environment {
            let name = name.trim().to_owned();
            check_host_variable(&name)?;
            if !value_ok(&value) {
                return Err(format!("Use a single-line value for {name}"));
            }
            if cleaned
                .keys()
                .any(|n: &String| n.eq_ignore_ascii_case(&name))
            {
                return Err(format!("{name} is set twice"));
            }
            cleaned.insert(name, value);
        }
        if cleaned.len() > 100 {
            return Err("Use at most 100 environment variables per host".into());
        }
        let mut data = self.data.clone();
        let host = data
            .hosts
            .iter_mut()
            .find(|h| h.id == id)
            .ok_or("Host not found")?;
        host.tools = cleaned_tools;
        host.environment = cleaned;
        let host = host.clone();
        self.save(data).map_err(|_| "Could not save host")?;
        Ok(host)
    }
    /// Points a host at a newly installed worker release.
    pub fn set_host_command(&mut self, id: &str, command: &str) -> Result<Host, String> {
        let mut data = self.data.clone();
        let host = data
            .hosts
            .iter_mut()
            .find(|h| h.id == id)
            .ok_or("Host not found")?;
        host.command = command.into();
        let host = host.clone();
        self.save(data).map_err(|_| "Could not save host")?;
        Ok(host)
    }
    /// Removes a host and the locations recorded on it. Callers must first
    /// make sure no sessions remain there.
    pub fn remove_host(&mut self, id: &str) -> Result<(), String> {
        if !self.data.hosts.iter().any(|h| h.id == id) {
            return Err("Host not found".into());
        }
        let mut data = self.data.clone();
        let gone: Vec<String> = data
            .locations
            .iter()
            .filter(|l| l.host_id == id)
            .map(|l| l.id.clone())
            .collect();
        data.locations.retain(|l| l.host_id != id);
        for project in &mut data.projects {
            project.location_ids.retain(|l| !gone.contains(l));
            project.directory_ids.retain(|l| !gone.contains(l));
            project.default_locations.remove(id);
        }
        data.hosts.retain(|h| h.id != id);
        self.save(data).map_err(|_| "Could not save host".into())
    }
}

/// Moves a pre-per-host project directory under the host its location is on.
/// A dangling legacy id is dropped, as the old lookup would have ignored it.
fn migrate_default_locations(data: &mut CatalogData) {
    for project in &mut data.projects {
        if let Some(id) = project.legacy_default_location_id.take()
            && let Some(location) = data.locations.iter().find(|l| l.id == id)
        {
            project
                .default_locations
                .entry(location.host_id.clone())
                .or_insert(id);
        }
        if project.directory_ids.is_empty() {
            for id in project
                .location_ids
                .iter()
                .chain(project.default_locations.values())
            {
                if project.default_locations.values().any(|value| value == id)
                    && data.locations.iter().any(|l| &l.id == id)
                    && !project.directory_ids.contains(id)
                {
                    project.directory_ids.push(id.clone());
                }
            }
        }
    }
}

/// Host variable names: an environment name the worker and harnesses do not own.
/// `PATH` is refused because a value would replace, not extend, the host's.
fn check_host_variable(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = name.len() <= 128
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return Err(format!(
            "{name:?} is not an environment variable name: use letters, digits and _"
        ));
    }
    let upper = name.to_ascii_uppercase();
    if upper.starts_with("AGENTWORKS_") || upper == "PATH" {
        return Err(format!(
            "{name} is managed by Agentworks; it cannot be set per host"
        ));
    }
    if let Some((tool, _)) = agentworks_runtime::remote::TOOL_VARIABLES
        .iter()
        .find(|(_, variable)| *variable == upper)
    {
        return Err(format!("Set {name} with the {tool} path instead"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_model_provider_is_optional_and_camel_case() {
        let legacy: Settings = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(legacy.default_model_provider.is_none());
        let selected: Settings =
            serde_json::from_value(serde_json::json!({"defaultModelProvider":"profile"})).unwrap();
        assert_eq!(selected.default_model_provider.as_deref(), Some("profile"));
        assert_eq!(
            serde_json::to_value(selected).unwrap()["defaultModelProvider"],
            "profile"
        );
        let cleared: Settings =
            serde_json::from_value(serde_json::json!({"defaultModelProvider":null})).unwrap();
        assert!(cleared.default_model_provider.is_none());
    }

    /// Regression: catalogs saved before explicit folders had projects whose
    /// sessions started in their newest session's checkout with no saved
    /// directory. Upgrading must carry that folder over once, keep saved
    /// folders untouched, and never refill a list cleared afterwards.
    #[test]
    fn pre_folder_catalog_keeps_session_folders_after_upgrade() {
        let path = std::env::temp_dir().join(format!("agentworks-adopt-{}.json", Uuid::new_v4()));
        // Shape of a catalog written by the build before `directoryIds`.
        std::fs::write(
            &path,
            r#"{"projects":[
                {"id":"implicit","name":"Implicit","locationIds":["wt"]},
                {"id":"saved","name":"Saved","locationIds":["s"],"defaultLocations":{"local":"s"}},
                {"id":"empty","name":"Empty"}],
              "locations":[
                {"id":"wt","hostId":"local","path":"/repo/.worktrees/a"},
                {"id":"s","hostId":"local","path":"/srv/saved"}]}"#,
        )
        .unwrap();
        let mut catalog = Catalog::open(path.clone()).unwrap();
        assert!(catalog.first_directory(Some("implicit")).is_none());
        let sources = [
            (
                "implicit".into(),
                "local".into(),
                PathBuf::from("/repo/old"),
                1,
            ),
            ("implicit".into(), "local".into(), PathBuf::from("/repo"), 5),
            (
                "implicit".into(),
                "rock".into(),
                PathBuf::from("/srv/remote"),
                9,
            ),
            (
                "saved".into(),
                "local".into(),
                PathBuf::from("/elsewhere"),
                9,
            ),
        ];
        let adopted = catalog.adopt_session_directories(&sources).unwrap();
        assert_eq!(adopted, ["implicit"]);
        let catalog = Catalog::open(path.clone()).unwrap();
        let folders = |c: &Catalog, id: &str| -> Vec<(String, PathBuf)> {
            let p = c.data.projects.iter().find(|p| p.id == id).unwrap();
            p.directory_ids
                .iter()
                .map(|d| {
                    let l = c.data.locations.iter().find(|l| &l.id == d).unwrap();
                    (l.host_id.clone(), l.path.clone())
                })
                .collect()
        };
        // Newest source per host, local first; history and saved folders intact.
        assert_eq!(
            folders(&catalog, "implicit"),
            [
                ("local".into(), PathBuf::from("/repo")),
                ("rock".into(), PathBuf::from("/srv/remote"))
            ]
        );
        assert!(
            catalog.data.projects[0]
                .location_ids
                .contains(&"wt".to_string())
        );
        assert_eq!(
            folders(&catalog, "saved"),
            [("local".into(), PathBuf::from("/srv/saved"))]
        );
        assert!(folders(&catalog, "empty").is_empty());
        assert_eq!(catalog.data.locations.len(), 4);
        // A list cleared after the upgrade stays cleared across restarts.
        let mut catalog = catalog;
        catalog.set_directories("implicit", vec![]).unwrap();
        assert!(
            catalog
                .adopt_session_directories(&sources)
                .unwrap()
                .is_empty()
        );
        let catalog = Catalog::open(path.clone()).unwrap();
        assert!(folders(&catalog, "implicit").is_empty());
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn ordered_directories_persist_and_clear_without_using_history() {
        let path =
            std::env::temp_dir().join(format!("agentworks-directories-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        let project = catalog.project(None, "Folders", None).unwrap();
        let local = catalog.location(Path::new("/repo/local")).unwrap();
        let remote = catalog
            .location_on("rock", Path::new("/repo/remote"))
            .unwrap();
        let second = catalog
            .location_on("rock", Path::new("/repo/second"))
            .unwrap();
        assert!(catalog.first_directory(Some(&project.id)).is_none());
        catalog
            .set_directories(
                &project.id,
                vec![remote.id.clone(), local.id.clone(), second.id.clone()],
            )
            .unwrap();
        let mut catalog = Catalog::open(path.clone()).unwrap();
        assert_eq!(
            catalog.first_directory(Some(&project.id)).unwrap().id,
            remote.id
        );
        assert_eq!(
            catalog
                .default_location(Some(&project.id), "rock")
                .unwrap()
                .id,
            remote.id
        );
        let reordered = catalog
            .set_directories(
                &project.id,
                vec![second.id.clone(), remote.id.clone(), local.id.clone()],
            )
            .unwrap();
        assert_eq!(
            reordered.directory_ids,
            [second.id.clone(), remote.id.clone(), local.id.clone()]
        );
        assert_eq!(
            catalog
                .default_location(Some(&project.id), "rock")
                .unwrap()
                .id,
            second.id
        );
        // A legacy client saving the same host default cannot change ordering.
        catalog
            .set_default_location(&project.id, "rock", Some(&second.id))
            .unwrap();
        assert_eq!(
            catalog.first_directory(Some(&project.id)).unwrap().id,
            second.id
        );
        assert!(
            catalog
                .set_directories(&project.id, vec!["missing".into()])
                .is_err()
        );
        assert_eq!(
            catalog.first_directory(Some(&project.id)).unwrap().id,
            second.id
        );
        catalog.set_directories(&project.id, vec![]).unwrap();
        let catalog = Catalog::open(path.clone()).unwrap();
        assert!(catalog.first_directory(Some(&project.id)).is_none());
        assert!(
            catalog
                .default_location(Some(&project.id), "rock")
                .is_none()
        );
        assert_eq!(catalog.data.projects[0].location_ids.len(), 3);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn default_location_is_explicit_and_survives_reload_and_rename() {
        let path = std::env::temp_dir().join(format!("agentworks-default-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        let existing = catalog.project(None, "Existing", None).unwrap();
        let project = catalog.project(None, "Thing", None).unwrap();
        assert!(
            catalog
                .default_location(Some(&project.id), "local")
                .is_none()
        );
        let location = catalog.location(Path::new("/srv/thing")).unwrap();
        assert!(
            catalog
                .set_default_location(&project.id, "local", Some("missing"))
                .is_err()
        );
        // A location is only a default on the host it lives on.
        assert!(
            catalog
                .set_default_location(&project.id, "mac", Some(&location.id))
                .is_err()
        );
        catalog
            .set_default_location(&project.id, "local", Some(&location.id))
            .unwrap();
        catalog
            .project(Some(&project.id), "Renamed thing", None)
            .unwrap();
        let mut catalog = Catalog::open(path.clone()).unwrap();
        assert_eq!(
            catalog
                .default_location(Some(&project.id), "local")
                .unwrap()
                .path,
            Path::new("/srv/thing")
        );
        let saved = catalog
            .data
            .projects
            .iter()
            .find(|p| p.id == project.id)
            .unwrap();
        assert_eq!(saved.location_ids, std::slice::from_ref(&location.id));
        // Other projects are never changed by setting one project's directory.
        assert!(
            catalog
                .default_location(Some(&existing.id), "local")
                .is_none()
        );
        catalog
            .set_default_location(&project.id, "local", None)
            .unwrap();
        assert!(
            catalog
                .default_location(Some(&project.id), "local")
                .is_none()
        );
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn default_locations_are_per_host() {
        let path = std::env::temp_dir().join(format!("agentworks-hosts-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        let project = catalog.project(None, "Thing", None).unwrap();
        let linux = catalog.location(Path::new("/home/me/thing")).unwrap();
        let mac = catalog
            .location_on("mac", Path::new("/Users/me/src/thing"))
            .unwrap();
        catalog
            .set_default_location(&project.id, "local", Some(&linux.id))
            .unwrap();
        catalog
            .set_default_location(&project.id, "mac", Some(&mac.id))
            .unwrap();
        let catalog = Catalog::open(path.clone()).unwrap();
        assert_eq!(
            catalog
                .default_location(Some(&project.id), "local")
                .unwrap()
                .id,
            linux.id
        );
        assert_eq!(
            catalog
                .default_location(Some(&project.id), "mac")
                .unwrap()
                .id,
            mac.id
        );
        assert!(
            catalog
                .default_location(Some(&project.id), "other")
                .is_none()
        );
        let mut catalog = catalog;
        // Clearing one host keeps the others.
        catalog
            .set_default_location(&project.id, "mac", None)
            .unwrap();
        assert!(catalog.default_location(Some(&project.id), "mac").is_none());
        assert!(
            catalog
                .default_location(Some(&project.id), "local")
                .is_some()
        );
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn legacy_default_location_moves_under_its_host() {
        let path = std::env::temp_dir().join(format!("agentworks-legacy-{}.json", Uuid::new_v4()));
        std::fs::write(
            &path,
            r#"{"projects":[
                {"id":"a","name":"A","slug":"AA","locationIds":["l1"],"defaultLocationId":"l1"},
                {"id":"b","name":"B","slug":"BB","locationIds":[],"defaultLocationId":"gone"}],
              "locations":[{"id":"l1","hostId":"box","path":"/srv/a"}]}"#,
        )
        .unwrap();
        let mut catalog = Catalog::open(path.clone()).unwrap();
        assert_eq!(
            catalog.default_location(Some("a"), "box").unwrap().path,
            Path::new("/srv/a")
        );
        assert!(catalog.default_location(Some("a"), "local").is_none());
        assert_eq!(catalog.data.projects[0].directory_ids, ["l1"]);
        assert_eq!(catalog.first_directory(Some("a")).unwrap().host_id, "box");
        assert!(catalog.data.projects[1].default_locations.is_empty());
        catalog.save(catalog.data.clone()).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("defaultLocationId"));
        assert!(
            Catalog::open(path.clone())
                .unwrap()
                .default_location(Some("a"), "box")
                .is_some()
        );
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn communication_defaults_inherit_and_survive_reload() {
        use crate::communication::Role;
        let path = std::env::temp_dir().join(format!("agentworks-roles-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        let project = catalog.project(None, "Inherited", None).unwrap();
        assert_eq!(
            catalog.communication_role(Some(&project.id)),
            Role::Participant
        );
        let access = Role::default().access();
        assert!(access.communicate);
        assert!(
            !access.start_sessions
                && !access.prompt_sessions
                && !access.cancel_sessions
                && !access.run_automations
                && !access.restart_service
        );
        catalog
            .settings(Settings {
                default_communication_role: Some(Role::Coordinator),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            catalog.communication_role(Some(&project.id)),
            Role::Coordinator
        );
        catalog
            .project(Some(&project.id), "Override", Some(Some(Role::Off)))
            .unwrap();
        catalog.project(Some(&project.id), "Renamed", None).unwrap();
        let mut catalog = Catalog::open(path.clone()).unwrap();
        assert_eq!(catalog.communication_role(None), Role::Coordinator);
        assert_eq!(catalog.communication_role(Some(&project.id)), Role::Off);
        catalog
            .project(Some(&project.id), "Inherited again", Some(None))
            .unwrap();
        assert_eq!(
            catalog.communication_role(Some(&project.id)),
            Role::Coordinator
        );
        let access = Role::Coordinator.access();
        assert!(
            access.communicate
                && access.start_sessions
                && access.prompt_sessions
                && access.cancel_sessions
                && access.run_automations
        );
        assert!(!access.restart_service);
        assert!(serde_json::from_value::<Role>(serde_json::json!("admin")).is_err());
        let legacy: Project =
            serde_json::from_value(serde_json::json!({"id":"old","name":"Legacy"})).unwrap();
        assert_eq!(legacy.default_communication_role, None);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn codex_permission_default_is_compatible_and_persistent() {
        use crate::permission_modes::CodexDefault;
        let mut settings: Settings =
            serde_json::from_value(serde_json::json!({"defaultModels":{"claude":"unchanged"}}))
                .unwrap();
        assert_eq!(
            settings.codex_default_permission_mode.unwrap_or_default(),
            CodexDefault::FullAccess
        );
        let path =
            std::env::temp_dir().join(format!("agentworks-codex-setting-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        for mode in [
            CodexDefault::ReadOnly,
            CodexDefault::WorkspaceWrite,
            CodexDefault::Agent,
            CodexDefault::FullAccess,
        ] {
            settings.codex_default_permission_mode = Some(mode);
            catalog.settings(settings.clone()).unwrap();
            let saved = Catalog::open(path.clone()).unwrap().data.settings;
            assert_eq!(saved.codex_default_permission_mode, Some(mode));
            assert_eq!(saved.default_models["claude"], "unchanged");
            assert_eq!(saved.default_models["claude-rust"], "unchanged");
            assert_eq!(
                serde_json::to_value(saved).unwrap()["codexDefaultPermissionMode"],
                mode.id()
            );
        }
        // Raw sandbox policy names are not ACP mode IDs.
        assert!(
            serde_json::from_value::<Settings>(
                serde_json::json!({"codexDefaultPermissionMode":"danger-full-access"})
            )
            .is_err()
        );
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn claude_permission_default_is_compatible_and_persistent() {
        use crate::permission_modes::ClaudeDefault;
        let legacy: CatalogData = serde_json::from_value(serde_json::json!({
            "projects":[], "locations":[], "settings":{"roots":null,"defaultModels":{"codex":"unchanged"}}
        })).unwrap();
        assert_eq!(
            legacy
                .settings
                .claude_default_permission_mode
                .unwrap_or_default(),
            ClaudeDefault::Auto
        );
        assert_eq!(
            Settings::default()
                .claude_default_permission_mode
                .unwrap_or_default(),
            ClaudeDefault::Auto
        );
        let path =
            std::env::temp_dir().join(format!("agentworks-claude-setting-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        let mut settings = legacy.settings;
        settings.claude_default_permission_mode = Some(ClaudeDefault::Plan);
        catalog.settings(settings).unwrap();
        let saved = Catalog::open(path.clone()).unwrap().data.settings;
        assert_eq!(
            saved.claude_default_permission_mode,
            Some(ClaudeDefault::Plan)
        );
        assert_eq!(saved.default_models["codex"], "unchanged");
        assert_eq!(
            serde_json::to_value(&saved).unwrap()["claudeDefaultPermissionMode"],
            "plan"
        );
        assert!(
            serde_json::from_value::<Settings>(
                serde_json::json!({"claudeDefaultPermissionMode":"bypassPermissions"})
            )
            .is_err()
        );
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn projects_are_independent_of_locations_and_survive_reload() {
        let path = std::env::temp_dir().join(format!("agentworks-catalog-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        let project = catalog.project(None, "App", None).unwrap();
        let first = catalog.location(Path::new("/projects/app")).unwrap();
        let second = catalog
            .location(Path::new("/projects/app-worktree"))
            .unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(
            catalog.location(Path::new("/projects/app")).unwrap().id,
            first.id
        );
        catalog.project(Some(&project.id), "Renamed", None).unwrap();
        catalog.set_archived(&project.id, true).unwrap();
        catalog
            .settings(Settings {
                mcp_servers: Vec::new(),
                session_mcp_servers: None,
                roots: Some(vec![PathBuf::from("/projects")]),
                default_models: HashMap::from([("codex".into(), "example-model".into())]),
                default_model_provider: Some("saved-profile".into()),
                timeouts: None,
                claude_default_permission_mode: None,
                codex_default_permission_mode: None,
                antigravity_default_permission_mode: None,
                goose_tool_labels: Some(true),
                claude_acp_v2: Some(true),
                codex_acp_v2: Some(true),
                default_communication_role: None,
                notifications: Default::default(),
                max_active_sessions: Some(48),
                idle_sleep_minutes: Some(0),
                git: None,
                hidden_providers: None,
                shown_providers: None,
                session_routing: None,
                secrets_lock_minutes: Some(15),
            })
            .unwrap();
        let mut reopened = Catalog::open(path.clone()).unwrap();
        assert_eq!(
            reopened.data.settings.default_model_provider.as_deref(),
            Some("saved-profile")
        );
        assert_eq!(reopened.data.settings.max_active_sessions, Some(48));
        assert_eq!(reopened.data.settings.secrets_lock_minutes, Some(15));
        assert_eq!(reopened.data.settings.idle_sleep_minutes, Some(0));
        assert_eq!(reopened.data.settings.goose_tool_labels, Some(true));
        assert_eq!(reopened.data.settings.claude_acp_v2, Some(true));
        assert_eq!(reopened.data.settings.codex_acp_v2, Some(true));
        assert_eq!(reopened.data.projects[0].name, "Renamed");
        assert!(reopened.data.projects[0].archived);
        assert_eq!(
            reopened.data.settings.default_models["codex"],
            "example-model"
        );
        assert_eq!(
            reopened.data.settings.roots.as_ref().unwrap(),
            &vec![PathBuf::from("/projects")]
        );
        assert_eq!(reopened.data.locations.len(), 2);
        reopened.remove(&project.id).unwrap();
        assert_eq!(reopened.data.locations.len(), 2);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn hosts_can_be_renamed_and_repointed() {
        let path = std::env::temp_dir().join(format!("agentworks-hosts-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        let manual = catalog.add_host("Box", "me@box", "").unwrap();
        let managed = catalog
            .add_managed_host(
                "Rock",
                "me@rock",
                "\"$HOME/x\"/launch",
                Some("/k".into()),
                None,
            )
            .unwrap();
        // Its own name is not taken; another host's is, in any case.
        let renamed = catalog
            .update_host(&manual.id, "box", "me@box2", Some("~/bin/agentworks"))
            .unwrap();
        assert_eq!(
            (renamed.name.as_str(), renamed.destination.as_str()),
            ("box", "me@box2")
        );
        assert_eq!(renamed.command, "~/bin/agentworks");
        assert!(
            catalog
                .update_host(&manual.id, "ROCK", "me@box", None)
                .is_err()
        );
        assert!(
            catalog
                .update_host(&manual.id, "box", "-oProxyCommand=sh", None)
                .is_err()
        );
        // A host this server installed keeps the launch command it wrote.
        let moved = catalog
            .update_host(&managed.id, "Rock 2", "me@rock.lan", Some("evil"))
            .unwrap();
        assert_eq!(moved.command, managed.command);
        assert!(catalog.update_host("missing", "x", "x", None).is_err());
        let reopened = Catalog::open(path.clone()).unwrap();
        assert_eq!(reopened.data.hosts[1].name, "Rock 2");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn host_tool_paths_and_environment_are_validated_and_saved() {
        let path = std::env::temp_dir().join(format!("agentworks-hosts-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        let host = catalog.add_host("Win", "me@win", "").unwrap();
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let set = |catalog: &mut Catalog, tools: &[(&str, &str)], env: &[(&str, &str)]| {
            catalog.set_host_environment(&host.id, map(tools), map(env))
        };
        assert!(set(&mut catalog, &[("vim", "/bin/vim")], &[]).is_err());
        assert!(set(&mut catalog, &[("claude", "a\nb")], &[]).is_err());
        for bad in [
            "PATH",
            "Path",
            "AGENTWORKS_PORT",
            "CODEX_PATH",
            "1X",
            "A-B",
            "",
        ] {
            assert!(set(&mut catalog, &[], &[(bad, "v")]).is_err(), "{bad}");
        }
        assert!(set(&mut catalog, &[], &[("Foo", "a"), ("FOO", "b")]).is_err());
        assert!(set(&mut catalog, &[], &[("X", "line\nbreak")]).is_err());
        let saved = set(
            &mut catalog,
            &[("claude", r" C:\npm\claude.cmd "), ("codex", "  ")],
            &[("HTTPS_PROXY", "http://proxy:3128"), ("lower_ok", "")],
        )
        .unwrap();
        assert_eq!(saved.tools, map(&[("claude", r"C:\npm\claude.cmd")]));
        let reopened = Catalog::open(path.clone()).unwrap();
        let environment = reopened.data.hosts[0].worker_environment();
        assert_eq!(environment["CLAUDE_CODE_EXECUTABLE"], r"C:\npm\claude.cmd");
        assert_eq!(environment["HTTPS_PROXY"], "http://proxy:3128");
        assert_eq!(environment["lower_ok"], "");
        assert!(!environment.contains_key("CODEX_PATH"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn remote_hosts_are_validated_and_survive_reload() {
        let path = std::env::temp_dir().join(format!("agentworks-hosts-{}.json", Uuid::new_v4()));
        let mut catalog = Catalog::open(path.clone()).unwrap();
        assert!(catalog.add_host("Local", "box", "").is_err());
        assert!(catalog.add_host("box", "-oProxyCommand=sh", "").is_err());
        assert!(catalog.add_host("box", "user@host name", "").is_err());
        assert!(
            catalog
                .add_host("box", "box", "agentworks\nrm -rf /")
                .is_err()
        );
        let host = catalog.add_host("Build box", "dev@build.lan", "").unwrap();
        assert_eq!(host.command, DEFAULT_REMOTE_COMMAND);
        assert!(catalog.add_host("build BOX", "other", "").is_err());
        let custom = catalog
            .add_host(
                "Laptop",
                "ssh://me@[fe80::1]:2222",
                "~/agentworks/target/release/agentworks",
            )
            .unwrap();
        let reopened = Catalog::open(path.clone()).unwrap();
        assert_eq!(reopened.data.hosts.len(), 2);
        assert_eq!(reopened.data.hosts[1].command, custom.command);
        assert!(
            catalog
                .set_host_roots(&host.id, vec!["relative/path".into()])
                .is_err()
        );
        let rooted = catalog
            .set_host_roots(
                &host.id,
                vec!["~/projects/".into(), "/srv/app".into(), "~/projects".into()],
            )
            .unwrap();
        assert_eq!(rooted.roots, ["~/projects", "/srv/app"]);
        // Windows hosts: either separator, stored `/`-separated and deduplicated.
        let windows = catalog
            .set_host_roots(
                &host.id,
                vec!["C:\\work\\".into(), "c:/work".into(), "D:".into()],
            )
            .unwrap();
        assert_eq!(windows.roots, ["C:/work", "D:/"]);
        assert!(
            catalog
                .set_host_roots(&host.id, vec!["C:work".into()])
                .is_err()
        );
        catalog
            .set_host_roots(&host.id, vec!["~/projects".into(), "/srv/app".into()])
            .unwrap();
        let remote = catalog
            .location_on(&host.id, Path::new("/srv/app"))
            .unwrap();
        assert_ne!(
            remote.id,
            catalog.location(Path::new("/srv/app")).unwrap().id
        );
        let project = catalog.project(None, "Spans hosts", None).unwrap();
        catalog.attach_location(&project.id, &remote.id).unwrap();
        let local = catalog.location(Path::new("/srv/app")).unwrap();
        catalog
            .set_default_location(&project.id, &host.id, Some(&remote.id))
            .unwrap();
        catalog
            .set_default_location(&project.id, "local", Some(&local.id))
            .unwrap();
        catalog.remove_host(&host.id).unwrap();
        // Only the removed host's project directory is cleared.
        assert!(
            catalog
                .default_location(Some(&project.id), &host.id)
                .is_none()
        );
        assert!(
            catalog
                .default_location(Some(&project.id), "local")
                .is_some()
        );
        assert!(catalog.remove_host(&host.id).is_err());
        assert!(catalog.data.locations.iter().all(|l| l.host_id != host.id));
        assert_eq!(catalog.data.projects[0].location_ids, [local.id.as_str()]);
        assert_eq!(catalog.data.hosts.len(), 1);
        std::fs::remove_file(path).unwrap();
    }
}

fn valid_slug(s: &str) -> bool {
    (2..=20).contains(&s.len())
        && s.as_bytes()[0].is_ascii_uppercase()
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}
fn unique_slug(data: &CatalogData, name: &str) -> String {
    let mut base: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .take(12)
        .collect();
    if base.is_empty() || !base.as_bytes()[0].is_ascii_uppercase() {
        base.insert(0, 'P');
    }
    if base.len() < 2 {
        base.push('X');
    }
    let mut slug = base.clone();
    let mut n = 2u64;
    while data.projects.iter().any(|p| p.slug == slug) {
        slug = format!("{base}{n}");
        n += 1;
    }
    slug
}
fn migrate_slugs(data: &mut CatalogData) -> io::Result<()> {
    let mut seen = std::collections::HashSet::new();
    for p in &data.projects {
        if !seen.insert(p.id.clone()) || (!p.slug.is_empty() && !valid_slug(&p.slug)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid project metadata",
            ));
        }
    }
    let mut slugs = std::collections::HashSet::new();
    for p in &data.projects {
        if !p.slug.is_empty() && !slugs.insert(p.slug.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Duplicate project slug",
            ));
        }
    }
    let mut missing: Vec<_> = data
        .projects
        .iter()
        .filter(|p| p.slug.is_empty())
        .map(|p| p.id.clone())
        .collect();
    missing.sort();
    for id in missing {
        let index = data.projects.iter().position(|p| p.id == id).unwrap();
        data.projects[index].slug = unique_slug(data, &data.projects[index].name);
    }
    Ok(())
}

#[cfg(test)]
mod ticket_slug_tests {
    use super::*;
    #[test]
    fn tickets_opt_in_defaults_migrates_and_saves_atomically() {
        let path = std::env::temp_dir().join(format!("opt-in-{}.json", Uuid::new_v4()));
        let mut c = Catalog::open(path.clone()).unwrap();
        let p = c.project(None, "Default", None).unwrap();
        assert!(!p.tasks_enabled);
        let mut legacy = serde_json::to_value(&c.data).unwrap();
        legacy["projects"][0]
            .as_object_mut()
            .unwrap()
            .remove("tasksEnabled");
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        c = Catalog::open(path.clone()).unwrap();
        assert!(!c.data.projects[0].tasks_enabled);
        let enabled = c
            .project_with_options(Some(&p.id), "Enabled", None, Some("ON"), Some(true))
            .unwrap();
        assert!(enabled.tasks_enabled);
        c = Catalog::open(path.clone()).unwrap();
        assert!(c.data.projects[0].tasks_enabled);
        assert!(
            c.project(Some(&p.id), "Renamed", None)
                .unwrap()
                .tasks_enabled
        );
        let before = serde_json::to_value(&c.data).unwrap();
        assert!(
            c.project_with_options(Some(&p.id), "Invalid", None, Some("bad"), Some(false))
                .is_err()
        );
        assert_eq!(serde_json::to_value(&c.data).unwrap(), before);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            c.project_with_options(Some(&p.id), "Unsaved", None, Some("OFF"), Some(false))
                .is_err()
        );
        assert_eq!(serde_json::to_value(&c.data).unwrap(), before);
        std::fs::remove_dir(&path).unwrap();
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }
    #[test]
    fn legacy_slugs_are_deterministic_unique_and_stable() {
        let path = std::env::temp_dir().join(format!("slugs-{}.json", Uuid::new_v4()));
        let mut c = Catalog::open(path.clone()).unwrap();
        let a = c.project(None, "hello world", None).unwrap();
        let b = c.project(None, "hello-world", None).unwrap();
        assert_ne!(a.slug, b.slug);
        assert_eq!(
            c.project(Some(&a.id), "renamed", None).unwrap().slug,
            a.slug
        );
        assert!(
            c.project_with_slug(Some(&a.id), "renamed", None, Some(&b.slug))
                .is_err()
        );
        assert!(
            c.project_with_slug(Some(&a.id), "renamed", None, Some("bad-slug"))
                .is_err()
        );
        let mut v = serde_json::to_value(&c.data).unwrap();
        for p in v["projects"].as_array_mut().unwrap() {
            p.as_object_mut().unwrap().remove("slug");
        }
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        let first = Catalog::open(path.clone()).unwrap();
        v["projects"].as_array_mut().unwrap().reverse();
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        let second = Catalog::open(path.clone()).unwrap();
        for p in &first.data.projects {
            assert_eq!(
                p.slug,
                second
                    .data
                    .projects
                    .iter()
                    .find(|q| q.id == p.id)
                    .unwrap()
                    .slug
            );
        }
        std::fs::remove_file(path).unwrap();
    }
}
