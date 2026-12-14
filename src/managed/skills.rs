use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Action, pi_lookup, receive, send, verified_channel};
use crate::{Agent, Session, plain};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub project: bool,
    pub path: String,
    #[serde(skip)]
    pub native_name: String,
}

fn skill(raw: &Value, name: &str, source: &Value) -> Option<Skill> {
    let path = source["path"].as_str()?;
    if name.is_empty()
        || name.contains(char::is_whitespace)
        || name.contains(char::is_control)
        || !Path::new(path).is_absolute()
        || !path.contains("/.agents/skills/")
    {
        return None;
    }
    let project = match source["scope"].as_str()? {
        "project" | "repo" => true,
        "user" => false,
        _ => return None,
    };
    Some(Skill {
        name: name.into(),
        native_name: raw["name"].as_str().unwrap_or(name).into(),
        description: plain(raw["description"].as_str().unwrap_or("")),
        project,
        path: path.into(),
    })
}

pub(super) fn ranked(mut skills: Vec<Skill>) -> Vec<Skill> {
    skills.sort_by(|a, b| a.name.cmp(&b.name).then(b.project.cmp(&a.project)));
    skills.dedup_by(|a, b| a.name == b.name);
    skills
}

pub(super) fn pi(response: &Value) -> Result<Vec<Skill>> {
    ensure!(response["success"] == true, "Pi skill lookup failed");
    let commands = response["data"]["commands"]
        .as_array()
        .context("Missing Pi commands")?;
    Ok(ranked(
        commands
            .iter()
            .filter(|c| c["source"] == "skill")
            .filter_map(|c| {
                skill(
                    c,
                    c["name"].as_str()?.strip_prefix("skill:")?,
                    &c["sourceInfo"],
                )
            })
            .collect(),
    ))
}

pub(super) fn codex(response: &Value, cwd: &str) -> Result<Vec<Skill>> {
    let group = response["data"]
        .as_array()
        .and_then(|groups| groups.iter().find(|g| g["cwd"] == cwd))
        .context("Missing Codex project")?;
    let skills = group["skills"].as_array().context("Missing Codex skills")?;
    Ok(ranked(
        skills
            .iter()
            .filter(|s| s["enabled"] == true)
            .filter_map(|s| skill(s, s["name"].as_str()?, s))
            .collect(),
    ))
}

pub fn skills(
    agent: Agent,
    target: Option<&Session>,
    cwd: &str,
    approval: Option<&super::ClaudeWorkspace>,
) -> Result<Vec<Skill>> {
    if let Some(target) = target {
        let mut stream = verified_channel(target)?;
        send(stream.get_mut(), &Action::Skills)?;
        return receive(&mut stream);
    }
    match agent {
        Agent::Pi => pi(&pi_lookup(cwd, "get_commands")?),
        Agent::Codex => super::codex::skills(cwd),
        Agent::Claude => super::claude::skills(cwd, approval),
        Agent::Antigravity => super::antigravity::skills(Path::new(cwd)),
    }
}

pub(super) fn resolve(available: Result<Vec<Skill>>, text: &str, path: &str) -> Option<Skill> {
    let name = invocation(text)?;
    available
        .ok()?
        .into_iter()
        .find(|s| s.path == path && s.name == name)
}

pub(super) fn slash(available: Result<Vec<Skill>>, text: &str, path: &str) -> Option<String> {
    let skill = resolve(available, text, path)?;
    Some(format!(
        "/{}{}",
        skill.native_name,
        &text[1 + skill.name.len()..]
    ))
}

pub fn invocation(text: &str) -> Option<&str> {
    let name = text.strip_prefix('$')?.split_whitespace().next()?;
    text[1..].starts_with(name).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selected_project_only_and_enabled_project_skill_wins() -> Result<()> {
        let response = json!({"data":[{"cwd":"/elsewhere","skills":[]},{"cwd":"/work","skills":[
            {"enabled":true,"name":"check","scope":"user","path":"/home/u/.agents/skills/check/SKILL.md"},
            {"enabled":true,"name":"check","scope":"repo","path":"/work/.agents/skills/check/SKILL.md"},
            {"enabled":false,"name":"noop","scope":"repo","path":"/work/.agents/skills/noop/SKILL.md"}
        ]}]});
        let skills = codex(&response, "/work")?;
        assert_eq!(skills.len(), 1);
        assert!(skills[0].project);
        assert_eq!(invocation("$check run"), Some("check"));
        assert_eq!(invocation("echo $check"), None);
        assert_eq!(invocation("$ check"), None);
        Ok(())
    }
}
