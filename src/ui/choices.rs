use std::{path::Path, thread};

use anyhow::{Context, Result};
use ratatui::{
    Frame,
    crossterm::event::KeyCode,
    layout::Rect,
    style::Stylize,
    widgets::{List, ListState},
};

use crate::{
    Agent, Session,
    managed::{self, ClaudeWorkspace, Model, Permission},
};

#[derive(Clone, Copy)]
pub(super) enum AfterTrust {
    Models,
    Effort,
    Skills,
    Draft,
}

#[derive(Clone)]
pub(super) enum Choice {
    Trust(Box<ClaudeWorkspace>, AfterTrust),
    Agents,
    Delegation,
    Spawn,
    Child(Agent),
    Workers,
    CancelTask(Box<Session>),
    Models,
    Select(Agent),
    Effort,
    Permissions,
    SetPermission(Permission, Permission),
    ConfirmBypass(Permission),
    Use(Agent, Model, String),
    Level(Model, Model),
    Chats,
    Overview,
    Projects,
    Directory(String),
    New,
    End,
    ConfirmEnd(Vec<String>),
    Kill,
    ConfirmKill(Box<Session>),
    Cancel,
    Literal(String),
    ToggleFile(String),
    Skill(String, String),
}

#[derive(PartialEq)]
enum Mode {
    Permissions(Agent),
    Search,
    Effort,
    Slash,
    Skills,
    Files,
    AllowedFiles,
    Project(String),
    Confirm,
}

type Options = Vec<(String, Choice)>;

pub(super) struct Picker {
    title: String,
    options: Options,
    query: String,
    mode: Mode,
    selected: usize,
    choose_when_ready: bool,
    lookup: Option<thread::JoinHandle<Result<Options>>>,
}

fn model_options(agent: Agent, models: Vec<Model>) -> Options {
    let mut options = Options::new();
    let mut indices = std::collections::HashMap::new();
    for mut model in models {
        let raw = model.search();
        model.effort = None;
        let index = *indices
            .entry((model.provider.clone(), model.id.clone()))
            .or_insert_with(|| {
                let label = format!("{}   ·   {}", model.title(), model.provider_label());
                options.push((label, Choice::Use(agent, model, String::new())));
                options.len() - 1
            });
        if let Choice::Use(_, _, aliases) = &mut options[index].1
            && (aliases.is_empty() || agent == Agent::Antigravity)
        {
            aliases.push(' ');
            aliases.push_str(&raw);
        }
    }
    options
}

impl Picker {
    pub(super) fn new(title: impl Into<String>, options: Options) -> Self {
        Self {
            title: title.into(),
            options,
            query: String::new(),
            mode: Mode::Search,
            selected: 0,
            choose_when_ready: false,
            lookup: None,
        }
    }

    pub fn commands(slash: bool, managed: bool) -> Self {
        let mut picker = Self::new(
            "Choices",
            vec![
                ("/model    Choose model".into(), Choice::Models),
                ("/effort   Reasoning effort".into(), Choice::Effort),
                ("/agent    Choose agent".into(), Choice::Agents),
                ("/project  Choose directory".into(), Choice::Projects),
                ("/agents   All live agents".into(), Choice::Overview),
                ("/chats    Browse chats".into(), Choice::Chats),
                ("/new      New chat".into(), Choice::New),
                (
                    "/delegation   Configure child agents".into(),
                    Choice::Delegation,
                ),
            ],
        );
        if managed {
            picker.options.extend([
                ("/spawn    Start a child task".into(), Choice::Spawn),
                (
                    "/workers  Inspect this chat's children".into(),
                    Choice::Workers,
                ),
            ]);
            picker
                .options
                .push(("/end      End chat".into(), Choice::End));
            picker
                .options
                .push(("/kill     Stop worker, even if busy".into(), Choice::Kill));
        }
        if slash {
            picker.mode = Mode::Slash;
        }
        picker
    }

