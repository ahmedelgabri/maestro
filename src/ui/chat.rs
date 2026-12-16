use std::{io, thread};

use anyhow::{Context, Result, ensure};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::{Constraint, Layout, Rect},
    style::Stylize,
    widgets::Paragraph,
};

use super::{draft::Draft, view::View};
use crate::{
    Session,
    history::Update,
    managed::{self, Action, Model, Outcome, Permission, Preview, Watch},
    storage,
};

struct Delivery {
    kind: Operation,
    job: thread::JoinHandle<Result<Outcome>>,
}

enum Operation {
    Prompt,
    Abort,
    End,
    Switch(Model),
    SetPermission(Permission),
}

pub(super) enum Completion {
    Notice(&'static str),
    Selected(Model),
    Permission(Permission),
    Ended,
}

pub(super) struct Chat {
    pub target: Session,
    pub view: Option<View>,
    draft: Option<Draft>,
    pub editing: bool,
    pending: Option<Delivery>,
    watch: Option<Watch>,
    preview: Preview,
    workers: Result<Vec<managed::workers::Worker>>,
    collapsed: bool,
    page: isize,
}

fn missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

impl Chat {
    pub fn open(target: Session, host: Option<&str>, sessions: &[Session]) -> Result<Self> {
        let draft = if target.managed_pid.is_some() {
            Some(Draft::load(
                &storage::state()?,
                target.key().context("Unverified agent session")?,
            )?)
        } else {
            None
        };
        let view = match target.history(host) {
            Ok(history) => Some(View::new(history, storage::state()?)?),
            // Native history can be absent until the first turn.
            Err(e) if draft.is_some() && missing(&e) => None,
            Err(e) => return Err(e),
        };
        let writable = draft.is_some();
        let watch = writable.then(|| Watch::open(&target)).transpose()?;
        Ok(Self {
            workers: managed::workers::load(&target, sessions),
            collapsed: false,
            target,
            view,
            draft,
            pending: None,
            watch,
            preview: Preview::default(),
            editing: writable,
            page: 1,
        })
    }

    pub fn children(&self) -> &[managed::workers::Worker] {
        self.workers.as_deref().unwrap_or_default()
    }

    pub fn live_ready(&mut self) -> bool {
        self.watch.as_mut().is_some_and(Watch::ready)
    }

    pub fn update_live(&mut self) -> Result<bool> {
        let Some(watch) = &mut self.watch else {
            return Ok(false);
        };
        match watch.latest() {
            Ok(Some(frame)) => {
                let refresh = frame.saved != self.preview.saved;
                self.preview = frame;
                Ok(refresh)
            }
            Ok(None) => Ok(false),
            Err(error) => {
                self.watch = None;
                self.preview = Preview::default();
                if self.pending() { Ok(true) } else { Err(error) }
            }
        }
    }

    pub fn refresh(
        &mut self,
        sessions: &[Session],
        history: Result<Option<Update>>,
        workers: Result<Vec<managed::workers::Worker>>,
    ) -> Result<()> {
        self.workers = workers;
        let Some(i) = self.target.locate(sessions) else {
            self.target.state = "disconnected".into();
            self.watch = None;
            self.preview = Preview::default();
            return Ok(());
        };
        self.target.state.clone_from(&sessions[i].state);
        self.target.group.clone_from(&sessions[i].group);
        self.target.model.clone_from(&sessions[i].model);
        self.target.permissions.clone_from(&sessions[i].permissions);
        match history {
            Ok(Some(Update::Append { from, records })) => self
                .view
                .as_mut()
                .context("Missing live history")?
                .append(from, records)?,
            Ok(Some(Update::Snapshot(history))) => match &mut self.view {
                Some(view) => view.update(history)?,
                None => self.view = Some(View::new(history, storage::state()?)?),
            },
            Ok(None) => (),
            Err(e) if self.view.is_none() && missing(&e) => (),
            Err(e) => return Err(e),
        }
        Ok(())
    }

