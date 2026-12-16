use anyhow::{Context, Result, ensure};
use ratatui::{
    Frame,
    crossterm::event::KeyCode,
    layout::Rect,
    style::{Style, Stylize},
    widgets::{List, ListState},
};

use super::{Home, Picker};
use crate::{
    Agent,
    managed::{ClaudeWorkspace, Delegation, Model},
};

#[derive(Clone, Copy)]
enum Field {
    Enabled,
    Launch,
    Access,
    Agent(Agent),
    Files,
    File(usize),
}

pub(super) struct Editor {
    scope: Delegation,
    enabled: bool,
    selected: usize,
}

impl Editor {
    pub fn new(home: &Home) -> Self {
        Self {
            scope: home.delegation.clone().unwrap_or_else(|| Delegation {
                project: home.cwd.clone(),
                ..Delegation::default()
            }),
            enabled: home.delegation.is_some(),
            selected: 0,
        }
    }

    fn fields(&self) -> impl Iterator<Item = Field> {
        [Field::Enabled, Field::Launch, Field::Access]
            .into_iter()
            .chain(Agent::LOCAL.map(Field::Agent))
            .chain([Field::Files])
            .chain((0..self.scope.files.len()).map(Field::File))
    }

    pub fn child_model(&self) -> Option<(Agent, &Model)> {
        match self.fields().nth(self.selected)? {
            Field::Agent(agent) => Some((agent, self.scope.models.get(agent.id())?)),
            _ => None,
        }
    }

    pub fn set_model(&mut self, agent: Agent, model: Model) {
        self.scope.models.insert(agent.id().into(), model);
    }

    pub fn toggle_file(&mut self, path: String) {
        if let Some(i) = self.scope.files.iter().position(|p| p == &path) {
            self.scope.files.remove(i);
        } else {
            self.scope.files.push(path);
        }
    }

    pub fn save(&self) -> Result<Option<Delegation>> {
        if !self.enabled {
            return Ok(None);
        }
        ensure!(
            !self.scope.models.is_empty(),
            "Choose at least one child model."
        );
        ensure!(!self.scope.files.is_empty(), "Select at least one file.");
        Ok(Some(self.scope.clone()))
    }

    pub fn key(
        &mut self,
        code: KeyCode,
        approval: Option<ClaudeWorkspace>,
    ) -> Result<Option<Picker>> {
        let field = self.fields().nth(self.selected).unwrap();
        match code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.fields().count() - 1),
            KeyCode::Backspace | KeyCode::Delete => match field {
                Field::Agent(agent) => {
                    self.scope.models.remove(agent.id());
                }
                Field::File(i) => {
                    self.scope.files.remove(i);
                    self.selected = self.selected.min(self.fields().count() - 1);
                }
                _ => {}
            },
            KeyCode::Char('e') => {
                let Field::Agent(agent) = field else {
                    return Ok(None);
                };
                let (_, model) = self.child_model().context("Choose a model first.")?;
                return Ok(Some(Picker::efforts(
                    agent,
                    None,
                    self.scope.project.clone(),
                    approval,
                    model.clone(),
                )));
            }
            KeyCode::Char(' ') | KeyCode::Right | KeyCode::Left => match field {
                Field::Enabled => self.enabled = !self.enabled,
                Field::Launch => self.scope.ask_first = !self.scope.ask_first,
                Field::Access => self.scope.edit = !self.scope.edit,
                Field::Agent(agent) => {
                    return Ok(Some(Picker::models(
                        agent,
                        None,
                        self.scope.project.clone(),
                        approval,
                    )));
                }
                Field::Files => {
                    return Ok(Some(Picker::allowed_files(
                        self.scope.project.clone(),
                        &self.scope.files,
                    )));
                }
                Field::File(_) => {}
            },
            _ => {}
        }
        Ok(None)
    }

    pub fn render(&self, frame: &mut Frame, tabs: Rect, body: Rect, detail: Rect) -> &'static str {
        frame.render_widget(" Delegation · this chat only".cyan().bold(), tabs);
        let rows = self.fields().map(|field| {
            let (name, value) = match field {
                Field::Enabled => ("Enabled", if self.enabled { "Yes" } else { "No" }.into()),
                Field::Launch => (
                    "Launch",
                    if self.scope.ask_first {
                        "Ask first"
                    } else {
                        "Automatic"
                    }
                    .into(),
                ),
                Field::Access => (
                    "Access",
                    if self.scope.edit {
                        "Review and edit"
                    } else {
                        "Review only"
                    }
                    .into(),
                ),
                Field::Agent(agent) => (
                    agent.label(),
                    self.scope.models.get(agent.id()).map_or_else(
                        || "Off".into(),
                        |m| format!("{} · {}", m.label(), m.provider_label()),
                    ),
                ),
                Field::Files => (
                    "Files",
                    format!("Select files… ({})", self.scope.files.len()),
                ),
                Field::File(i) => return format!("  {}", crate::plain(&self.scope.files[i])),
            };
            format!("{name:<14} {value}")
        });
        frame.render_stateful_widget(
            List::new(rows)
                .highlight_symbol("› ")
                .highlight_style(Style::new().reversed()),
            body,
            &mut ListState::default().with_selected(Some(self.selected)),
        );
        frame.render_widget(" May share files and incur charges.".yellow(), detail);
        match self.fields().nth(self.selected) {
            Some(Field::Agent(_)) => {
                " Space model   Enter save   Esc cancel   e effort   Del remove"
            }
            Some(Field::File(_)) => " Del remove   Enter save   Esc cancel",
            _ => " Space change   Enter save   Esc cancel   ↑↓ move",
        }
    }
}