    pub fn with_skills(
        mut self,
        agent: Agent,
        target: Option<Session>,
        cwd: String,
        only: bool,
        approval: Option<ClaudeWorkspace>,
    ) -> Self {
        if only {
            self.mode = Mode::Skills;
            self.title = "Skills".into();
            self.options.clear();
        }
        let prefix = if only { '$' } else { '/' };
        self.lookup = Some(thread::spawn(move || {
            let skills = managed::skills(agent, target.as_ref(), &cwd, approval.as_ref())?;
            Ok(skills
                .into_iter()
                .map(|skill| {
                    let name = skill.name;
                    let scope = if skill.project { "project" } else { "user" };
                    (
                        format!("{prefix}{name}   ·   {scope}   {}", skill.description),
                        Choice::Skill(name, skill.path),
                    )
                })
                .collect())
        }));
        self
    }

    pub fn files(cwd: String) -> Self {
        Self::project_files(cwd, None)
    }

    pub fn allowed_files(cwd: String, selected: &[String]) -> Self {
        Self::project_files(cwd, Some(selected.iter().cloned().collect()))
    }

    fn project_files(cwd: String, selected: Option<std::collections::HashSet<String>>) -> Self {
        let mut picker = Self::new("Project files", Vec::new());
        picker.mode = if selected.is_some() {
            Mode::AllowedFiles
        } else {
            Mode::Files
        };
        picker.lookup = Some(thread::spawn(move || {
            let files = std::process::Command::new("rg")
                .current_dir(cwd)
                .args([
                    "--files",
                    "--no-config",
                    "--null",
                    "--hidden",
                    "--no-require-git",
                    "-g",
                    "!.git",
                    "-g",
                    "!.jj",
                ])
                .output()
                .context("File search requires ripgrep (rg)")?;
            anyhow::ensure!(
                matches!(files.status.code(), Some(0 | 1)),
                "File search failed"
            );
            let mut paths: Vec<_> = files
                .stdout
                .split(|byte| *byte == 0)
                .filter_map(|s| std::str::from_utf8(s).ok())
                .filter(|s| !s.is_empty() && !s.contains(char::is_control))
                .collect();
            paths.sort_unstable();
            Ok(paths
                .into_iter()
                .map(|path| {
                    if let Some(selected) = &selected {
                        let mark = if selected.contains(path) { "✓" } else { " " };
                        return (format!("{mark} {path}"), Choice::ToggleFile(path.into()));
                    }
                    let reference =
                        if path.contains(char::is_whitespace) || path.contains(['"', '\\']) {
                            format!("@{path:?} ")
                        } else {
                            format!("@{path} ")
                        };
                    (path.into(), Choice::Literal(reference))
                })
                .collect())
        }));
        picker
    }

    pub fn with_permissions(mut self, agent: Agent) -> Self {
        if !Permission::choices(agent).is_empty() {
            self.options.insert(
                2,
                ("/permissions   Set permissions".into(), Choice::Permissions),
            );
        }
        self
    }

    pub fn permissions(agent: Agent, current: Permission, choices: &[Permission]) -> Self {
        let options = choices
            .iter()
            .map(|&mode| {
                let mark = if mode == current { "✓" } else { " " };
                let label = format!(
                    "{mark} {}   ·   {}",
                    mode.label(agent),
                    mode.description(agent)
                );
                (label, Choice::SetPermission(current, mode))
            })
            .collect();
        let mut picker = Self::new(
            format!("Permissions · {} · {}", agent.label(), current.label(agent)),
            options,
        );
        picker.mode = Mode::Permissions(agent);
        picker
    }

    pub fn bypass(agent: Agent, current: Permission) -> Self {
        let mut picker = Self::new(
            format!("Bypass permissions for this {} chat?", agent.label()),
            vec![
                ("Cancel".into(), Choice::Cancel),
                (
                    "Bypass for this chat only".into(),
                    Choice::ConfirmBypass(current),
                ),
            ],
        );
        picker.mode = Mode::Confirm;
        picker
    }

    pub fn trust(workspace: ClaudeWorkspace, next: AfterTrust) -> Self {
        let mut picker = Self::new(
            "Trust this project with Claude Code?",
            vec![
                ("Cancel".into(), Choice::Cancel),
                (
                    "Trust for this Maestro run".into(),
                    Choice::Trust(Box::new(workspace), next),
                ),
            ],
        );
        picker.mode = Mode::Confirm;
        picker
    }