    pub fn save(&mut self) -> Result<()> {
        if self.editing
            && let Some(draft) = &mut self.draft
        {
            draft.save(&storage::state()?)?;
        }
        if let Some(view) = &self.view {
            view.save()?;
        }
        Ok(())
    }

    pub fn can_mention(&self) -> bool {
        self.editing && !self.pending() && self.draft.as_ref().is_some_and(Draft::can_mention)
    }

    pub fn has_draft(&self) -> bool {
        self.draft
            .as_ref()
            .is_some_and(|d| d.uncertain || !d.text.is_empty())
    }

    pub fn empty_composer(&self) -> bool {
        self.editing && self.draft.as_ref().is_some_and(|d| d.text.is_empty())
    }

    pub fn ticket(&self) -> Option<&str> {
        self.preview.ticket.as_deref()
    }

    fn state(&self) -> &str {
        // Live events can arrive before the next RPC status refresh.
        if self.ticket().is_some() {
            "blocked"
        } else if self.preview.running && self.target.state != "disconnected" {
            "working"
        } else {
            &self.target.state
        }
    }

    pub fn first_prompt(&mut self, source: &mut Draft) -> Result<()> {
        let model = self.target.model.clone().context("Model not verified")?;
        ensure!(managed::can_prompt(self.state()), "Agent is not ready");
        let draft = self.draft.as_mut().context("Read-only session")?;
        source.attach(&storage::state()?, draft)?;
        let text = draft.text.clone();
        let skill = draft.skill();
        self.dispatch(Action::Prompt { text, model, skill });
        Ok(())
    }

    pub fn idle(&self) -> bool {
        !self.pending() && matches!(self.state(), "idle" | "error" | "no model")
    }

    pub fn switch(&mut self, model: Model) -> Result<()> {
        ensure!(self.draft.is_some(), "Read-only session");
        ensure!(
            self.idle(),
            "Wait for the agent to finish before switching models"
        );
        self.dispatch(Action::SetModel(model));
        Ok(())
    }

    pub fn set_permission(&mut self, expected: Permission, mode: Permission) -> Result<()> {
        ensure!(
            self.idle(),
            "Wait for the agent to finish before changing permissions."
        );
        ensure!(
            self.target
                .permissions
                .as_ref()
                .is_some_and(|p| p.current == expected && p.choices.contains(&mode)),
            "Permissions changed. Select again."
        );
        self.dispatch(Action::SetPermission(mode));
        Ok(())
    }

    pub fn check_end(&self) -> Result<Vec<String>> {
        let draft = self.draft.as_ref().context("Read-only session")?;
        ensure!(
            self.target.state != "disconnected",
            "Agent disconnected. Check /chats."
        );
        ensure!(
            self.idle(),
            "Wait for the agent to finish or interrupt it with x in navigation."
        );
        ensure!(!draft.uncertain, "Check delivery before ending this chat.");
        ensure!(
            draft.text.is_empty(),
            "Send or clear the draft before ending this chat."
        );
        let worker = self
            .target
            .location
            .strip_prefix("worker:")
            .context("Not a local worker")?;
        managed::end_results(worker)?
            .context("A child is still starting or running. Check /workers.")
    }

