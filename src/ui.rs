mod approval;
mod browser;
mod chat;
mod choices;
mod delegation;
mod draft;
mod home;
mod markdown;
mod spawn;
mod view;
mod workers;

use std::{
    io, thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use ratatui::{
    crossterm::{
        event::{
            self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
            KeyModifiers,
        },
        execute,
        terminal::{EnterAlternateScreen, enable_raw_mode},
    },
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::Line,
    widgets::{Block, Borders, List, ListItem, Paragraph},
};

use crate::{
    Session, Snapshot, history,
    managed::{self, Model, Permission, Permissions},
    plain, storage,
};
use browser::Browser;
use chat::{Chat, Completion};
use choices::{AfterTrust, Choice, Picker};
use home::Home;

fn fuzzy<T, S: AsRef<str>>(query: &str, items: impl Iterator<Item = (T, S)>) -> Vec<T> {
    use nucleo_matcher::{
        Matcher, Utf32Str,
        pattern::{AtomKind, CaseMatching, Normalization, Pattern},
    };

    if query.is_empty() {
        return items.map(|(item, _)| item).collect();
    }
    let pattern = Pattern::new(
        query,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    let mut matcher = Matcher::default();
    let mut buffer = Vec::new();
    let mut hits: Vec<_> = items
        .filter_map(|(item, label)| {
            let score = pattern.score(Utf32Str::new(label.as_ref(), &mut buffer), &mut matcher)?;
            Some((item, score))
        })
        .collect();
    hits.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    hits.into_iter().map(|(item, _)| item).collect()
}

fn row<'a>(s: &'a Session, mark: &storage::Mark, width: u16) -> Line<'a> {
    let color = match s.state.as_str() {
        "working" => Color::Green,
        "blocked" => Color::Yellow,
        "error" => Color::Red,
        _ => Color::Gray,
    };
    let star = if mark.starred {
        "★ ".yellow()
    } else {
        "  ".into()
    };
    let mut line = if width < 64 {
        let project = if s.managed_pid.is_some() {
            &s.group
        } else {
            s.cwd
                .rsplit('/')
                .find(|p| !p.is_empty() && *p != "-")
                .unwrap_or(&s.group)
        };
        Line::from(vec![
            star,
            s.agent.id().bold(),
            format!(" {} ", s.state).fg(color),
            project.cyan(),
        ])
    } else {
        Line::from(vec![
            star,
            format!("{:<13}", s.agent.label()).bold(),
            format!("{:<10}", s.state).fg(color),
            s.group.as_str().cyan(),
        ])
    };
    if width >= 64
        && let Some(model) = &s.model
    {
        line.push_span(format!("  {}", model.label()).dim());
    }
    if !mark.tags.is_empty() {
        line.push_span(format!("  [{}]", mark.tags).yellow());
    }
    if width >= 64 {
        line.push_span(format!("  {}", s.cwd).dim());
    }
    line
}

fn render_sessions(
    frame: &mut ratatui::Frame,
    tabs: Rect,
    body: Rect,
    browser: &mut Browser,
    sessions: &[Session],
    active: Option<&Session>,
) -> &'static str {
    let counts = [
        ("All", sessions.len()),
        (
            "Needs you",
            sessions.iter().filter(|s| s.state == "blocked").count(),
        ),
        (
            "Starred",
            browser.marks.iter().filter(|m| m.starred).count(),
        ),
    ];
    let mut bar = Line::default();
    for (name, count) in counts {
        if tabs.width < 42 && name != browser.scope() {
            continue;
        }
        let tab = format!(" {name} {count} ");
        bar.push_span(if name == browser.scope() {
            tab.reversed()
        } else {
            tab.dim()
        });
    }
    if !browser.query().is_empty() {
        bar.push_span(format!("  /{} · {}", browser.query(), browser.visible.len()).cyan());
    }
    frame.render_widget(bar, tabs);
    if browser.visible.is_empty() {
        let empty = if sessions.is_empty() {
            " No supported agents found."
        } else if !browser.query().is_empty() {
            " No matches. Esc clears the filter."
        } else if browser.starred_only() {
            " No stars yet. Press * on a session to star it."
        } else {
            " No agents waiting for you."
        };
        frame.render_widget(empty, body);
    } else {
        let current = active.and_then(|s| s.locate(sessions));
        let rows = List::new(browser.visible.iter().map(|&i| {
            let session = &sessions[i];
            let line = row(session, &browser.marks[i], body.width);
            if active.is_some() && body.height >= 2 {
                let marker = if current == Some(i) {
                    "● ".green()
                } else {
                    "  ".into()
                };
                let context = session
                    .model
                    .as_ref()
                    .map(Model::label)
                    .unwrap_or_else(|| session.group.clone());
                let group = Line::from(vec![marker, context.dim()]);
                ListItem::new(vec![line, group])
            } else {
                ListItem::new(line)
            }
        }));
        let rows = rows
            .highlight_symbol("› ")
            .highlight_style(Style::new().reversed());
        frame.render_stateful_widget(rows, body, &mut browser.list);
    }
    if browser.prompt().is_some() {
        " Enter apply   Esc cancel   Del clear"
    } else if active.is_some() {
        " → chat   Enter open   / find   Tab view   * star   t tags   q quit"
    } else if body.width < 76 {
        " / find  Tab view  * star  t tag  Enter open  r refresh  q quit"
    } else {
        " / search   Tab view   * star   t tags   Enter history   r refresh   q quit"
    }
}

fn render_workspace(
    frame: &mut ratatui::Frame,
    tabs: Rect,
    body: Rect,
    browser: &mut Browser,
    sessions: &[Session],
    chat: Option<&mut Chat>,
    sidebar: bool,
) -> Result<&'static str> {
    let Some(chat) = chat else {
        return Ok(render_sessions(frame, tabs, body, browser, sessions, None));
    };
    if !sidebar {
        return chat.render(frame, tabs, body, true);
    }
    if body.width < 96 {
        return Ok(render_sessions(
            frame,
            tabs,
            body,
            browser,
            sessions,
            Some(&chat.target),
        ));
    }

    let layout = Layout::horizontal([
        Constraint::Length((body.width / 3).min(40)),
        Constraint::Length(2),
        Constraint::Fill(1),
    ]);
    let [list_tabs, divider, chat_tabs] = layout.areas(tabs);
    let [list, gap, history] = layout.areas(body);
    let border = Block::default().borders(Borders::LEFT);
    frame.render_widget(border.cyan(), divider.union(gap));
    chat.render(frame, chat_tabs, history, false)?;
    let list_help = render_sessions(
        frame,
        list_tabs,
        list,
        browser,
        sessions,
        Some(&chat.target),
    );
    Ok(list_help)
}