    pub fn cancel_task(child: Session) -> Self {
        let mut picker = Self::new(
            format!("Cancel {} task · {}?", child.agent.label(), child.group),
            vec![
                ("Keep running".into(), Choice::Cancel),
                ("Cancel task".into(), Choice::CancelTask(Box::new(child))),
            ],
        );
        picker.mode = Mode::Confirm;
        picker
    }

    pub fn confirm_end(agent: Agent, results: Vec<String>) -> Self {
        let count = results.len();
        let mut picker = Self::new(
            if count > 0 {
                format!(
                    "{count} uncollected result{} · End this {} chat? {}",
                    if count == 1 { "" } else { "s" },
                    agent.label(),
                    agent.history_note()
                )
            } else if agent == Agent::Antigravity {
                format!("{} End this chat?", agent.history_note())
            } else {
                format!("End this {} chat? {}", agent.label(), agent.history_note())
            },
            vec![
                ("Keep chatting".into(), Choice::Cancel),
                (
                    if count == 0 {
                        "End chat"
                    } else {
                        "End without collecting"
                    }
                    .into(),
                    Choice::ConfirmEnd(results),
                ),
            ],
        );
        picker.mode = Mode::Confirm;
        picker
    }

    pub fn confirm_kill(target: &Session) -> Self {
        let mut picker = Self::new(
            format!("Stop {} · {}?", target.agent.label(), target.group),
            vec![
                ("Keep running".into(), Choice::Cancel),
                (
                    "Stop now".into(),
                    Choice::ConfirmKill(Box::new(target.clone())),
                ),
            ],
        );
        picker.mode = Mode::Confirm;
        picker
    }

    pub fn agents() -> Self {
        let options: Options = Agent::LOCAL
            .into_iter()
            .map(|agent| {
                (
                    format!("{}   ·   local", agent.label()),
                    Choice::Select(agent),
                )
            })
            .collect();
        Self::new("New chat · Agent", options)
    }

    pub fn models(
        agent: Agent,
        target: Option<Session>,
        cwd: String,
        approval: Option<ClaudeWorkspace>,
    ) -> Self {
        let mut picker = Self::new(format!("{} · Model", agent.label()), Vec::new());
        picker.lookup = Some(thread::spawn(move || {
            let models = managed::models(agent, target.as_ref(), &cwd, approval.as_ref())?;
            anyhow::ensure!(
                !models.is_empty(),
                "No models available. Check the agent configuration."
            );
            Ok(model_options(agent, models))
        }));
        picker
    }

    pub fn efforts(
        agent: Agent,
        target: Option<Session>,
        cwd: String,
        approval: Option<ClaudeWorkspace>,
        current: Model,
    ) -> Self {
        let mut picker = Self::new(
            format!("Reasoning effort · {}", current.title()),
            Vec::new(),
        );
        picker.mode = Mode::Effort;
        picker.lookup = Some(thread::spawn(move || {
            let options =
                managed::efforts(agent, target.as_ref(), &cwd, approval.as_ref(), &current)?;
            Ok(options
                .into_iter()
                .filter_map(|m| Some((m.effort_label()?, Choice::Level(current.clone(), m))))
                .collect())
        }));
        picker
    }

    pub fn projects(cwd: String) -> Self {
        let mut picker = Self::new("Project directory", Vec::new());
        picker.mode = Mode::Project(cwd.clone());
        picker.lookup = Some(thread::spawn(move || {
            Ok(
                crate::project::directories(&crate::storage::state()?, &cwd)?
                    .into_iter()
                    .map(|(label, path)| (label, Choice::Directory(path)))
                    .collect(),
            )
        }));
        picker
    }

    pub fn paste(&mut self, text: &str) {
        if self.mode != Mode::Confirm && !text.chars().any(char::is_control) {
            self.choose_when_ready = false;
            self.query.push_str(text);
            self.selected = 0;
        }
    }