    pub fn end(&mut self, confirmed: Vec<String>) -> Result<()> {
        ensure!(
            self.check_end()? == confirmed,
            "Results changed. Check /workers before ending."
        );
        self.save()?;
        self.dispatch(Action::End(confirmed));
        Ok(())
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn finish(&mut self) -> Result<Option<Completion>> {
        use Completion::Notice;
        let Some(delivery) = self.pending.take_if(|d| d.job.is_finished()) else {
            return Ok(None);
        };
        let result = delivery
            .job
            .join()
            .map_err(|_| anyhow::anyhow!("Delivery worker failed"))?;
        if matches!(delivery.kind, Operation::End) {
            return Ok(Some(
                match result.context("Chat not ended. Check /chats.")? {
                    Outcome::Accepted => Completion::Ended,
                    Outcome::Rejected => {
                        Notice(" Chat still open. Check the agent and its workers.")
                    }
                    Outcome::Unknown | Outcome::Selected(_) => {
                        Notice(" Shutdown unconfirmed. Check /chats.")
                    }
                },
            ));
        }
        if let Operation::SetPermission(mode) = delivery.kind {
            let permissions = self
                .target
                .permissions
                .as_mut()
                .context("Missing permissions")?;
            return Ok(Some(match result? {
                Outcome::Accepted => {
                    permissions.current = mode;
                    Completion::Permission(mode)
                }
                Outcome::Rejected => Notice(" Permissions rejected. Check /permissions."),
                _ => {
                    permissions.current = Permission::Unconfirmed;
                    Notice(" Permissions unconfirmed. Check /permissions before sending.")
                }
            }));
        }
        if let Operation::Switch(model) = delivery.kind {
            return Ok(Some(match result? {
                Outcome::Selected(actual) => {
                    self.target.model = Some(actual);
                    Completion::Selected(model)
                }
                Outcome::Rejected => Notice(" Model or effort unavailable. Nothing sent."),
                _ => {
                    self.target.model = None;
                    Notice(" Model or effort unconfirmed. Rechecking before sending.")
                }
            }));
        }
        if matches!(result, Ok(Outcome::Unknown)) {
            return Ok(Some(Notice(
                " Delivery unknown. Check history before retrying.",
            )));
        }
        let accepted = matches!(result, Ok(Outcome::Accepted));
        if matches!(delivery.kind, Operation::Abort) {
            result.context("Interrupt not sent. Check the target.")?;
            return Ok(Some(Notice(if accepted {
                if self.target.agent == crate::Agent::Pi {
                    " Pi is idle."
                } else {
                    " Interrupt accepted."
                }
            } else {
                " Interrupt rejected."
            })));
        }
        let draft = self.draft.as_mut().context("Missing draft")?;
        let skill = draft.skill().is_some();
        if accepted {
            draft.clear();
        } else {
            draft.uncertain = false;
        }
        draft.save(&storage::state()?)?;
        result.context("Not sent. Check the target. Draft saved.")?;
        Ok(Some(Notice(if accepted {
            match self.target.agent {
                crate::Agent::Pi => " Accepted by Pi.",
                crate::Agent::Codex => " Accepted by Codex.",
                crate::Agent::Claude => " Accepted by Claude Code.",
                crate::Agent::Antigravity => " Sent to Antigravity worker.",
            }
        } else if skill {
            " Not accepted. Check the selected skill and model. Draft saved."
        } else {
            " Not accepted. Draft saved."
        })))
    }

    fn dispatch(&mut self, action: Action) {
        let target = self.target.clone();
        let kind = match &action {
            Action::Prompt { .. } => Operation::Prompt,
            Action::Abort => Operation::Abort,
            Action::End(_) => Operation::End,
            Action::SetModel(model) => Operation::Switch(model.clone()),
            Action::SetPermission(mode) => Operation::SetPermission(*mode),
            Action::Models
            | Action::Skills
            | Action::Watch
            | Action::ParentContext
            | Action::ParentTool(_)
            | Action::TaskOptions(_)
            | Action::Spawn(_)
            | Action::CancelTask
            | Action::TaskResult
            | Action::Decide { .. }
            | Action::Transcript(_)
            | Action::Review(_) => unreachable!("Not a composer action"),
        };
        self.pending = Some(Delivery {
            kind,
            job: thread::spawn(move || managed::submit(&target, action)),
        });
    }

    pub fn select_skill(&mut self, name: String, path: String) {
        if self.empty_composer()
            && let Some(draft) = &mut self.draft
        {
            draft.select_skill(name, path);
        }
    }

    pub fn paste(&mut self, text: &str) {
        if self.editing
            && !self.pending()
            && let Some(draft) = &mut self.draft
        {
            draft.insert(text);
        }
    }

    pub fn ctrl_c(&mut self) -> Option<&'static str> {
        if self.pending() {
            return Some(" Waiting for acknowledgement…");
        }
        if matches!(self.state(), "working" | "blocked") && self.draft.is_some() {
            self.dispatch(Action::Abort);
            return Some(" Interrupting agent…");
        }
        if self.editing {
            return self.draft.as_mut()?.ctrl_c();
        }
        None
    }

