use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::Agent;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Permission {
    Native,
    Default,
    Plan,
    AcceptEdits,
    Auto,
    DontAsk,
    ReadOnly,
    Workspace,
    Bypass,
    Unconfirmed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Permissions {
    pub current: Permission,
    pub choices: Vec<Permission>,
}

impl Permission {
    pub fn choices(agent: Agent) -> &'static [Self] {
        use Permission::*;
        match agent {
            Agent::Pi => &[],
            Agent::Claude => &[Native, Default, Plan, AcceptEdits, Auto, DontAsk, Bypass],
            Agent::Codex => &[Native, ReadOnly, Workspace, Auto, Bypass],
            Agent::Antigravity => &[Native, Default, Plan, AcceptEdits, Auto],
        }
    }

    pub(super) fn accepts(self, actual: Self) -> bool {
        actual != Self::Unconfirmed
            && (self == actual || (self == Self::Native && actual != Self::Bypass))
    }

    pub fn blocks_task_edits(self) -> bool {
        matches!(self, Self::Plan | Self::ReadOnly | Self::Unconfirmed)
    }

    pub fn label(self, agent: Agent) -> &'static str {
        match self {
            Self::Native => "Agent settings",
            Self::Default if agent == Agent::Claude => "Manual",
            Self::Default => "Default",
            Self::Plan => "Plan",
            Self::AcceptEdits => "Accept edits",
            Self::Auto if agent == Agent::Codex => "Auto review",
            Self::Auto => "Auto",
            Self::DontAsk => "Don't ask",
            Self::ReadOnly => "Read-only",
            Self::Workspace => "Workspace write",
            Self::Bypass => "Bypass permissions",
            Self::Unconfirmed => "Permissions unknown",
        }
    }

    pub fn description(self, agent: Agent) -> &'static str {
        match self {
            Self::Native => "Use the agent's configuration",
            Self::Default => "Use normal permission checks",
            Self::Plan => "Plan before implementation",
            Self::AcceptEdits => "Approve workspace edits automatically",
            Self::Auto if agent == Agent::Codex => "Workspace write with automatic review",
            Self::Auto => "Let the agent evaluate requests",
            Self::DontAsk => "Deny actions that would need approval",
            Self::ReadOnly => "Ask before writing",
            Self::Workspace => "Allow workspace writes, ask for more access",
            Self::Bypass if agent == Agent::Codex => "Full access without approvals or sandbox",
            Self::Bypass => "Skip permission checks for this chat",
            Self::Unconfirmed => "Select permissions before sending",
        }
    }

    pub(super) fn receive(agent: Agent) -> Result<Self> {
        let mode = super::receive(&mut std::io::stdin().lock())?;
        ensure!(
            Self::choices(agent).contains(&mode),
            "Unsupported permissions"
        );
        Ok(mode)
    }
}

impl Permissions {
    pub fn draft(agent: Agent, current: Permission) -> Self {
        let mut choices = Permission::choices(agent).to_vec();
        // ACP only advertises Auto after session/new. Never create a chat just to open a picker.
        if agent == Agent::Antigravity && current != Permission::Auto {
            choices.retain(|mode| *mode != Permission::Auto);
        }
        Self { current, choices }
    }

    pub(super) fn live(agent: Agent, current: Permission) -> Self {
        let choices = Permission::choices(agent)
            .iter()
            .copied()
            .filter(|mode| {
                *mode != Permission::Native
                    && !(agent == Agent::Claude && *mode == Permission::Bypass)
            })
            .collect();
        Self { current, choices }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_settings_cannot_grant_bypass_or_hide_an_unverified_launch() {
        assert!(!Permission::Native.accepts(Permission::Bypass));
        assert!(!Permission::Native.accepts(Permission::Unconfirmed));
        assert!(!Permission::ReadOnly.accepts(Permission::Workspace));
        assert!(Permission::Bypass.accepts(Permission::Bypass));
        assert!(Permission::Native.accepts(Permission::Plan));
    }
}