    fn explicit_path(&self) -> bool {
        matches!(self.mode, Mode::Project(_))
            && (self.query.starts_with('/') || self.query.starts_with("~/") || self.query == "~")
    }

    fn directory(&self) -> Result<String> {
        if self.explicit_path() {
            let path = Path::new(&self.query);
            if let Ok(relative) = path.strip_prefix("~") {
                let home = std::env::home_dir().context("Home directory unavailable")?;
                return crate::project::resolve(&home.join(relative));
            }
            return crate::project::resolve(path);
        }
        let matches = self.matches();
        let (_, Choice::Directory(path)) = matches
            .get(self.selected)
            .context("No matching directory")?
        else {
            anyhow::bail!("Not a directory");
        };
        crate::project::resolve(Path::new(path))
    }

    pub fn take_enter(&mut self) -> bool {
        self.lookup.is_none() && std::mem::take(&mut self.choose_when_ready)
    }

    pub fn ready(&self) -> bool {
        self.lookup.as_ref().is_some_and(|job| job.is_finished())
    }

    pub fn finish(&mut self, current: Option<&Model>) -> Result<()> {
        let Some(job) = self.lookup.take_if(|job| job.is_finished()) else {
            return Ok(());
        };
        let result = job
            .join()
            .map_err(|_| anyhow::anyhow!("Picker lookup failed"))?;
        if let Err(error) = &result
            && let Some(workspace) = error.downcast_ref::<ClaudeWorkspace>()
        {
            // A plain slash must still allow /project or /agent without running Claude.
            if self.mode == Mode::Slash {
                self.title = "Commands · use $ to review Claude project trust for skills".into();
            } else {
                let next = match self.mode {
                    Mode::Skills => AfterTrust::Skills,
                    Mode::Effort => AfterTrust::Effort,
                    _ => AfterTrust::Models,
                };
                *self = Self::trust(workspace.clone(), next);
            }
            return Ok(());
        }
        if self.mode == Mode::Slash {
            match result {
                Ok(skills) => self.options.extend(skills),
                Err(_) => self.title = "Commands · skills unavailable".into(),
            }
            return Ok(());
        }
        self.options = result?;
        for (label, choice) in &mut self.options {
            let selected = match choice {
                Choice::Use(_, model, _) => current.is_some_and(|m| model.same_model(m)),
                Choice::Level(_, model) => current == Some(model),
                _ => continue,
            };
            label.insert_str(0, if selected { "✓ " } else { "  " });
        }
        Ok(())
    }

    fn exact(&self, label: &str) -> bool {
        label
            .split_whitespace()
            .next()
            .and_then(|s| s.strip_prefix('/'))
            .is_some_and(|s| s.eq_ignore_ascii_case(&self.query))
    }

    fn matches(&self) -> Vec<&(String, Choice)> {
        let mut matches = super::fuzzy(
            &self.query,
            self.options.iter().map(|option| {
                use std::borrow::Cow;
                let label = match (&self.mode, &option.1) {
                    (Mode::Permissions(agent), Choice::SetPermission(_, mode)) => {
                        Cow::Borrowed(mode.label(*agent))
                    }
                    (_, Choice::Use(_, _, aliases)) if !self.query.is_empty() => {
                        Cow::Owned(format!("{}{}", option.0, aliases))
                    }
                    (_, Choice::Level(_, m)) if !self.query.is_empty() => Cow::Owned(format!(
                        "{} {}",
                        option.0,
                        m.effort.as_deref().unwrap_or_default()
                    )),
                    _ => Cow::Borrowed(option.0.as_str()),
                };
                (option, label)
            }),
        );
        if self.mode == Mode::Slash && !self.query.is_empty() {
            matches.sort_by_key(|(label, choice)| {
                (!self.exact(label), matches!(choice, Choice::Skill(..)))
            });
        }
        matches
    }

