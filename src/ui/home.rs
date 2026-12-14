use anyhow::Result;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::Stylize,
    text::Line,
};
use rusqlite::{OptionalExtension, params};

use super::draft::Draft;
use crate::{Agent, managed::Model, storage};

pub(super) struct Home {
    pub cwd: String,
    pub agent: Agent,
    pub draft: Draft,
    pub editing: bool,
    pub model: Option<Model>,
}

fn project_key(cwd: &str) -> serde_json::Result<String> {
    serde_json::to_string(&(cwd, crate::managed::profile(Agent::Pi)))
}

fn effort_key(cwd: &str, agent: Agent, model: &Model) -> serde_json::Result<String> {
    serde_json::to_string(&(
        cwd,
        agent.id(),
        crate::managed::profile(agent),
        &model.provider,
        &model.id,
    ))
}

pub(super) fn restore_effort(cwd: &str, agent: Agent, model: &mut Model) -> Result<()> {
    model.effort = storage::state()?
        .query_row(
            "SELECT effort FROM model_efforts WHERE key=?",
            [effort_key(cwd, agent, model)?],
            |r| r.get(0),
        )
        .optional()?;
    Ok(())
}

impl Home {
    pub fn new(cwd: String) -> Result<Self> {
        let db = storage::state()?;
        let project = project_key(&cwd)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS model_efforts (key TEXT PRIMARY KEY, effort TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS pi_defaults (
            project TEXT PRIMARY KEY, provider TEXT NOT NULL, model TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS claude_defaults (
            project TEXT PRIMARY KEY, profile TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS agy_defaults (
            project TEXT PRIMARY KEY, profile TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS codex_defaults (
            project TEXT PRIMARY KEY, profile TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL
        )",
        )?;
        let selected = db
            .query_row(
                "SELECT profile, provider, model, 'claude' FROM claude_defaults WHERE project=?1
                 UNION ALL SELECT profile, provider, model, 'agy' FROM agy_defaults WHERE project=?1
                 UNION ALL SELECT profile, provider, model, 'codex' FROM codex_defaults WHERE project=?1",
                [&project],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        Model {
                            provider: r.get(1)?,
                            id: r.get(2)?, effort: None,
                        },
                        match r.get::<_, String>(3)?.as_str() { "claude"=>Agent::Claude, "agy"=>Agent::Antigravity,_=>Agent::Codex },
                    ))
                },
            )
            .optional()?;
        let (agent, mut model) = if let Some((profile, model, agent)) = selected {
            let current = serde_json::to_string(&crate::managed::profile(agent))?;
            (agent, (current == profile).then_some(model))
        } else {
            let model = db
                .query_row(
                    "SELECT provider, model FROM pi_defaults WHERE project=?",
                    [&project],
                    |r| {
                        Ok(Model {
                            provider: r.get(0)?,
                            id: r.get(1)?,
                            effort: None,
                        })
                    },
                )
                .optional()?;
            (Agent::Pi, model)
        };
        if let Some(model) = &mut model {
            restore_effort(&cwd, agent, model)?;
        }
        let draft = Draft::load(&db, format!("new:pi:{project}"))?;
        crate::project::remember(&db, &cwd)?;
        Ok(Self {
            cwd,
            agent,
            draft,
            model,
            editing: true,
        })
    }

    pub fn choose(&mut self, agent: Agent, model: Model, cwd: Option<&str>) -> Result<()> {
        let db = storage::state()?;
        let project = project_key(cwd.unwrap_or(&self.cwd))?;
        let tx = db.unchecked_transaction()?;
        tx.execute("DELETE FROM agy_defaults WHERE project=?", [&project])?;
        tx.execute("DELETE FROM codex_defaults WHERE project=?", [&project])?;
        tx.execute("DELETE FROM claude_defaults WHERE project=?", [&project])?;
        if agent == Agent::Pi {
            tx.execute(
                "INSERT OR REPLACE INTO pi_defaults(project, provider, model) VALUES (?, ?, ?)",
                params![project, model.provider, model.id],
            )?;
        } else {
            let profile = serde_json::to_string(&crate::managed::profile(agent))?;
            let sql = match agent {
                Agent::Claude => {
                    "INSERT INTO claude_defaults(project, profile, provider, model) VALUES (?, ?, ?, ?)"
                }
                Agent::Codex => {
                    "INSERT INTO codex_defaults(project, profile, provider, model) VALUES (?, ?, ?, ?)"
                }
                Agent::Antigravity => {
                    "INSERT INTO agy_defaults(project, profile, provider, model) VALUES (?, ?, ?, ?)"
                }
                Agent::Pi => unreachable!(),
            };
            tx.execute(sql, params![project, profile, model.provider, model.id])?;
        }
        if let Some(level) = &model.effort {
            tx.execute(
                "INSERT OR REPLACE INTO model_efforts(key, effort) VALUES (?, ?)",
                params![effort_key(cwd.unwrap_or(&self.cwd), agent, &model)?, level],
            )?;
        }
        tx.commit()?;
        if cwd.is_none_or(|path| path == self.cwd) {
            self.agent = agent;
            self.model = Some(model);
        }
        Ok(())
    }

    pub fn save(&mut self) -> Result<()> {
        self.draft.save(&storage::state()?)
    }

    pub fn render(&self, frame: &mut Frame, tabs: Rect, body: Rect) -> &'static str {
        let label = self
            .model
            .as_ref()
            .map(Model::label)
            .unwrap_or_else(|| "Choose model".into());
        frame.render_widget(
            Line::from(vec![
                format!(" {} ", self.agent.label()).bold(),
                " · ".dim(),
                label.cyan(),
            ]),
            tabs,
        );
        let [space, rule, editor] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length((self.draft.text.matches('\n').count() + 1).clamp(2, 8) as u16),
        ])
        .areas(body);
        if self.draft.text.is_empty() && space.height >= 3 {
            frame.render_widget(
                " Write a prompt   / commands   $ skills   @ files".dim(),
                space,
            );
        }
        frame.render_widget("─".repeat(rule.width.into()).dim(), rule);
        if self.editing {
            self.draft.render(frame, editor);
            " Enter send   Ctrl+P choices   Ctrl+N newline   Esc navigate"
        } else {
            frame.render_widget(
                ratatui::widgets::Paragraph::new(self.draft.text.as_str()),
                editor,
            );
            " i compose   / choices   ← chats   q quit"
        }
    }
}
