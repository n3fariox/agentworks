//! Secret names and values, and how a secret is granted to a session.
use serde::{Deserialize, Serialize};

pub const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_DESCRIPTION: usize = 200;
/// Variables Agentworks or the harnesses set themselves; a secret must never replace them.
const RESERVED: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDECODE",
    "CLAUDE_CONFIG_DIR",
    "CODEX_API_KEY",
    "CODEX_HOME",
    "CODEX_PATH",
    "DEFAULT_AUTH_REQUEST",
    "DYLD_INSERT_LIBRARIES",
    "HOME",
    "LD_LIBRARY_PATH",
    "LD_PRELOAD",
    "NO_BROWSER",
    "OPENAI_API_KEY",
    "OPENAI_BASE_PATH",
    "OPENAI_BASE_URL",
    "OPENAI_CUSTOM_HEADERS",
    "OPENAI_HOST",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT",
    "PATH",
    "PWD",
    "SHELL",
    "TERM",
    "USER",
];
const RESERVED_PREFIXES: &[&str] = &["AGENTWORKS_", "CLAUDE_CODE_", "GOOSE_", "XDG_"];

/// Secret names are environment variable names that Agentworks does not manage.
pub fn validate_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = name.len() <= 128
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !valid {
        return Err(
            "Use an environment variable name: A–Z, 0–9 and _, not starting with a digit".into(),
        );
    }
    if RESERVED.contains(&name) || RESERVED_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return Err(format!(
            "{name} is set by Agentworks or a harness and cannot be a secret"
        ));
    }
    Ok(())
}
pub fn validate_value(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("Enter a value".into());
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err("Values are limited to 64 KiB".into());
    }
    if value.contains('\0') {
        return Err("Values cannot contain NUL characters".into());
    }
    Ok(())
}
/// The trimmed description.
pub fn validate_description(description: &str) -> Result<String, String> {
    let description = description.trim();
    if description.chars().count() > MAX_DESCRIPTION {
        return Err("Descriptions are limited to 200 characters".into());
    }
    Ok(description.to_owned())
}

/// How an assigned secret reaches the session.
#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub enum Delivery {
    /// Harness environment variable, also usable by the tool.
    Environment,
    #[default]
    Tool,
}
/// Whether the session may pass the secret to sessions it creates.
#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub enum Delegation {
    #[default]
    Restricted,
    Passable,
}
/// Whether each tool use asks the human first.
#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub enum Approval {
    #[default]
    None,
    EachUse,
}