    pub fn key(&mut self, code: KeyCode) -> Result<Option<Choice>> {
        self.choose_when_ready = false;
        if let Mode::Project(cwd) = &self.mode {
            match code {
                KeyCode::Left => {
                    if let Some(parent) = Path::new(cwd).parent() {
                        *self = Self::projects(parent.to_string_lossy().into_owned());
                    }
                    return Ok(None);
                }
                KeyCode::Right => {
                    *self = Self::projects(self.directory()?);
                    return Ok(None);
                }
                KeyCode::Enter => return Ok(Some(Choice::Directory(self.directory()?))),
                _ => {}
            }
        }
        match code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(
                    (self.matches().len() + usize::from(self.prefix().is_some())).saturating_sub(1),
                )
            }
            KeyCode::Enter
                if self.lookup.is_some()
                    && (self.prefix().is_some()
                        || (matches!(self.mode, Mode::Effort | Mode::AllowedFiles)
                            && !self.query.is_empty())) =>
            {
                // An incoming skill can outrank a fuzzy match, but never an exact command.
                if self.mode == Mode::Slash
                    && self.selected == 0
                    && let Some((_, choice)) =
                        self.options.iter().find(|(label, _)| self.exact(label))
                {
                    return Ok(Some(choice.clone()));
                }
                self.choose_when_ready = true;
            }
            KeyCode::Enter if self.lookup.is_none() => {
                let matches = self.matches();
                if self.selected == matches.len()
                    && let Some(prefix) = self.prefix()
                {
                    return Ok(Some(Choice::Literal(format!("{prefix}{}", self.query))));
                }
                let (_, choice) = matches.get(self.selected).context("No matches")?;
                return Ok(Some(choice.clone()));
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = 0;
            }
            KeyCode::Char(c) if self.mode != Mode::Confirm && !c.is_control() => {
                self.query.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        Ok(None)
    }

    fn prefix(&self) -> Option<char> {
        match self.mode {
            Mode::Slash => Some('/'),
            Mode::Skills => Some('$'),
            Mode::Files => Some('@'),
            _ => None,
        }
    }