fn directory_title(title: &str, path: &str, width: u16) -> String {
    use unicode_width::UnicodeWidthStr;

    let full = format!(" {title} · {path}");
    if full.width() <= usize::from(width) {
        return full;
    }
    let leaf = path
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path);
    let compact = format!(" {title} · {leaf}");
    if compact.width() <= usize::from(width) {
        compact
    } else {
        format!(" {leaf}")
    }
}

fn prompt(frame: &mut ratatui::Frame, area: Rect, label: &str, input: &str) {
    if area.is_empty() {
        return;
    }
    let line = Line::from(vec![label.cyan().bold(), input.into()]);
    let end = u16::try_from(line.width()).unwrap_or(u16::MAX);
    let offset = end.saturating_sub(area.width - 1);
    frame.render_widget(Paragraph::new(line).scroll((0, offset)), area);
    frame.set_cursor_position((area.x + end - offset, area.y));
}

pub fn run(mut snapshot: Snapshot, host: Option<&str>) -> io::Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = execute!(io::stdout(), EnableBracketedPaste)
        .and_then(|_| browse(&mut terminal, &mut snapshot, host).map_err(io::Error::other));
    let restore = execute!(io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result.and(restore)
}

fn suspend(terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
    use nix::sys::signal::{Signal, raise};

    terminal.show_cursor()?;
    execute!(io::stdout(), DisableBracketedPaste)?;
    ratatui::try_restore()?;
    // Only suspend the UI, never the workers or the shell's process group.
    raise(Signal::SIGTSTP)?;
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    // Redraw at the current size without waiting for a cursor-position reply.
    terminal.resize(terminal.size()?.into())?;
    Ok(())
}

struct Refresh {
    snapshot: Snapshot,
    history: Result<Option<history::Update>>,
    workers: Result<Vec<managed::workers::Worker>>,
}

fn refresh(host: Option<String>, chat: Option<&Chat>) -> thread::JoinHandle<Result<Refresh>> {
    let target = chat.map(|c| {
        (
            c.target.clone(),
            c.view.as_ref().and_then(|v| v.history.revision),
            c.view.as_ref().map_or(0, |v| v.history.len),
        )
    });
    thread::spawn(move || {
        let snapshot = crate::discover(host.as_deref())?;
        let mut workers = Ok(Vec::new());
        let history = if let Some((s, revision, from)) = target
            && s.locate(&snapshot.sessions).is_some()
            && let Some(id) = &s.conversation_id
        {
            workers = managed::workers::load(&s, &snapshot.sessions);
            if s.agent == crate::Agent::Antigravity {
                managed::transcript(&s, from).map(|records| {
                    (!records.is_empty()).then_some(history::Update::Append { from, records })
                })
            } else {
                history::refresh(s.agent, id, &s.cwd, revision)
                    .map(|h| h.map(history::Update::Snapshot))
            }
        } else {
            Ok(None)
        };
        Ok(Refresh {
            snapshot,
            history,
            workers,
        })
    })
}

fn open(host: Option<String>, target: Session, model: Option<Model>) -> Result<(Snapshot, Chat)> {
    if let Some(model) = &model
        && !target.model.as_ref().is_some_and(|m| model.accepts(m))
    {
        let outcome = managed::submit(&target, managed::Action::SetModel(model.clone()))?;
        anyhow::ensure!(
            matches!(outcome, managed::Outcome::Selected(_)),
            "Model unavailable. No prompt sent. Use /model or inspect /chats."
        );
    }
    let snapshot = crate::discover(host.as_deref())?;
    let i = target
        .locate(&snapshot.sessions)
        .context("Selection changed or exited. Select again.")?;
    anyhow::ensure!(
        model.as_ref().is_none_or(|requested| snapshot.sessions[i]
            .model
            .as_ref()
            .is_some_and(|m| requested.accepts(m))),
        "Agent model changed. No prompt sent."
    );
    anyhow::ensure!(
        model.is_none() || snapshot.sessions[i].permissions == target.permissions,
        "Permissions changed during launch. No prompt sent. Check /agents."
    );
    let chat = Chat::open(
        snapshot.sessions[i].clone(),
        host.as_deref(),
        &snapshot.sessions,
    )?;
    Ok((snapshot, chat))
}

fn inspect_child(parent: &Session, worker: &str) -> Result<Chat> {
    let mut target = managed::workers::target(parent, worker)?;
    let snapshot = crate::discover(None)?;
    if let Some(i) = target.locate(&snapshot.sessions) {
        target = snapshot.sessions[i].clone();
    } else {
        target.state = "saved".into();
        target.managed_pid = None;
    }
    let mut child = Chat::open(target, None, &snapshot.sessions)?;
    child.editing = false;
    Ok(child)
}