macro_rules! names {
    ($type:ident { $($variant:ident => $name:literal),+ }) => {
        impl $type {
            /// The stored and serialized name.
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }
            pub fn parse(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}
names!(Delivery { Environment => "environment", Tool => "tool" });
names!(Delegation { Restricted => "restricted", Passable => "passable" });
names!(Approval { None => "none", EachUse => "eachUse" });

/// One secret granted to one session. `origin` is `human` or the delegating session's ID.
#[derive(Clone, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Assignment {
    pub secret_id: String,
    pub name: String,
    pub delivery: Delivery,
    pub delegation: Delegation,
    pub approval: Approval,
    pub origin: String,
}
impl Assignment {
    /// A one-line summary for the transcript and the audit log, e.g. `NAME (tool, passable)`.
    pub fn describe(&self) -> String {
        let mut parts = vec![if self.delivery == Delivery::Environment {
            "environment"
        } else {
            "tool"
        }];
        if self.delegation == Delegation::Passable {
            parts.push("passable");
        }
        if self.approval == Approval::EachUse {
            parts.push("ask each use");
        }
        format!("{} ({})", self.name, parts.join(", "))
    }
    /// How the agent uses it; `in_environment` is whether the running harness has it.
    pub fn usage(&self, in_environment: bool) -> String {
        let tool = format!(
            "Use run_with_secrets with {{{{secret:{}}}}} in argv, env, stdin or files.",
            self.name
        );
        let mut usage = match self.delivery {
            Delivery::Environment if in_environment => format!(
                "Available as ${} in commands you run. run_with_secrets also works.",
                self.name
            ),
            Delivery::Environment => format!(
                "Assigned as ${} but not in your environment until the harness restarts. {tool}",
                self.name
            ),
            Delivery::Tool => tool,
        };
        if self.approval == Approval::EachUse {
            usage.push_str(" The user is asked before each run_with_secrets call.");
        }
        if self.delegation == Delegation::Passable {
            usage.push_str(
                " Passable: you may give it to sessions you start (start_session secrets) or, with shareSecrets, share it with others (share_secrets).",
            );
        }
        usage
    }
}

/// A secret one session asks to pass to another. Unset fields take the safest choice:
/// tool delivery, the giver's approval, and not passable further.
#[derive(Clone, Deserialize, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Delegate {
    pub name: String,
    #[serde(default)]
    pub delivery: Option<Delivery>,
    #[serde(default)]
    pub delegation: Option<Delegation>,
    #[serde(default)]
    pub approval: Option<Approval>,
}
/// The policy a delegated copy gets from `giver`, never looser than the giver's own:
/// the giver must hold it as passable, environment delivery only if the giver has it,
/// and "ask each use" cannot be turned off.
pub fn delegate(
    giver: &Assignment,
    request: &Delegate,
) -> Result<(Delivery, Delegation, Approval), String> {
    let name = &giver.name;
    if giver.delegation != Delegation::Passable {
        return Err(format!(
            "{name} is restricted to this session; only the user can make it passable"
        ));
    }
    let delivery = request.delivery.unwrap_or(Delivery::Tool);
    if delivery == Delivery::Environment && giver.delivery != Delivery::Environment {
        return Err(format!(
            "{name} can only be passed on for tool use, as this session has it"
        ));
    }
    let approval = request.approval.unwrap_or(giver.approval);
    if giver.approval == Approval::EachUse && approval != Approval::EachUse {
        return Err(format!("{name} must keep asking the user before each use"));
    }
    Ok((
        delivery,
        request.delegation.unwrap_or(Delegation::Restricted),
        approval,
    ))
}
/// Whether a delegated copy is still covered by what its giver holds now. A copy whose
/// giver lost the secret, made it restricted, or narrowed it below the copy is revoked.
pub fn covered(giver: Option<&Assignment>, copy: &Assignment) -> bool {
    giver.is_some_and(|giver| {
        giver.delegation == Delegation::Passable
            && (copy.delivery == Delivery::Tool || giver.delivery == Delivery::Environment)
            && (giver.approval == Approval::None || copy.approval == Approval::EachUse)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_environment_rules_and_avoid_managed_variables() {
        for name in ["GITHUB_TOKEN", "_X", "NPM_TOKEN_2"] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
        for name in [
            "",
            "github_token",
            "2FA",
            "A-B",
            "PATH",
            "OPENAI_API_KEY",
            "GOOSE_MODEL",
            "AGENTWORKS_PORT",
            "CLAUDE_CODE_X",
            "XDG_CONFIG_HOME",
        ] {
            assert!(validate_name(name).is_err(), "{name}");
        }
        assert!(validate_value("").is_err());
        assert!(validate_value("a\0b").is_err());
        assert!(validate_value(&"x".repeat(MAX_VALUE_BYTES + 1)).is_err());
        assert!(validate_value("ok").is_ok());
    }

    fn held(delivery: Delivery, delegation: Delegation, approval: Approval) -> Assignment {
        Assignment {
            secret_id: "s".into(),
            name: "TOKEN".into(),
            delivery,
            delegation,
            approval,
            origin: "human".into(),
        }
    }
    fn ask(
        delivery: Option<Delivery>,
        delegation: Option<Delegation>,
        approval: Option<Approval>,
    ) -> Delegate {
        Delegate {
            name: "TOKEN".into(),
            delivery,
            delegation,
            approval,
        }
    }

    #[test]
    fn delegated_copies_are_never_looser_than_the_giver() {
        use Approval::EachUse;
        use Delegation::*;
        use Delivery::*;
        // Restricted secrets stay with the session.
        assert!(
            delegate(
                &held(Environment, Restricted, Approval::None),
                &ask(None, None, None)
            )
            .is_err()
        );
        // Defaults: tool delivery, the giver's approval, not passable further.
        let env = held(Environment, Passable, Approval::None);
        assert_eq!(
            delegate(&env, &ask(None, None, None)).unwrap(),
            (Tool, Restricted, Approval::None)
        );
        assert_eq!(
            delegate(&env, &ask(Some(Environment), Some(Passable), Some(EachUse))).unwrap(),
            (Environment, Passable, EachUse)
        );
        // Environment only from environment; asking cannot be switched off.
        let tool_ask = held(Tool, Passable, EachUse);
        assert!(delegate(&tool_ask, &ask(Some(Environment), None, None)).is_err());
        assert!(delegate(&tool_ask, &ask(None, None, Some(Approval::None))).is_err());
        assert_eq!(
            delegate(&tool_ask, &ask(None, None, None)).unwrap(),
            (Tool, Restricted, EachUse)
        );

        // A copy stays only while the giver still covers it.
        let copy = held(Environment, Restricted, Approval::None);
        assert!(covered(Some(&env), &copy));
        assert!(!covered(None, &copy), "the giver lost it");
        assert!(!covered(
            Some(&held(Environment, Restricted, Approval::None)),
            &copy
        ));
        assert!(
            !covered(Some(&held(Tool, Passable, Approval::None)), &copy),
            "narrowed to tool"
        );
        assert!(!covered(Some(&held(Environment, Passable, EachUse)), &copy));
        assert!(covered(
            Some(&held(Tool, Passable, EachUse)),
            &held(Tool, Restricted, EachUse)
        ));
    }

    #[test]
    fn policy_names_match_their_serialized_form() {
        for d in [Delivery::Environment, Delivery::Tool] {
            assert_eq!(serde_json::to_value(d).unwrap(), d.as_str());
            assert_eq!(Delivery::parse(d.as_str()), Some(d));
        }
        for d in [Delegation::Restricted, Delegation::Passable] {
            assert_eq!(serde_json::to_value(d).unwrap(), d.as_str());
            assert_eq!(Delegation::parse(d.as_str()), Some(d));
        }
        for a in [Approval::None, Approval::EachUse] {
            assert_eq!(serde_json::to_value(a).unwrap(), a.as_str());
            assert_eq!(Approval::parse(a.as_str()), Some(a));
        }
        assert_eq!(Delivery::parse("other"), None);
    }
}