    pub fn help(&self) -> &'static str {
        if matches!(self.mode, Mode::Project(_)) {
            " Enter select   → open   ← parent   ↑↓ move   Esc cancel"
        } else {
            " ↑↓ select   Enter choose   Esc cancel"
        }
    }

    pub fn render(&self, frame: &mut Frame, tabs: Rect, body: Rect, detail: Rect) {
        let title = match &self.mode {
            Mode::Project(cwd) => super::directory_title(&self.title, cwd, tabs.width),
            Mode::Slash if self.lookup.is_some() => " Commands · loading skills…".into(),
            _ => format!(" {}", self.title),
        };
        frame.render_widget(title.cyan().bold(), tabs);
        let mut body = body;
        match self.mode {
            Mode::Confirm => {
                let warning = if let Some((_, Choice::Trust(workspace, _))) = self.options.last() {
                    let rows = textwrap::wrap(&workspace.cwd, body.width.max(1) as usize);
                    let height = (rows.len() as u16).min(body.height.saturating_sub(2));
                    for row in rows.iter().take(height.into()) {
                        frame.render_widget(row.as_ref(), Rect::new(body.x, body.y, body.width, 1));
                        body.y += 1;
                        body.height -= 1;
                    }
                    " Claude may run project hooks and start MCP servers."
                } else if matches!(self.options.last(), Some((_, Choice::ConfirmBypass(_)))) {
                    " Commands and file changes may run without approval."
                } else if matches!(self.options.last(), Some((_, Choice::CancelTask(_)))) {
                    " Interrupts only this task. Other workers continue."
                } else if matches!(self.options.last(), Some((_, Choice::ConfirmEnd(ids))) if !ids.is_empty())
                {
                    " You cannot collect these results after ending the chat."
                } else if let Some((_, Choice::ConfirmKill(target))) = self.options.last() {
                    if target.agent == Agent::Antigravity {
                        " Live diffs will be lost. Forces exit if needed."
                    } else {
                        " Interrupts work. Forces exit if needed. Saved history stays."
                    }
                } else {
                    " Stops the selected local agent."
                };
                frame.render_widget(warning.yellow(), detail)
            }
            Mode::Slash => super::prompt(frame, detail, " /", &self.query),
            Mode::Skills => super::prompt(frame, detail, " $", &self.query),
            Mode::Files => super::prompt(frame, detail, " @", &self.query),
            Mode::AllowedFiles => super::prompt(frame, detail, " Toggle file › ", &self.query),
            Mode::Search | Mode::Effort | Mode::Permissions(_) => {
                super::prompt(frame, detail, " Search › ", &self.query)
            }
            Mode::Project(_) => super::prompt(frame, detail, " Path or search › ", &self.query),
        }
        if self.explicit_path() {
            frame.render_widget(format!("› {}", self.query).reversed(), body);
            return;
        }
        let mut labels: Vec<_> = self
            .matches()
            .into_iter()
            .map(|(s, _)| s.as_str())
            .collect();
        if self.prefix().is_some() {
            labels.push("Insert as literal text");
        }
        if self.lookup.is_some() && self.mode != Mode::Slash {
            let message = match self.mode {
                Mode::Project(_) => " Reading directories…",
                Mode::Skills => " Reading skills…",
                Mode::Files | Mode::AllowedFiles => " Finding files…",
                Mode::Effort => " Reading effort levels…",
                _ => " Reading models…",
            };
            frame.render_widget(message.dim(), body);
        } else if labels.is_empty() {
            frame.render_widget(" No matches.".dim(), body);
        } else {
            frame.render_stateful_widget(
                List::new(labels)
                    .highlight_symbol("› ")
                    .highlight_style(ratatui::style::Style::new().reversed()),
                body,
                &mut ListState::default().with_selected(Some(self.selected)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_paths_never_fall_back_to_a_fuzzy_match() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cwd = crate::project::resolve(dir.path())?;
        let mut picker = Picker::new(
            "Project",
            vec![("missing".into(), Choice::Directory(cwd.clone()))],
        );
        picker.mode = Mode::Project(cwd.clone());
        picker.paste(&format!("{cwd}/missing"));
        assert!(picker.key(KeyCode::Enter).is_err());
        picker.query.clear();
        picker.paste(&cwd);
        assert!(matches!(picker.key(KeyCode::Enter)?, Some(Choice::Directory(p)) if p == cwd));
        Ok(())
    }

    #[test]
    fn fast_effort_selection_waits_for_the_supported_levels() -> Result<()> {
        let mut picker = Picker::new("Effort", Vec::new());
        picker.mode = Mode::Effort;
        picker.lookup = Some(thread::spawn(|| Ok(Vec::new())));
        picker.paste("low");
        assert!(picker.key(KeyCode::Enter)?.is_none());
        picker.lookup.take().unwrap().join().unwrap()?;
        assert!(picker.take_enter());
        Ok(())
    }

    #[test]
    fn model_search_hides_ids_and_keeps_effort_out_of_the_model_picker() -> Result<()> {
        let options = model_options(
            Agent::Antigravity,
            ["low", "high"]
                .map(|level| Model {
                    provider: "antigravity".into(),
                    id: "gemini-4-neon".into(),
                    effort: Some(level.into()),
                })
                .to_vec(),
        );
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].0, "Gemini 4 Neon   ·   Google");
        let mut picker = Picker::new("Models", options);
        picker.paste("gemini-4-neon-low");
        assert!(
            matches!(picker.key(KeyCode::Enter)?,Some(Choice::Use(_,m,_)) if m.effort.is_none())
        );
        Ok(())
    }

    #[test]
    fn every_agent_can_be_selected_for_local_chat() -> Result<()> {
        for agent in [Agent::Pi, Agent::Claude, Agent::Codex, Agent::Antigravity] {
            let mut menu = Picker::agents();
            menu.paste(agent.label());
            assert!(matches!(menu.key(KeyCode::Enter)?, Some(Choice::Select(a)) if a==agent));
        }
        Ok(())
    }

    #[test]
    fn delegation_is_an_exact_command_even_with_a_skill_of_the_same_name() -> Result<()> {
        for slash in [true, false] {
            let mut menu = Picker::commands(slash, false);
            menu.options.push((
                "/delegation".into(),
                Choice::Skill("delegation".into(), "/test".into()),
            ));
            menu.paste("delegation");
            assert!(matches!(
                menu.key(KeyCode::Enter)?,
                Some(Choice::Delegation)
            ));
        }
        Ok(())
    }

    #[test]
    fn spawn_and_workers_are_chat_commands_not_skills() -> Result<()> {
        for name in ["spawn", "workers"] {
            let mut menu = Picker::commands(true, true);
            menu.options.push((
                format!("/{name}"),
                Choice::Skill(name.into(), "/test".into()),
            ));
            menu.paste(name);
            assert!(!matches!(
                menu.key(KeyCode::Enter)?,
                None | Some(Choice::Skill(..) | Choice::Literal(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn agent_choice_and_live_overview_are_distinct() -> Result<()> {
        for (text, overview) in [("agent", false), ("agents", true), ("agnts", true)] {
            let mut picker = Picker::commands(true, false);
            picker.paste(text);
            let choice = picker.key(KeyCode::Enter)?;
            if overview {
                assert!(matches!(choice, Some(Choice::Overview)));
            } else {
                assert!(matches!(choice, Some(Choice::Agents)));
            }
        }
        Ok(())
    }

    #[test]
    fn exact_commands_do_not_wait_for_catalogs_but_fuzzy_matches_do() -> Result<()> {
        let mut picker = Picker::commands(true, true);
        picker.lookup = Some(thread::spawn(|| Ok(Vec::new())));
        picker.paste("end");
        assert!(matches!(picker.key(KeyCode::Enter)?, Some(Choice::End)));
        picker.key(KeyCode::Backspace)?;
        assert!(picker.key(KeyCode::Enter)?.is_none());
        assert!(!picker.take_enter());
        Ok(())
    }

    #[test]
    fn permission_search_matches_the_mode_not_another_modes_description() -> Result<()> {
        let options = Permission::choices(Agent::Claude);
        let mut picker = Picker::permissions(Agent::Claude, Permission::Plan, options);
        picker.paste("Auto");
        assert!(matches!(
            picker.key(KeyCode::Enter)?,
            Some(Choice::SetPermission(_, Permission::Auto))
        ));
        Ok(())
    }

    #[test]
    fn permission_command_is_absent_for_pi_and_bypass_defaults_to_cancel() -> Result<()> {
        for agent in Agent::LOCAL {
            for slash in [true, false] {
                let mut menu = Picker::commands(slash, true).with_permissions(agent);
                menu.paste("permissions");
                assert_eq!(
                    menu.matches()
                        .iter()
                        .any(|(_, choice)| matches!(choice, Choice::Permissions)),
                    agent != Agent::Pi
                );
            }
        }
        let mut confirm = Picker::bypass(Agent::Codex, Permission::ReadOnly);
        confirm.paste("bypass");
        assert!(matches!(confirm.key(KeyCode::Enter)?, Some(Choice::Cancel)));
        Ok(())
    }

    #[test]
    fn exact_commands_win_skill_collisions_but_skills_win_over_fuzzy_commands() -> Result<()> {
        let mut picker = Picker::commands(true, false);
        for name in ["model", "mod"] {
            picker.options.push((
                format!("/{name}"),
                Choice::Skill(name.into(), "/test".into()),
            ));
        }
        picker.paste("model");
        assert!(matches!(picker.key(KeyCode::Enter)?, Some(Choice::Models)));
        picker.query.clear();
        picker.paste("mod");
        assert!(
            matches!(picker.key(KeyCode::Enter)?, Some(Choice::Skill(name, _)) if name == "mod")
        );
        Ok(())
    }

    #[test]
    fn slash_search_distinguishes_maestro_actions_from_native_commands() -> Result<()> {
        for (text, expected) in [("chats", true), ("CHTs", true), ("skill:review", false)] {
            let mut picker = Picker::commands(true, false);
            for c in text.chars() {
                picker.key(KeyCode::Char(c))?;
            }
            let choice = picker.key(KeyCode::Enter)?;
            if expected {
                assert!(matches!(choice, Some(Choice::Chats)));
            } else {
                assert!(matches!(choice, Some(Choice::Literal(s)) if s == "/skill:review"));
            }
        }
        Ok(())
    }
}
