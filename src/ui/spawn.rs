use anyhow::{Context, Result, ensure};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    widgets::{List, ListState},
};

use super::{Choice, Picker, draft::Draft};
use crate::{
    Agent, Session,
    managed::{self, Access, Assignment, Delegation},
};

pub(super) struct Editor {
    pub parent: Session,
    scope: Delegation,
    agent: Agent,
    access: Access,
    files: Vec<String>,
    task: Draft,
    row: usize,
    retry: bool,
}

impl Editor {
    pub fn open(parent: Session, retry: Option<String>) -> Result<Self> {
        let (scope, previous) = managed::task_options(&parent, retry)?;
        let agent = Agent::LOCAL
            .into_iter()
            .find(|a| {
                scope.models.contains_key(a.id())
                    && previous.as_ref().is_none_or(|t| t.agent == a.id())
            })
            .context("No authorized child model")?;
        let mut editor = Self {
            parent,
            scope,
            agent,
            access: Access::Review,
            files: Vec::new(),
            task: Draft::default(),
            row: 0,
            retry: previous.is_some(),
        };
        if let Some(previous) = previous {
            editor.access = previous.access;
            editor.files = previous.files;
            editor.task.insert(&previous.task);
        }
        Ok(editor)
    }

    pub fn assignment(&self) -> Result<Assignment> {
        ensure!(!self.files.is_empty(), "Select at least one file.");
        ensure!(!self.task.text.trim().is_empty(), "Enter a task.");
        Ok(Assignment {
            request_id: String::new(),
            agent: self.agent.id().into(),
            access: self.access,
            files: self.files.clone(),
            task: self.task.text.clone(),
        })
    }

    pub fn select(&mut self, agent: Agent) {
        self.agent = agent;
    }

    pub fn toggle(&mut self, file: String) {
        if let Some(i) = self.files.iter().position(|f| f == &file) {
            self.files.remove(i);
        } else {
            self.files.push(file);
        }
    }

    pub fn paste(&mut self, text: &str) {
        if self.row == 3 {
            self.task.insert(text);
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Result<Option<Picker>> {
        match key.code {
            KeyCode::Up => self.row = self.row.saturating_sub(1),
            KeyCode::Down => self.row = (self.row + 1).min(3),
            _ if self.row == 3 => self.task.key(key),
            KeyCode::Char(' ') | KeyCode::Right | KeyCode::Left => match self.row {
                0 => {
                    let options = Agent::LOCAL.into_iter().filter_map(|agent| {
                        let model = self.scope.models.get(agent.id())?;
                        Some((
                            format!("{} · {}", agent.label(), model.label()),
                            Choice::Child(agent),
                        ))
                    });
                    return Ok(Some(Picker::new("Allowed child models", options.collect())));
                }
                1 => {
                    ensure!(self.scope.edit, "This chat only permits reviews.");
                    self.access = match self.access {
                        Access::Review => {
                            ensure!(
                                !self
                                    .parent
                                    .permissions
                                    .as_ref()
                                    .is_some_and(|p| p.current.blocks_task_edits()),
                                "Parent permissions prevent edits. No task sent."
                            );
                            Access::Edit
                        }
                        Access::Edit => Access::Review,
                    };
                }
                2 => {
                    let options = self.scope.files.iter().map(|file| {
                        let mark = if self.files.contains(file) {
                            "✓"
                        } else {
                            " "
                        };
                        (
                            format!("{mark} {}", crate::plain(file)),
                            Choice::ToggleFile(file.clone()),
                        )
                    });
                    return Ok(Some(Picker::new("Allowed files", options.collect())));
                }
                _ => unreachable!(),
            },
            _ => {}
        }
        Ok(None)
    }

    pub fn render(&self, frame: &mut Frame, tabs: Rect, body: Rect, detail: Rect) -> &'static str {
        let title = if self.retry {
            " Retry · new attempt"
        } else {
            " /spawn · this conversation"
        };
        frame.render_widget(title.cyan().bold(), tabs);
        let [form, task] = Layout::vertical([Constraint::Max(4), Constraint::Min(1)]).areas(body);
        let model = self.scope.models[self.agent.id()].label();
        let access = if self.access == Access::Review {
            "Review only"
        } else {
            "Edit"
        };
        let rows = [
            format!("Agent   {} · {model}", self.agent.label()),
            format!("Access  {access}"),
            format!(
                "Files   ({}) {}",
                self.files.len(),
                crate::plain(&self.files.join(", "))
            ),
            "Task".into(),
        ];
        frame.render_stateful_widget(
            List::new(rows)
                .highlight_symbol("› ")
                .highlight_style(Style::new().reversed()),
            form,
            &mut ListState::default().with_selected(Some(self.row)),
        );
        if self.row == 3 {
            self.task.render(frame, task);
        } else {
            frame.render_widget(
                ratatui::widgets::Paragraph::new(self.task.text.as_str()),
                task,
            );
        }
        frame.render_widget(" Shares files and may incur charges.".yellow(), detail);
        if self.row == 3 {
            " Enter launch   Esc cancel   Ctrl+N newline   ↑ settings"
        } else {
            " Space change   ↑↓ move   Enter launch   Esc cancel"
        }
    }
}
