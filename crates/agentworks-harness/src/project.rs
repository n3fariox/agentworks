//! What the working directory tells the agent: instruction files
//! (`AGENTS.md`, or `CLAUDE.md` where a directory has no `AGENTS.md`) and
//! skills in the Agent Skills format. Both are read once, when a session
//! opens, so the system prompt stays the same and the provider's prompt
//! cache keeps it.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

pub const SKILL_FILE: &str = "SKILL.md";
const MAX_INSTRUCTIONS: usize = 64 * 1024;
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Its `SKILL.md`.
    pub path: PathBuf,
}

/// Instruction files and skills, as found when the session opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Project {
    /// Each file and its text, the user's first, then from the project's
    /// root down to the working directory.
    pub instructions: Vec<(PathBuf, String)>,
    pub skills: Vec<Skill>,
    /// Files that were skipped, and why.
    pub problems: Vec<String>,
}

/// Where to look besides the working directory.
#[derive(Clone, Debug, Default)]
pub struct Homes {
    /// The harness's own home: `AGENTS.md` and `skills/`.
    pub harness: Option<PathBuf>,
    /// The user's home: `.agents/skills` and `.claude/skills`.
    pub user: Option<PathBuf>,
}

impl Homes {
    pub fn from_env(harness: Option<PathBuf>) -> Self {
        let user = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        Self { harness, user }
    }
}

/// The nearest directory at or above `cwd` holding `.git`, else `cwd`.
pub fn root(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(cwd)
        .to_owned()
}

/// The directories from the project's root down to `cwd`.
fn places(cwd: &Path) -> Vec<PathBuf> {
    let root = root(cwd);
    let mut places: Vec<PathBuf> = cwd
        .ancestors()
        .take_while(|dir| dir.starts_with(&root))
        .map(Path::to_owned)
        .collect();
    places.reverse();
    places
}

impl Project {
    pub fn load(cwd: &Path, homes: &Homes) -> Self {
        let mut project = Project::default();
        let user_file = homes.harness.as_ref().map(|home| home.join("AGENTS.md"));
        for file in user_file
            .into_iter()
            .chain(places(cwd).iter().filter_map(|dir| {
                ["AGENTS.md", "CLAUDE.md"]
                    .iter()
                    .map(|name| dir.join(name))
                    .find(|path| path.is_file())
            }))
        {
            match std::fs::read_to_string(&file) {
                Ok(text) if text.trim().is_empty() => {}
                Ok(mut text) => {
                    if text.len() > MAX_INSTRUCTIONS {
                        let mut cut = MAX_INSTRUCTIONS;
                        while !text.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        text.truncate(cut);
                        project.problems.push(format!(
                            "{} is longer than 64 KiB; its end was left out.",
                            file.display()
                        ));
                    }
                    project.instructions.push((file, text));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => project
                    .problems
                    .push(format!("{} could not be read: {error}", file.display())),
            }
        }
        let mut roots: Vec<PathBuf> = places(cwd)
            .iter()
            .rev()
            .flat_map(|dir| [dir.join(".agents/skills"), dir.join(".claude/skills")])
            .collect();
        if let Some(home) = &homes.harness {
            roots.push(home.join("skills"));
        }
        if let Some(user) = &homes.user {
            roots.extend([user.join(".agents/skills"), user.join(".claude/skills")]);
        }
        let mut seen = HashSet::new();
        for root in roots {
            let Ok(entries) = std::fs::read_dir(&root) else {
                continue;
            };
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            dirs.sort();
            for dir in dirs {
                let file = dir.join(SKILL_FILE);
                if !file.is_file() {
                    continue;
                }
                match read_skill(&file) {
                    // The nearest skill of a name wins.
                    Ok(skill) if seen.insert(skill.name.clone()) => project.skills.push(skill),
                    Ok(_) => {}
                    Err(why) => project
                        .problems
                        .push(format!("Skill {} was skipped: {why}.", file.display())),
                }
            }
        }
        project.skills.sort_by(|a, b| a.name.cmp(&b.name));
        project
    }

    /// The part of the system prompt this project adds.
    pub fn prompt_section(&self) -> String {
        let mut out = String::new();
        if !self.instructions.is_empty() {
            out.push_str(
                "\n\n# Project instructions\n\nThese files from the user and the project apply to \
                 your work; nearer directories' files take precedence.",
            );
            for (path, text) in &self.instructions {
                out.push_str(&format!(
                    "\n\n<instructions path=\"{}\">\n{}\n</instructions>",
                    path.display(),
                    text.trim_end()
                ));
            }
        }
        if !self.skills.is_empty() {
            out.push_str(
                "\n\n# Skills\n\nSkills are instructions for particular kinds of task. When a task \
                 matches a skill's description, read its SKILL.md with the shell first and follow \
                 it; files it names are relative to its directory.\n",
            );
            for skill in &self.skills {
                out.push_str(&format!(
                    "\n- {}: {} ({})",
                    skill.name,
                    skill.description,
                    skill.path.display()
                ));
            }
        }
        out
    }

    pub fn skill(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name)
    }

