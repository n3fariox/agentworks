//! The same bounded regex policy drives gateway enforcement and Settings previews.
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Permission {
    #[default]
    Prompt,
    Allow,
    Deny,
}
impl Permission {
    pub fn label(self) -> &'static str {
        match self {
            Self::Prompt => "Prompt",
            Self::Allow => "Always allow",
            Self::Deny => "Deny",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Rule {
    pub pattern: String,
    pub permission: Permission,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub permission: Permission,
    pub rule_index: Option<usize>,
}
pub struct Policy(Vec<(Regex, Permission)>);
impl Policy {
    pub fn compile(rules: &[Rule]) -> Result<Self, String> {
        if rules.len() > 64 {
            return Err("At most 64 permission rules are supported per MCP server".into());
        }
        let mut compiled = Vec::with_capacity(rules.len());
        for (index, rule) in rules.iter().enumerate() {
            if rule.pattern.is_empty() || rule.pattern.len() > 512 {
                return Err(format!(
                    "Permission rule {} needs a regex of 1–512 bytes",
                    index + 1
                ));
            }
            let regex = RegexBuilder::new(&rule.pattern)
                .size_limit(256 * 1024)
                .nest_limit(64)
                .build()
                .map_err(|e| {
                    format!(
                        "Permission rule {} has an invalid or overly complex regex: {e}",
                        index + 1
                    )
                })?;
            compiled.push((regex, rule.permission));
        }
        Ok(Self(compiled))
    }
    /// The first matching rule wins. Unmatched routes always ask permission.
    pub fn decide(&self, route: &str) -> Decision {
        for (index, (regex, permission)) in self.0.iter().enumerate() {
            if regex.is_match(route) {
                return Decision {
                    permission: *permission,
                    rule_index: Some(index),
                };
            }
        }
        Decision {
            permission: Permission::Prompt,
            rule_index: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rule(pattern: &str, permission: Permission) -> Rule {
        Rule {
            pattern: pattern.into(),
            permission,
        }
    }
    #[test]
    fn defaults_to_prompt_and_first_matching_rule_wins() {
        let rules = [
            rule("^github/delete_", Permission::Deny),
            rule("^github/(read_|list_)", Permission::Allow),
            rule("^github/", Permission::Prompt),
            rule(".*", Permission::Allow),
        ];
        let policy = Policy::compile(&rules).unwrap();
        assert_eq!(
            policy.decide("github/delete_repo"),
            Decision {
                permission: Permission::Deny,
                rule_index: Some(0)
            }
        );
        assert_eq!(
            policy.decide("github/read_repo").permission,
            Permission::Allow
        );
        assert_eq!(
            policy.decide("github/create_issue").permission,
            Permission::Prompt
        );
        assert_eq!(policy.decide("other/read_repo").rule_index, Some(3));
        assert_eq!(
            Policy::compile(&rules[..3])
                .unwrap()
                .decide("other/read_repo"),
            Decision {
                permission: Permission::Prompt,
                rule_index: None
            }
        );
        assert_eq!(
            Policy::compile(&[])
                .unwrap()
                .decide("github/read_repo")
                .permission,
            Permission::Prompt
        );
    }
    #[test]
    fn rejects_invalid_empty_excessive_and_explosive_patterns() {
        for pattern in ["", "[", "(?=unsupported)", "a{1000000000}"] {
            assert!(
                Policy::compile(&[rule(pattern, Permission::Allow)]).is_err(),
                "{pattern}"
            );
        }
        assert!(Policy::compile(&vec![rule("a", Permission::Deny); 65]).is_err());
        assert!(Policy::compile(&[rule(&"x".repeat(513), Permission::Allow)]).is_err());
    }
    #[test]
    fn anchors_and_case_flags_are_consistent() {
        let policy = Policy::compile(&[rule("(?i)^docs/read$", Permission::Allow)]).unwrap();
        assert_eq!(policy.decide("DOCS/READ").permission, Permission::Allow);
        assert_eq!(
            policy.decide("docs/read_more").permission,
            Permission::Prompt
        );
        assert_eq!(
            policy.decide("other/docs/read").permission,
            Permission::Prompt
        );
    }
}