    pub fn key(&mut self, key: KeyEvent) -> Result<()> {
        if self.editing && self.pending() && !(key.code == KeyCode::Esc && self.ticket().is_some())
        {
            return Ok(());
        }
        let can_prompt = managed::can_prompt(self.state());
        if let Some(draft) = &mut self.draft {
            if self.editing {
                match key.code {
                    KeyCode::Esc => {
                        draft.save(&storage::state()?)?;
                        self.editing = false;
                    }
                    KeyCode::Up | KeyCode::Down if key.modifiers.is_empty() => {
                        if let Some(view) = &mut self.view {
                            draft.recall(&mut view.history, key.code == KeyCode::Up)?;
                        }
                    }
                    KeyCode::Enter => {
                        ensure!(
                            !draft.uncertain,
                            "Check history first. Ctrl+R unlocks this draft."
                        );
                        ensure!(!draft.text.trim().is_empty(), "Empty prompt");
                        ensure!(can_prompt, "Agent is not idle");
                        ensure!(
                            !self
                                .target
                                .permissions
                                .as_ref()
                                .is_some_and(|p| p.current == Permission::Unconfirmed),
                            "Choose /permissions before sending."
                        );
                        let model = self
                            .target
                            .model
                            .clone()
                            .context("Wait for model confirmation")?;
                        let action = Action::Prompt {
                            text: draft.text.clone(),
                            skill: draft.skill(),
                            model,
                        };
                        draft.uncertain = true;
                        draft.save(&storage::state()?)?;
                        self.dispatch(action);
                    }
                    _ => draft.key(key),
                }
                return Ok(());
            }
            if self.pending.is_none() {
                match key.code {
                    KeyCode::Char('i') => self.editing = true,
                    KeyCode::Char('x') if matches!(self.state(), "working" | "blocked") => {
                        self.dispatch(Action::Abort)
                    }
                    _ => {}
                }
            }
        }
        if key.code == KeyCode::Char('w') && self.workers.as_ref().is_ok_and(|v| !v.is_empty()) {
            self.collapsed = !self.collapsed;
            return Ok(());
        }
        if let KeyCode::Char(key @ ('d' | '[' | ']')) = key.code {
            return self
                .view
                .as_mut()
                .context("No recorded edits in this chat.")?
                .diff(key);
        }
        if let Some(view) = &mut self.view {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => view.scroll(-1),
                KeyCode::Down | KeyCode::Char('j') => view.scroll(1),
                KeyCode::PageUp => view.scroll(-self.page),
                KeyCode::PageDown => view.scroll(self.page),
                KeyCode::Char('m') => view.toggle_markdown(),
                KeyCode::Home => view.home(),
                KeyCode::End => view.end(),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn render(
        &mut self,
        frame: &mut Frame,
        tabs: Rect,
        body: Rect,
        focused: bool,
    ) -> Result<&'static str> {
        let agent = self.target.agent.label();
        let state = self.state();
        let status = match (&self.draft, &self.pending) {
            (None, _) => "read-only · last saved branch",
            (_, Some(d)) if matches!(d.kind, Operation::Prompt) => "sending…",
            (_, Some(d))
                if matches!(d.kind, Operation::Switch(_) | Operation::SetPermission(_)) =>
            {
                "switching…"
            }
            (_, Some(d)) if matches!(d.kind, Operation::End) => "ending…",
            (_, Some(_)) => "interrupting…",
            (Some(d), _) if d.uncertain => "delivery unknown · check history",
            (Some(d), _) if !d.text.is_empty() => "draft",
            _ => "managed",
        };
        let mode = if self.view.as_ref().is_some_and(|v| v.literal) {
            " · plain"
        } else {
            ""
        };
        let model = self
            .target
            .model
            .as_ref()
            .map(|m| format!(" · {}", m.label()))
            .unwrap_or_default();
        let activity = if self.preview.activity.is_empty() {
            String::new()
        } else {
            format!(" · {}", self.preview.activity)
        };
        let permission = self.target.permissions.as_ref().map(|p| p.current);
        let access = permission
            .map(|p| format!(" · {}", p.label(self.target.agent)))
            .unwrap_or_default();
        let title = if tabs.width < 64 || permission == Some(Permission::Bypass) {
            format!(" {agent} · {state}{access}{activity}{model} · {status}{mode}")
        } else {
            format!(" {agent}{model} · {state}{activity}{access} · {status}{mode}")
        };
        frame.render_widget(
            match state {
                _ if permission == Some(Permission::Bypass) => title.red().bold(),
                "error" | "disconnected" => title.red(),
                "working" => title.green(),
                "blocked" => title.yellow(),
                _ => title.cyan(),
            },
            tabs,
        );
        let mut history = body;
        let mut help = if self.draft.is_some() {
            " i compose   d diff   [ ] edits   ↑↓ scroll   End follow   m Markdown   x interrupt   q quit"
        } else {
            " ← sessions   d diff   [ ] edits   ↑↓ scroll   Home/End   m Markdown   r refresh   Esc back   q quit"
        };
        if focused
            && self.editing
            && let Some(draft) = &self.draft
        {
            let height = (draft.text.matches('\n').count() + 1).min(6) as u16;
            let [above, editor] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(height)]).areas(body);
            history = above;
            draft.render(frame, editor);
            help = if self.pending() {
                " Waiting for acknowledgement…"
            } else if state == "working" {
                " Ctrl+C interrupt   Ctrl+N newline   Esc navigate"
            } else if draft.uncertain {
                " Ctrl+R unlock   Ctrl+U discard   Esc back"
            } else {
                " Enter send   ↑↓ history   Ctrl+P choices   Ctrl+N newline   Esc navigate"
            };
        }
        if focused && (self.ticket().is_some() || self.preview.unsupported) {
            let [above, banner] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(history);
            history = above;
            if self.ticket().is_some() {
                frame.render_widget(" Ctrl+G review · Needs you".bold().yellow(), banner);
                help = if self.editing {
                    " Ctrl+G review   Esc navigate"
                } else {
                    " Ctrl+G review   ← sessions   q quit"
                };
            } else {
                frame.render_widget(" Unsupported agent request declined.".yellow(), banner);
            }
        }
        let shortcut = focused.then_some(if self.editing { "Esc w" } else { "w" });
        history = super::workers::render(frame, history, &self.workers, self.collapsed, shortcut);
        self.page = history.height.saturating_sub(1).max(1) as isize;
        let rows = if let Some(view) = &mut self.view {
            view.preview(&self.preview)?;
            view.window(history.width.into(), history.height.into())?
        } else if !self.preview.text.is_empty() && !history.is_empty() {
            let mut rows = super::view::wrap(
                crate::Message {
                    author: agent,
                    text: self.preview.text.clone(),
                },
                history.width.into(),
                false,
            );
            rows.split_off(rows.len().saturating_sub(history.height.into()))
        } else {
            vec![" No saved messages yet.".dim().into()]
        };
        frame.render_widget(Paragraph::new(rows), history);
        Ok(help)
    }
}