    /// A prompt that starts with `/<skill> ` carries that skill's
    /// instructions, read now, and the rest as the request.
    pub fn expand(&self, prompt: &str) -> Result<Option<String>, String> {
        let Some(command) = prompt.strip_prefix('/') else {
            return Ok(None);
        };
        let (name, rest) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        let Some(skill) = self.skill(name) else {
            return Ok(None);
        };
        let text = std::fs::read_to_string(&skill.path)
            .map_err(|error| format!("Skill {name} could not be read: {error}"))?;
        let request = match rest.trim() {
            "" => "Follow this skill.",
            rest => rest,
        };
        Ok(Some(format!(
            "<skill name=\"{name}\" path=\"{}\">\n{}\n</skill>\n\n{request}",
            skill.path.display(),
            body(&text).trim()
        )))
    }
}

/// The frontmatter's `key: value` fields, with folded (`>`) and literal (`|`)
/// values joined, and the body after it.
fn frontmatter(text: &str) -> Option<(Vec<(String, String)>, &str)> {
    let rest = text.strip_prefix("---")?;
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let end = rest.find("\n---")?;
    let (head, body) = (&rest[..end], &rest[end + 4..]);
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in head.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = fields.last_mut() {
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(line.trim());
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let value = if matches!(value, ">" | "|" | ">-" | "|-") {
            ""
        } else {
            value.trim_matches(|c| c == '"' || c == '\'')
        };
        fields.push((key.trim().to_owned(), value.to_owned()));
    }
    Some((fields, body.trim_start_matches(['\r', '\n'])))
}

fn body(text: &str) -> &str {
    frontmatter(text).map_or(text, |(_, body)| body)
}

fn read_skill(path: &Path) -> Result<Skill, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("it could not be read ({e})"))?;
    let (fields, _) = frontmatter(&text).ok_or("it has no frontmatter")?;
    let field = |key: &str| {
        fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    let name = field("name").ok_or("its frontmatter has no name")?;
    let description = field("description").ok_or("its frontmatter has no description")?;
    let valid = name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        return Err(format!(
            "its name `{name}` is not lowercase letters, digits and hyphens"
        ));
    }
    let description: String = description.chars().take(MAX_DESCRIPTION).collect();
    Ok(Skill {
        name,
        description,
        path: path.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn tree(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aw-harness-project-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn instructions_run_from_the_root_down_with_claude_md_as_fallback() {
        let dir = tree("instructions");
        let (repo, sub) = (dir.join("repo"), dir.join("repo/crates/a"));
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(&dir.join("AGENTS.md"), "outside the repo");
        write(&repo.join("CLAUDE.md"), "root claude");
        write(&repo.join("crates/AGENTS.md"), "crates agents");
        write(&repo.join("crates/CLAUDE.md"), "crates claude, shadowed");
        write(&sub.join("AGENTS.md"), "crate a");
        write(&dir.join("home/AGENTS.md"), "user wide");
        let homes = Homes {
            harness: Some(dir.join("home")),
            user: None,
        };
        let project = Project::load(&sub, &homes);
        let texts: Vec<&str> = project
            .instructions
            .iter()
            .map(|(_, t)| t.as_str())
            .collect();
        assert_eq!(
            texts,
            ["user wide", "root claude", "crates agents", "crate a"]
        );
        let section = project.prompt_section();
        assert!(section.contains("# Project instructions"));
        assert!(section.find("user wide").unwrap() < section.find("crate a").unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skills_are_found_nearest_first_and_expand_as_commands() {
        let dir = tree("skills");
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(
            &repo.join(".claude/skills/release/SKILL.md"),
            "---\nname: release\ndescription: >\n  Cut a release.\n  Use when asked to ship.\n---\nRun `make release`.\n",
        );
        write(
            &dir.join("user/.agents/skills/release/SKILL.md"),
            "---\nname: release\ndescription: The user's, shadowed.\n---\nNo.\n",
        );
        write(
            &dir.join("user/.agents/skills/review/SKILL.md"),
            "---\nname: review\ndescription: \"Review a diff.\"\n---\nBe thorough.\n",
        );
        write(
            &repo.join(".agents/skills/Bad Name/SKILL.md"),
            "---\nname: Bad Name\ndescription: x\n---\n",
        );
        write(
            &repo.join(".agents/skills/plain/SKILL.md"),
            "no frontmatter",
        );
        let homes = Homes {
            harness: None,
            user: Some(dir.join("user")),
        };
        let project = Project::load(&repo, &homes);
        let names: Vec<(&str, &str)> = project
            .skills
            .iter()
            .map(|s| (s.name.as_str(), s.description.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("release", "Cut a release. Use when asked to ship."),
                ("review", "Review a diff.")
            ]
        );
        assert_eq!(project.problems.len(), 2);
        assert!(
            project
                .prompt_section()
                .contains("- release: Cut a release.")
        );
        let expanded = project.expand("/release v1.2 only").unwrap().unwrap();
        assert!(expanded.contains("Run `make release`."));
        assert!(!expanded.contains("name: release"));
        assert!(expanded.ends_with("v1.2 only"));
        assert!(
            project
                .expand("/review")
                .unwrap()
                .unwrap()
                .ends_with("Follow this skill.")
        );
        assert_eq!(project.expand("/unknown x").unwrap(), None);
        assert_eq!(project.expand("plain text").unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_outside_a_repository_is_its_own_root() {
        let dir = tree("norepo");
        std::fs::create_dir_all(dir.join("a")).unwrap();
        write(&dir.join("AGENTS.md"), "parent");
        write(&dir.join("a/AGENTS.md"), "here");
        let project = Project::load(&dir.join("a"), &Homes::default());
        let texts: Vec<&str> = project
            .instructions
            .iter()
            .map(|(_, t)| t.as_str())
            .collect();
        assert_eq!(texts, ["here"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
