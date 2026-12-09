//! Hermes Agent homes: status read through Hermes's own CLI, and sign-in for the
//! managed home. Agentworks never reads Hermes's credential store directly.
use crate::provider::{cli_provider, hermes_path, managed_hermes_home};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn program() -> PathBuf {
    hermes_path().unwrap_or_else(|| "hermes".into())
}

/// `hermes <args>` against `home` (or the caller's own home when `None`).
fn hermes(home: Option<&Path>, args: &[&str]) -> Command {
    let mut command = Command::new(program());
    command.args(args).stdin(Stdio::null());
    if let Some(home) = home {
        command.env("HERMES_HOME", home);
    }
    command
}

fn output(home: Option<&Path>, args: &[&str]) -> Option<String> {
    let output = hermes(home, args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// A config value: `Ok(None)` when unset (Hermes then uses its default),
/// `Err` when Hermes could not be asked.
fn config_get(home: Option<&Path>, key: &str) -> Result<Option<String>, ()> {
    let output = hermes(home, &["config", "get", key])
        .output()
        .map_err(|_| ())?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() {
        Ok(Some(stdout))
    } else if stdout.starts_with("Config key not set") {
        Ok(None)
    } else {
        Err(())
    }
}

/// Providers with stored credentials, from `hermes auth list` lines such as
/// `openai-codex (1 credentials):`.
fn credentials(list: &str) -> Vec<Value> {
    list.lines()
        .filter(|line| !line.starts_with(char::is_whitespace))
        .filter_map(|line| {
            let (provider, rest) = line.split_once(" (")?;
            let count: u64 = rest.split_whitespace().next()?.parse().ok()?;
            (!provider.is_empty() && !provider.contains(char::is_whitespace))
                .then(|| json!({"provider": provider, "count": count}))
        })
        .collect()
}

/// What Settings shows for `hermes` or `hermes-managed`. Never creates the
/// managed home: Hermes provisions a new home with a large background install.
pub fn status(provider: &str) -> Value {
    if cli_provider(provider) != "hermes" {
        return json!({"error": "Not a Hermes harness"});
    }
    if hermes_path().is_none() {
        return json!({"installed": false});
    }
    let managed = provider == "hermes-managed";
    let home = managed.then(managed_hermes_home);
    if let Some(home) = &home
        && !home.join("config.yaml").is_file()
    {
        return json!({"installed": true, "home": home, "exists": false, "credentials": []});
    }
    let home = home.as_deref();
    let (config, (borrowing, (model, list))) = std::thread::scope(|scope| {
        let config = scope.spawn(|| output(home, &["config", "path"]));
        let borrowing = scope.spawn(|| config_get(home, "auth.adopt_external_logins"));
        let model = scope.spawn(|| config_get(home, "model.provider"));
        let list = output(home, &["auth", "list"]);
        (
            config.join().ok().flatten(),
            (
                borrowing.join().unwrap_or(Err(())),
                (model.join().unwrap_or(Err(())), list),
            ),
        )
    });
    let config = config.map(PathBuf::from);
    json!({
        "installed": true,
        "exists": true,
        "home": config.as_deref().and_then(Path::parent),
        // Hermes borrows the Claude and Codex CLI logins unless this is false;
        // unset means its default, true. Null when Hermes could not be asked.
        "adoptExternalLogins": borrowing.ok().map(|v| v.is_none_or(|v| !v.eq_ignore_ascii_case("false"))),
        "modelProvider": model.ok().flatten().filter(|m| !m.is_empty()),
        "credentials": list.as_deref().map(credentials).unwrap_or_default(),
    })
}

/// A Hermes provider ID safe to pass as one argument.
pub fn valid_provider_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `hermes auth add <provider> --no-browser` in the managed home, prepared first.
/// Device-code providers print a URL and code; API-key providers prompt in the
/// terminal.
pub fn login_terminal(
    provider: &str,
    hermes_provider: &str,
) -> Result<crate::terminal::Handle, String> {
    if provider != "hermes-managed" {
        return Err("Only the managed Hermes home signs in from Agentworks".into());
    }
    if !valid_provider_id(hermes_provider) {
        return Err("Unknown Hermes provider".into());
    }
    if hermes_path().is_none() {
        return Err("Hermes is not installed on this server".into());
    }
    crate::provider::prepare("hermes-managed").map_err(|e| e.to_string())?;
    let home = managed_hermes_home();
    let command = hermes(
        Some(&home),
        &["auth", "add", hermes_provider, "--no-browser"],
    );
    crate::terminal::spawn_command(home, command).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_come_from_auth_list_headings() {
        let list = "openai-codex (1 credentials):\n  #1  openai-codex-oauth-1 oauth   id=48dd7e priority=0 device_code ←\n\nnous (2 credentials):\n  #1 x\n\nExternal CLI logins (Codex CLI, Claude Code) are not adopted: auth.adopt_external_logins is false.";
        assert_eq!(
            credentials(list),
            vec![
                json!({"provider":"openai-codex","count":1}),
                json!({"provider":"nous","count":2})
            ]
        );
        assert!(credentials("").is_empty());
    }

    #[test]
    fn provider_ids_cannot_become_options_or_paths() {
        for ok in ["openai-codex", "nous", "anthropic", "xai-oauth", "302ai"] {
            assert!(valid_provider_id(ok), "{ok}");
        }
        for bad in [
            "",
            "--help",
            "-x",
            "a b",
            "../x",
            "Anthropic",
            &"a".repeat(65),
        ] {
            assert!(!valid_provider_id(bad), "{bad}");
        }
    }

    #[test]
    fn sign_in_is_managed_only() {
        assert!(login_terminal("hermes", "openai-codex").is_err());
        assert!(login_terminal("hermes-managed", "--help").is_err());
    }
}