fn browse(
    terminal: &mut ratatui::DefaultTerminal,
    snapshot: &mut Snapshot,
    host: Option<&str>,
) -> Result<()> {
    let mut browser = Browser::new(storage::state()?, &snapshot.sessions)?;
    let mut chat: Option<Chat> = None;
    let local = host.is_none();
    let mut sidebar = !local;
    let cwd = crate::project::resolve(&std::env::current_dir()?)?;
    let mut home = Home::new(cwd.clone())?;
    let mut picker: Option<Picker> = None;
    let mut delegation: Option<delegation::Editor> = None;
    let mut spawn: Option<spawn::Editor> = None;
    let mut options: Option<thread::JoinHandle<Result<spawn::Editor>>> = None;
    let mut task_job: Option<thread::JoinHandle<Result<String>>> = None;
    let mut workers: Option<workers::Panel> = None;
    let mut inspecting: Option<thread::JoinHandle<Result<Chat>>> = None;
    let mut parent: Option<Chat> = None;
    let mut review: Option<approval::Panel> = None;
    let mut deciding: Option<thread::JoinHandle<Result<managed::Outcome>>> = None;
    let mut approvals = std::collections::HashMap::<String, managed::ClaudeWorkspace>::new();
    let mut loading: Option<thread::JoinHandle<Result<(Snapshot, Chat)>>> = None;
    let mut updating: Option<thread::JoinHandle<Result<Refresh>>> = None;
    let mut stopping: Option<thread::JoinHandle<Result<Box<Session>>>> = None;
    let mut next = Instant::now();
    let mut launching = false;
    let mut confirm = false;
    let mut quit_until: Option<Instant> = None;
    let mut notice = String::new();
    let label = plain(host.unwrap_or("local"));
    'browse: loop {
        quit_until = quit_until.filter(|deadline| Instant::now() < *deadline);
        if let Some(p) = &mut picker {
            let current = match (&delegation, &chat) {
                (Some(editor), _) => editor.child_model().map(|(_, m)| m),
                (_, Some(c)) => c.target.model.as_ref(),
                _ => home.model.as_ref(),
            };
            if let Err(e) = p.finish(current) {
                notice = format!(" {}", plain(&e.to_string()));
                picker = None;
            }
        }
        if let Some(job) = options.take_if(|job| job.is_finished()) {
            match job
                .join()
                .map_err(|_| io::Error::other("Task lookup failed"))?
            {
                Ok(editor) => spawn = Some(editor),
                Err(e) => notice = format!(" {}", plain(&e.to_string())),
            }
        }
        if let Some(job) = task_job.take_if(|job| job.is_finished()) {
            notice = match job.join() {
                Ok(Ok(message)) => message,
                _ => " Task request unconfirmed. Check /workers before trying again.".into(),
            };
            next = Instant::now();
        }
        if let Some(job) = inspecting.take_if(|job| job.is_finished()) {
            match job
                .join()
                .map_err(|_| io::Error::other("Task inspection failed"))?
            {
                Ok(child) => {
                    updating = None;
                    parent = chat.replace(child);
                    next = Instant::now();
                }
                Err(e) => notice = format!(" {}", plain(&e.to_string())),
            }
        }
        if let Some(job) = stopping.take_if(|job| job.is_finished()) {
            match job
                .join()
                .map_err(|_| io::Error::other("Stop worker failed"))?
            {
                Ok(target) => {
                    notice = format!(
                        " Stopped {} · {}. {}",
                        target.agent.label(),
                        target.group,
                        target.agent.stopped_note()
                    );
                    snapshot.sessions.retain(|s| !target.same_target(s));
                    browser.reload(&snapshot.sessions, None)?;
                    if let Some(c) = &mut chat
                        && c.target.same_target(&target)
                    {
                        if c.has_draft() {
                            c.refresh(&snapshot.sessions, Ok(None), Ok(Vec::new()))?;
                            notice.push_str(" Unsent draft still open.");
                        } else {
                            chat = None;
                            home.editing = true;
                        }
                    }
                }
                Err(e) => notice = format!(" {}", plain(&e.to_string())),
            }
            next = Instant::now();
        }
        if let Some(job) = loading.take_if(|job| job.is_finished()) {
            quit_until = None;
            match job
                .join()
                .map_err(|_| io::Error::other("Open worker failed"))?
            {
                Ok((fresh, mut opened)) => {
                    home.clear_bypass()?;
                    if launching {
                        home.delegation = None;
                    }
                    if launching
                        && !sidebar
                        && let Err(e) = opened.first_prompt(&mut home.draft)
                    {
                        notice = format!(" {}", plain(&e.to_string()));
                        launching = false;
                        continue;
                    }
                    if launching {
                        browser.reset_filters();
                    }
                    browser.reload(&fresh.sessions, opened.target.locate(&fresh.sessions))?;
                    *snapshot = fresh;
                    chat = Some(opened);
                    sidebar = false;
                }
                Err(e) => match e.downcast::<managed::ClaudeWorkspace>() {
                    Ok(workspace) => picker = Some(Picker::trust(workspace, AfterTrust::Draft)),
                    Err(e) => {
                        home.clear_bypass()?;
                        if launching {
                            home.delegation = None;
                        }
                        notice = format!(" {}", plain(&e.to_string()));
                    }
                },
            }
            launching = false;
        }
        if let Some(c) = &mut chat {
            let previous = c.target.model.clone();
            match c.finish() {
                Ok(Some(Completion::Ended)) => {
                    notice = match (&c.view, &c.target.conversation_id) {
                        (Some(view), _) if view.history.len == 0 => " Chat ended.".into(),
                        (Some(_), Some(id)) if c.target.cwd == cwd => {
                            format!(
                                " Chat ended. History: ma show --agent {} {id}",
                                c.target.agent.id()
                            )
                        }
                        (Some(_), Some(id)) => format!(" Chat ended. Saved chat: {id}"),
                        _ => " Chat ended.".into(),
                    };
                    snapshot.sessions.retain(|s| !c.target.same_target(s));
                    browser.reload(&snapshot.sessions, None)?;
                    chat = None;
                    home.editing = true;
                    next = Instant::now();
                }
                Ok(Some(Completion::Permission(mode))) => {
                    home.set_permission(mode, Some(&c.target))?;
                    notice = format!(" Permissions: {}", mode.label(c.target.agent));
                    next = Instant::now();
                }
                Ok(Some(Completion::Selected(requested))) => {
                    let actual = c.target.model.as_ref().context("Unconfirmed selection")?;
                    home.choose(c.target.agent, requested, Some(&c.target.cwd))?;
                    notice = if previous.as_ref().is_some_and(|m| m.same_model(actual))
                        && let Some(level) = actual.effort_label()
                    {
                        format!(" Effort: {level} · next turn")
                    } else {
                        format!(" Model: {} · next turn", actual.label())
                    };
                    next = Instant::now();
                }
                Ok(Some(Completion::Notice(message))) => {
                    notice = message.into();
                    next = Instant::now();
                }
                Err(e) => notice = format!(" {}", plain(&e.to_string())),
                Ok(None) => {}
            }
        }
        if let Some(job) = updating.take_if(|job| job.is_finished()) {
            let result = job
                .join()
                .map_err(|_| io::Error::other("Refresh worker failed"))?;
            if browser.prompt().is_none() {
                match result {
                    Ok(Refresh {
                        snapshot: fresh,
                        history,
                        workers,
                    }) => {
                        let selected = if sidebar || chat.is_none() {
                            browser.selected(&snapshot.sessions)
                        } else {
                            chat.as_ref().map(|c| &c.target)
                        };
                        let index = selected.and_then(|s| s.locate(&fresh.sessions));
                        browser.reload(&fresh.sessions, index)?;
                        if let Some(c) = &mut chat
                            && let Err(e) = c.refresh(&fresh.sessions, history, workers)
                        {
                            notice = format!(" {}", plain(&e.to_string()));
                        }
                        *snapshot = fresh;
                    }
                    Err(e) => notice = format!(" Stale snapshot: {}", plain(&e.to_string())),
                }
            }
        }
        if let Some(c) = &mut chat {
            match c.update_live() {
                Ok(true) => next = Instant::now(),
                Ok(false) => {}
                Err(_) => {
                    notice = " Live updates disconnected. Reopen the chat to reconnect.".into();
                    next = Instant::now();
                }
            }
        }
        if let Some(panel) = &mut review {
            panel.refresh(chat.as_ref().and_then(Chat::ticket));
        }
        if let Some(job) = deciding.take_if(|job| job.is_finished()) {
            notice = match job.join() {
                Ok(Ok(managed::Outcome::Accepted)) => " Decision sent.",
                Ok(Ok(managed::Outcome::Rejected)) => " Request expired or already answered.",
                Ok(Err(_)) => " Decision not sent. Check the target.",
                _ => " Decision delivery unknown. Check the chat.",
            }
            .into();
            next = Instant::now();
        }
        let refresh_enabled = (sidebar || chat.is_some())
            && updating.is_none()
            && stopping.is_none()
            && loading.is_none()
            && browser.prompt().is_none()
            && !chat.as_ref().is_some_and(Chat::pending);
        if Instant::now() >= next && refresh_enabled {
            updating = Some(refresh(host.map(str::to_owned), chat.as_ref()));
            next = Instant::now() + Duration::from_secs(2);
        }
        let sessions = &snapshot.sessions;
        terminal.draw(|frame| {
            let [header, tabs, body, detail, footer] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .areas(frame.area());
            let working = sessions.iter().filter(|s| s.state == "working").count();
            let count = sessions.len();
            let header = if !sidebar && chat.is_some() && count > 1 {
                let badge = if header.width >= 60 {
                    format!(" /agents · {count} live · {working} working ")
                } else {
                    format!(" {count} live ")
                };
                let [left, right] = Layout::horizontal([
                    Constraint::Fill(1),
                    Constraint::Length(badge.chars().count() as u16),
                ])
                .areas(header);
                frame.render_widget(badge.cyan().reversed(), right);
                left
            } else {
                header
            };
            let mut title = if !sidebar {
                match &chat {
                    Some(c) if header.width < 52 => format!(" {}", c.target.group),
                    Some(c) => {
                        format!(" Maestro · {}   {label} · {}", c.target.group, c.target.cwd)
                    }
                    None => {
                        let name = if header.width < 52 {
                            "New chat"
                        } else {
                            "Maestro · New chat"
                        };
                        directory_title(&format!("{name} · {label}"), &home.cwd, header.width)
                    }
                }
            } else {
                let noun = if count == 1 { "agent" } else { "agents" };
                format!(" {count} {noun} · {working} working · {label}")
            };
            if !local {
                title.push_str("  /  read-only");
            } else if sidebar && loading.is_none() && !confirm && browser.prompt().is_none() {
                title.push_str("  /  K stop   n new Pi");
            }
            frame.render_widget(Line::from(title).cyan().bold(), header);
            let help = if let Some(panel) = &mut review
                && let Some(chat) = &mut chat
            {
                let area = panel.area(body);
                let above = Rect {
                    height: area.y - body.y,
                    ..body
                };
                if let Err(e) = chat.render(frame, tabs, above, false) {
                    notice = format!(" {}", plain(&e.to_string()));
                }
                panel.render(frame, &chat.target, area)
            } else if let Some(picker) = &picker {
                picker.render(frame, tabs, body, detail);
                picker.help()
            } else if options.is_some() || inspecting.is_some() {
                frame.render_widget(" Opening task…".dim(), body);
                " Esc cancel"
            } else if let Some(editor) = &spawn {
                editor.render(frame, tabs, body, detail)
            } else if parent.is_some() {
                if let Err(e) = chat.as_mut().unwrap().render(frame, tabs, body, true) {
                    notice = format!(" {}", plain(&e.to_string()));
                }
                " Esc back to parent   Ctrl+G review   ↑↓ scroll   d diff"
            } else if let Some(panel) = &workers {
                panel.render(frame, tabs, body, chat.as_ref().unwrap().children())
            } else if let Some(editor) = &delegation {
                editor.render(frame, tabs, body, detail)
            } else if confirm {
                frame.render_widget(
                    directory_title("Start Pi here?", &home.cwd, body.width),
                    body,
                );
                " Enter start   Esc cancel"
            } else if loading.is_some() {
                if launching {
                    frame.render_widget(" Starting local agent…", body);
                    " Ctrl+C twice to quit · agent may keep running"
                } else {
                    frame.render_widget(" Opening history…", body);
                    " Esc back   q quit"
                }
            } else if !sidebar && chat.is_none() {
                home.render(frame, tabs, body)
            } else {
                render_workspace(
                    frame,
                    tabs,
                    body,
                    &mut browser,
                    sessions,
                    chat.as_mut(),
                    sidebar,
                )
                .unwrap_or_else(|e| {
                    notice = format!(" {}", plain(&e.to_string()));
                    " Esc back"
                })
            };
            if stopping.is_some() {
                frame.render_widget(" Stopping worker…".yellow(), detail);
            } else if deciding.is_some() {
                frame.render_widget(" Sending decision…".yellow(), detail);
            } else if quit_until.is_some() {
                frame.render_widget(" Press Ctrl+C again to quit.".yellow(), detail);
            } else if task_job.is_some() && review.is_none() {
                frame.render_widget(" Task request pending…".yellow(), detail);
            } else if !notice.is_empty() {
                frame.render_widget(notice.as_str().yellow(), detail);
            } else if picker.is_none()
                && let Some((label, input)) = browser.prompt()
            {
                prompt(frame, detail, label, input);
            } else if picker.is_none()
                && sidebar
                && !confirm
                && loading.is_none()
                && let Some(session) = browser.selected(sessions)
            {
                let context = session
                    .model
                    .as_ref()
                    .map(Model::label)
                    .unwrap_or_else(|| session.group.clone());
                frame.render_widget(format!(" {context}  {}", session.cwd).dim(), detail);
            }
            let mut hints = Line::from(help);
            if sidebar && snapshot.skipped > 0 {
                hints.push_span(format!("  {} skipped", snapshot.skipped).yellow());
            }
            frame.render_widget(hints, footer);
        })?;

        let choose = picker.as_mut().is_some_and(Picker::take_enter);
        while !choose && !event::poll(Duration::from_millis(50))? {
            if review.as_ref().is_some_and(approval::Panel::ready)
                || deciding.as_ref().is_some_and(|job| job.is_finished())
                || options.as_ref().is_some_and(|job| job.is_finished())
                || inspecting.as_ref().is_some_and(|job| job.is_finished())
                || task_job.as_ref().is_some_and(|job| job.is_finished())
                || stopping.as_ref().is_some_and(|job| job.is_finished())
                || loading.as_ref().is_some_and(|job| job.is_finished())
                || updating.as_ref().is_some_and(|job| job.is_finished())
                || chat.as_ref().is_some_and(Chat::pending)
                || chat.as_mut().is_some_and(Chat::live_ready)
                || picker.as_ref().is_some_and(Picker::ready)
                || quit_until.is_some_and(|deadline| Instant::now() >= deadline)
                || (Instant::now() >= next && refresh_enabled)
            {
                continue 'browse;
            }
        }
        let input = if choose {
            Event::Key(KeyCode::Enter.into())
        } else {
            event::read()?
        };
        if stopping.is_some() || deciding.is_some() {
            continue;
        }
        let mut key = match input {
            Event::Paste(_) if review.is_some() => continue,
            Event::Paste(text) => {
                quit_until = None;
                notice.clear();
                if let Some(p) = &mut picker {
                    p.paste(&text);
                } else if let Some(editor) = &mut spawn {
                    editor.paste(&text);
                } else if delegation.is_none()
                    && !sidebar
                    && loading.is_none()
                    && options.is_none()
                    && workers.is_none()
                    && parent.is_none()
                {
                    if let Some(c) = &mut chat {
                        c.paste(&text);
                    } else if home.editing {
                        home.draft.insert(&text);
                    }
                }
                continue;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => key,
            _ => continue,
        };
        notice.clear();
        let editing = if sidebar {
            browser.prompt().is_some()
        } else {
            chat.as_ref().map_or(home.editing, |c| c.editing)
        };
        let empty = chat
            .as_ref()
            .map_or(home.draft.text.is_empty(), Chat::empty_composer);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let quit_armed = quit_until
            .take()
            .is_some_and(|deadline| Instant::now() < deadline);
        if ctrl && key.code == KeyCode::Char('z') {
            if key.kind == KeyEventKind::Press {
                suspend(terminal)?;
                next = Instant::now();
            }
            continue;
        }
        if let Some(panel) = &mut review {
            if key.code == KeyCode::Esc || ctrl && key.code == KeyCode::Char('c') {
                review = None;
            } else if key.kind == KeyEventKind::Press {
                match panel.key(key.code) {
                    Ok(Some(action)) => {
                        let target = chat.as_ref().unwrap().target.clone();
                        review = None;
                        deciding = Some(thread::spawn(move || managed::submit(&target, action)));
                    }
                    Ok(None) => {}
                    Err(e) => notice = format!(" {e}"),
                }
            }
            continue;
        }
        if ctrl && key.code == KeyCode::Char('c') {
            if key.kind == KeyEventKind::Repeat {
                continue;
            }
            if picker.is_some()
                || delegation.is_some()
                || spawn.is_some()
                || options.is_some()
                || workers.is_some()
                || parent.is_some()
                || confirm
                || (loading.is_some() && !launching)
                || (sidebar && !launching && (local || editing || !browser.query().is_empty()))
            {
                key.code = KeyCode::Esc;
            } else {
                let handled = match &mut chat {
                    _ if launching || sidebar => None,
                    Some(c) => c.ctrl_c(),
                    None if home.editing => home.draft.ctrl_c(),
                    None => None,
                };
                if let Some(message) = handled {
                    notice = message.into();
                } else if quit_armed {
                    break;
                } else {
                    quit_until = Some(Instant::now() + Duration::from_secs(2));
                }
                continue;
            }
        }
        if options.is_some() || inspecting.is_some() {
            if key.code == KeyCode::Esc {
                options = None;
                inspecting = None;
            }
            continue;
        }
        if parent.is_some() && !(ctrl && key.code == KeyCode::Char('g')) {
            let child = chat.as_mut().unwrap();
            match key.code {
                KeyCode::Esc => {
                    child.save()?;
                    chat = parent.take();
                    workers = None;
                    updating = None;
                    next = Instant::now();
                }
                KeyCode::Char('i' | 'x') => {}
                _ => {
                    if let Err(e) = child.key(key) {
                        notice = format!(" {e}");
                    }
                }
            }
            continue;
        }
        match key.code {
            KeyCode::Esc if picker.is_some() => picker = None,
            code if picker.is_some() => {
                let choice = match picker.as_mut().unwrap().key(code) {
                    Ok(Some(choice)) => choice,
                    Ok(None) => continue,
                    Err(e) => {
                        notice = format!(" {e}");
                        continue;
                    }
                };
                picker = None;
                match choice {
                    Choice::Chats | Choice::Overview => {
                        if chat.is_none() {
                            home.save()?;
                        }
                        if matches!(choice, Choice::Overview) {
                            browser.reset_filters();
                            browser.reload(
                                sessions,
                                chat.as_ref().and_then(|c| c.target.locate(sessions)),
                            )?;
                        }
                        sidebar = true;
                        next = Instant::now();
                    }
                    Choice::Projects => {
                        let current = chat.as_ref().map_or(&home.cwd, |c| &c.target.cwd);
                        picker = Some(Picker::projects(current.clone()));
                    }
                    Choice::Directory(path) => {
                        let saved = match &mut chat {
                            Some(c) => c.save(),
                            None => home.save(),
                        };
                        match saved.and_then(|_| Home::new(path)) {
                            Ok(draft) => {
                                home = draft;
                                chat = None;
                                updating = None;
                            }
                            Err(e) => notice = format!(" {}", plain(&e.to_string())),
                        }
                    }
                    Choice::Cancel => {}
                    Choice::Trust(workspace, next) => {
                        if workspace.cwd != home.cwd || chat.is_some() {
                            notice = " Project changed. Select again.".into();
                            continue;
                        }
                        approvals.insert(home.cwd.clone(), *workspace.clone());
                        let approval = Some(*workspace);
                        match next {
                            AfterTrust::Models => {
                                picker = Some(Picker::models(
                                    crate::Agent::Claude,
                                    None,
                                    home.cwd.clone(),
                                    approval,
                                ))
                            }
                            AfterTrust::Effort => {
                                let model = match &delegation {
                                    Some(editor) => editor.child_model().map(|(_, m)| m),
                                    None => home.model.as_ref(),
                                };
                                if let Some(model) = model {
                                    picker = Some(Picker::efforts(
                                        crate::Agent::Claude,
                                        None,
                                        home.cwd.clone(),
                                        approval,
                                        model.clone(),
                                    ));
                                }
                            }
                            AfterTrust::Skills => {
                                picker = Some(Picker::commands(false, false).with_skills(
                                    home.agent,
                                    None,
                                    home.cwd.clone(),
                                    true,
                                    approval,
                                ))
                            }
                            AfterTrust::Draft => {
                                notice =
                                    " Project approved for this run. Press Enter to send.".into()
                            }
                        }
                    }
                    Choice::Kill => {
                        if let Some(c) = &chat {
                            picker = Some(Picker::confirm_kill(&c.target));
                        }
                    }
                    Choice::ConfirmKill(target) => {
                        if let Some(c) = &mut chat
                            && c.target.same_target(&target)
                        {
                            if c.pending() {
                                notice = " Waiting for acknowledgement…".into();
                                continue;
                            }
                            if let Err(e) = c.save() {
                                notice = format!(" {}", plain(&e.to_string()));
                                continue;
                            }
                        }
                        updating = None;
                        stopping = Some(thread::spawn(move || {
                            managed::stop(&target)?;
                            Ok(target)
                        }));
                    }
                    Choice::End => {
                        let Some(c) = &chat else { continue };
                        match c.check_end() {
                            Ok(results) => {
                                picker = Some(Picker::confirm_end(c.target.agent, results))
                            }
                            Err(e) => notice = format!(" {e}"),
                        }
                    }
                    Choice::ConfirmEnd(results) => {
                        updating = None;
                        if let Some(c) = &mut chat
                            && let Err(e) = c.end(results)
                        {
                            notice = format!(" {}", plain(&e.to_string()));
                        }
                    }
                    Choice::Spawn => {
                        let Some(c) = &chat else { continue };
                        if c.idle() && task_job.is_none() {
                            let target = c.target.clone();
                            options =
                                Some(thread::spawn(move || spawn::Editor::open(target, None)));
                        } else {
                            notice = " Wait for the parent to be idle before /spawn.".into();
                        }
                    }
                    Choice::Child(agent) => {
                        if let Some(editor) = &mut spawn {
                            editor.select(agent);
                        }
                    }
                    Choice::Workers => {
                        workers = chat
                            .as_ref()
                            .and_then(|c| workers::Panel::open(c.children()));
                        if workers.is_none() {
                            notice = " No workers in this chat.".into();
                        }
                    }
                    Choice::CancelTask(child) => {
                        workers = None;
                        task_job = Some(thread::spawn(move || {
                            Ok(match managed::submit(&child, managed::Action::Abort)? {
                                managed::Outcome::Accepted => {
                                    " Cancellation requested. Check Workers."
                                }
                                managed::Outcome::Rejected => " Task no longer running.",
                                _ => " Cancellation unconfirmed. Check Workers.",
                            }
                            .into())
                        }));
                    }
                    Choice::Delegation if local && chat.is_none() => {
                        delegation = Some(delegation::Editor::new(&home));
                    }
                    Choice::Delegation => {
                        notice = " Use /new to configure delegation before starting a chat.".into();
                    }
                    Choice::New => {
                        home.delegation = None;
                        home.clear_bypass()?;
                        if let Some(mut c) = chat.take() {
                            c.save()?;
                        }
                        home.editing = true;
                    }
                    Choice::Agents if chat.is_none() => picker = Some(Picker::agents()),
                    Choice::Agents => {
                        notice = " Use /new to change agent without transferring this conversation."
                            .into()
                    }
                    Choice::Models | Choice::Effort | Choice::Permissions
                        if chat
                            .as_ref()
                            .is_some_and(|c| c.target.managed_pid.is_none()) =>
                    {
                        notice = " Read-only conversation.".into()
                    }
                    Choice::Select(agent) => {
                        picker = Some(Picker::models(
                            agent,
                            None,
                            home.cwd.clone(),
                            approvals.get(&home.cwd).cloned(),
                        ))
                    }
                    Choice::Permissions => {
                        let (agent, modes) = match &chat {
                            Some(c) => (c.target.agent, c.target.permissions.clone()),
                            None => (
                                home.agent,
                                Some(Permissions::draft(home.agent, home.permission)),
                            ),
                        };
                        if let Some(modes) = modes.filter(|m| !m.choices.is_empty()) {
                            picker =
                                Some(Picker::permissions(agent, modes.current, &modes.choices));
                        } else {
                            notice = " Cannot verify agent permissions.".into();
                        }
                    }
                    Choice::SetPermission(expected, Permission::Bypass) => {
                        let agent = chat.as_ref().map_or(home.agent, |c| c.target.agent);
                        picker = Some(Picker::bypass(agent, expected));
                    }
                    Choice::SetPermission(..) | Choice::ConfirmBypass(_) => {
                        let (expected, mode) = match choice {
                            Choice::SetPermission(expected, mode) => (expected, mode),
                            Choice::ConfirmBypass(expected) => (expected, Permission::Bypass),
                            _ => unreachable!(),
                        };
                        if let Some(c) = &mut chat {
                            updating = None;
                            if let Err(e) = c.set_permission(expected, mode) {
                                notice = format!(" {e}");
                            }
                        } else if expected == home.permission {
                            home.set_permission(mode, None)?;
                            notice = format!(" Permissions: {}", mode.label(home.agent));
                        } else {
                            notice = " Permissions changed. Select again.".into();
                        }
                    }
                    Choice::Models => {
                        picker = Some(Picker::models(
                            chat.as_ref().map_or(home.agent, |c| c.target.agent),
                            chat.as_ref().map(|c| c.target.clone()),
                            home.cwd.clone(),
                            approvals.get(&home.cwd).cloned(),
                        ))
                    }
                    Choice::Effort => {
                        let (agent, current) = match &chat {
                            Some(c) => (c.target.agent, &c.target.model),
                            None => (home.agent, &home.model),
                        };
                        if let Some(current) = current {
                            picker = Some(Picker::efforts(
                                agent,
                                chat.as_ref().map(|c| c.target.clone()),
                                home.cwd.clone(),
                                approvals.get(&home.cwd).cloned(),
                                current.clone(),
                            ));
                        } else {
                            notice = " Choose a model first with /model.".into();
                        }
                    }
                    Choice::Use(..) | Choice::Level(..) => {
                        let (agent, model) = match choice {
                            Choice::Use(agent, mut model, _) => {
                                let cwd = chat.as_ref().map_or(&home.cwd, |c| &c.target.cwd);
                                if delegation.is_none() {
                                    home::restore_effort(cwd, agent, &mut model)?;
                                }
                                (agent, model)
                            }
                            Choice::Level(expected, model) => {
                                let current = match (&delegation, &chat) {
                                    (Some(editor), _) => editor.child_model(),
                                    (_, Some(c)) => {
                                        c.target.model.as_ref().map(|m| (c.target.agent, m))
                                    }
                                    _ => home.model.as_ref().map(|m| (home.agent, m)),
                                };
                                let Some((agent, _)) = current.filter(|(_, m)| *m == &expected)
                                else {
                                    notice = " Model or effort changed. Select again.".into();
                                    continue;
                                };
                                (agent, model)
                            }
                            _ => unreachable!(),
                        };

                        if let Some(editor) = &mut delegation {
                            editor.set_model(agent, model);
                        } else if let Some(c) = &mut chat {
                            updating = None;
                            if let Err(e) = c.switch(model) {
                                notice = format!(" {e}");
                            }
                        } else {
                            home.choose(agent, model, None)?;
                            home.editing = true;
                        }
                    }
                    Choice::Skill(name, path) => {
                        if let Some(c) = &mut chat {
                            c.select_skill(name, path);
                        } else {
                            home.draft.select_skill(name, path);
                        }
                    }
                    Choice::ToggleFile(path) => {
                        if let Some(editor) = &mut spawn {
                            editor.toggle(path);
                        } else if let Some(editor) = &mut delegation {
                            editor.toggle_file(path);
                        }
                    }
                    Choice::Literal(text) => {
                        if let Some(c) = &mut chat {
                            c.paste(&text);
                        } else {
                            home.draft.insert(&text);
                        }
                    }
                }
            }
            KeyCode::Esc if spawn.is_some() => spawn = None,
            code if spawn.is_some() => {
                let editor = spawn.as_mut().unwrap();
                if code == KeyCode::Enter && key.kind == KeyEventKind::Press {
                    match editor.assignment() {
                        Ok(task) => {
                            let target = editor.parent.clone();
                            spawn = None;
                            task_job = Some(thread::spawn(move || managed::spawn(&target, task)));
                        }
                        Err(e) => notice = format!(" {e}"),
                    }
                } else {
                    match editor.key(key) {
                        Ok(menu) => picker = menu,
                        Err(e) => notice = format!(" {e}"),
                    }
                }
            }
            KeyCode::Esc if workers.is_some() => workers = None,
            code if workers.is_some() && parent.is_none() => {
                use managed::workers::Activity;
                let c = chat.as_ref().unwrap();
                let panel = workers.as_mut().unwrap();
                if matches!(code, KeyCode::Up | KeyCode::Down) {
                    panel.navigate(c.children(), code == KeyCode::Down);
                    continue;
                }
                let Some(child) = panel.selected(c.children()) else {
                    notice = " Worker no longer available.".into();
                    continue;
                };
                let target = c.target.clone();
                let id = child.id.clone();
                match code {
                    KeyCode::Enter => {
                        inspecting = Some(thread::spawn(move || inspect_child(&target, &id)));
                    }
                    KeyCode::Char('x') if matches!(child.activity, Activity::Working | Activity::Blocked) => {
                        match managed::workers::target(&target, &id) {
                            Ok(child) => picker = Some(Picker::cancel_task(child)),
                            Err(e) => notice = format!(" {e}"),
                        }
                    }
                    KeyCode::Char('r') if c.idle() && matches!(child.activity, Activity::Cancelled | Activity::Failed | Activity::Incomplete) => {
                        workers = None;
                        options = Some(thread::spawn(move || spawn::Editor::open(target, Some(id))));
                    }
                    KeyCode::Char('x') => notice = " Only active tasks can be cancelled.".into(),
                    KeyCode::Char('r') => notice = " Retry requires confirmed delivery of a failed, cancelled or incomplete task.".into(),
                    _ => {}
                }
            }
            KeyCode::Esc if delegation.is_some() => delegation = None,
            code if delegation.is_some() => {
                let editor = delegation.as_mut().unwrap();
                if code == KeyCode::Enter {
                    match editor.save() {
                        Ok(scope) => {
                            notice = if scope.is_some() {
                                " Delegation enabled for this chat."
                            } else {
                                " Delegation off."
                            }
                            .into();
                            home.delegation = scope;
                            delegation = None;
                        }
                        Err(e) => notice = format!(" {e}"),
                    }
                } else {
                    match editor.key(code, approvals.get(&home.cwd).cloned()) {
                        Ok(menu) => picker = menu,
                        Err(e) => notice = format!(" {e}"),
                    }
                }
            }
            KeyCode::Char('q') if !editing => break,
            KeyCode::Esc if loading.is_some() && !launching => loading = None,
            _ if loading.is_some() => continue,
            KeyCode::Esc if confirm => confirm = false,
            _ if confirm && key.code != KeyCode::Enter => continue,
            KeyCode::Char('g') if ctrl && !sidebar => {
                if let Some(c) = &chat
                    && let Some(ticket) = c.ticket()
                {
                    review = Some(approval::Panel::open(c.target.clone(), ticket.into()));
                } else {
                    notice = " No pending request.".into();
                }
            }
            _ if task_job.is_some() => continue,
            KeyCode::Char('@')
                if !sidebar
                    && editing
                    && !ctrl
                    && chat
                        .as_ref()
                        .map_or_else(|| home.draft.can_mention(), Chat::can_mention) =>
            {
                let cwd = chat.as_ref().map_or(&home.cwd, |c| &c.target.cwd);
                picker = Some(Picker::files(cwd.clone()));
            }
            KeyCode::Char('p' | '/' | '$')
                if !sidebar
                    && ((ctrl && key.code == KeyCode::Char('p'))
                        || (key.code == KeyCode::Char('/') && (!editing || empty))
                        || (key.code == KeyCode::Char('$') && editing && empty)) =>
            {
                if chat
                    .as_ref()
                    .is_some_and(|c| c.pending() && c.ticket().is_none())
                {
                    notice = " Waiting for acknowledgement…".into();
                } else {
                    let slash = editing && key.code == KeyCode::Char('/');
                    let only = key.code == KeyCode::Char('$');
                    let target = chat.as_ref().map(|c| c.target.clone());
                    let mut menu = Picker::commands(
                        slash,
                        target.as_ref().is_some_and(|s| s.managed_pid.is_some()),
                    );
                    if target.as_ref().is_none_or(|s| s.managed_pid.is_some()) {
                        menu =
                            menu.with_permissions(target.as_ref().map_or(home.agent, |s| s.agent));
                    }
                    if slash || only {
                        menu = menu.with_skills(
                            home.agent,
                            target,
                            home.cwd.clone(),
                            only,
                            approvals.get(&home.cwd).cloned(),
                        );
                    }
                    picker = Some(menu);
                }
            }
            KeyCode::Right if sidebar && local && !editing => sidebar = false,
            KeyCode::Esc if sidebar && local && !editing && browser.query().is_empty() => {
                sidebar = false
            }
            code if !sidebar && chat.is_none() => match code {
                KeyCode::Esc if home.editing => {
                    home.save()?;
                    home.editing = false;
                }
                KeyCode::Char('i') if !home.editing => home.editing = true,
                KeyCode::Left if !home.editing => {
                    sidebar = true;
                    next = Instant::now();
                }
                KeyCode::Enter if home.editing && !home.draft.text.trim().is_empty() => {
                    if let Some(model) = home.model.clone() {
                        home.save()?;
                        launching = true;
                        updating = None;
                        let directory = home.cwd.clone();
                        let agent = home.agent;
                        let permission = home.permission;
                        let delegation = home.delegation.clone();
                        let approval = approvals.get(&home.cwd).cloned();
                        loading = Some(thread::spawn(move || {
                            open(
                                None,
                                managed::start(
                                    agent,
                                    &directory,
                                    Some(&model),
                                    approval.as_ref(),
                                    permission,
                                    delegation.as_ref(),
                                )?,
                                Some(model),
                            )
                        }));
                    } else {
                        picker = Some(Picker::models(
                            home.agent,
                            None,
                            home.cwd.clone(),
                            approvals.get(&home.cwd).cloned(),
                        ));
                    }
                }
                _ if home.editing => home.draft.key(key),
                _ => {}
            },
            KeyCode::Esc | KeyCode::Left if !editing && !sidebar && chat.is_some() => {
                let c = chat.as_mut().unwrap();
                if c.pending() && c.ticket().is_none() {
                    notice = " Waiting for acknowledgement…".into();
                } else if key.code == KeyCode::Left {
                    sidebar = true;
                } else {
                    c.save()?;
                    chat = None;
                }
            }
            KeyCode::Char('r') if !editing => next = Instant::now(),
            _ if chat.is_some() && !sidebar => {
                if let Err(e) = chat.as_mut().unwrap().key(key) {
                    notice = format!(" {}", plain(&e.to_string()));
                }
            }
            KeyCode::Char('K') if local && sidebar && !editing => {
                if let Some(target) = browser.selected(sessions) {
                    picker = Some(Picker::confirm_kill(target));
                }
            }
            KeyCode::Char('n') if local && !editing => confirm = true,
            KeyCode::Enter if !editing => {
                let selected = if confirm {
                    None
                } else {
                    let Some(s) = browser.selected(sessions) else {
                        continue;
                    };
                    Some(s.clone())
                };
                if let Some(c) = &mut chat {
                    if selected.as_ref().is_some_and(|s| c.target.same_target(s)) {
                        sidebar = false;
                        continue;
                    }
                    c.save()?;
                }
                launching = confirm;
                confirm = false;
                updating = None;
                let host = host.map(str::to_owned);
                let directory = home.cwd.clone();
                loading = Some(thread::spawn(move || {
                    let target = match selected {
                        Some(s) => s,
                        None => managed::launch(host.as_deref(), &directory)?,
                    };
                    open(host, target, None)
                }));
            }
            code => {
                if let Err(e) = browser.key(code, sessions) {
                    notice = format!(" {}", plain(&e.to_string()));
                }
            }
        }
    }
    if let Some(mut chat) = chat {
        chat.save()?;
    } else if local && !sidebar && home.editing {
        home.save()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{Agent, Session};

    fn session(block: &str, id: &str) -> Session {
        Session {
            location: block.into(),
            managed_pid: None,
            model: None,
            permissions: None,
            agent: Agent::Pi,
            group: "test".into(),
            state: "working".into(),
            cwd: "/repo".into(),
            host_id: Some("host".into()),
            conversation_id: Some(id.into()),
        }
    }

    #[test]
    fn refresh_tracks_the_same_conversation_not_its_row_or_reused_block() {
        let old = session("block:1", "a");
        let mut current = vec![session("block:2", "b"), session("block:1", "a")];
        assert_eq!(old.locate(&current), Some(1));
        current[1].conversation_id = Some("c".into());
        assert_eq!(old.locate(&current), None);
    }

    #[test]
    fn a_reused_block_cannot_inherit_write_access() {
        let mut managed = session("block:1", "a");
        managed.managed_pid = Some(42);
        let mut replacement = managed.clone();
        replacement.managed_pid = Some(43);
        assert_eq!(managed.locate(&[replacement.clone()]), None);
        replacement.managed_pid = None;
        assert_eq!(managed.locate(&[replacement.clone()]), None);
        assert!(crate::managed::submit(&replacement, crate::managed::Action::Abort).is_err());
    }
}
