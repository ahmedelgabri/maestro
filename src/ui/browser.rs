use anyhow::{Context, Result};
use ratatui::{crossterm::event::KeyCode, widgets::ListState};
use rusqlite::Connection;

use crate::{
    Session,
    storage::{self, Mark},
};

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    All,
    NeedsYou,
    Starred,
}

enum Edit {
    Search {
        input: String,
        original: Option<usize>,
    },
    Tags(String),
}

pub(super) struct Browser {
    db: Connection,
    scope: Scope,
    query: String,
    edit: Option<Edit>,
    pub list: ListState,
    pub marks: Vec<Mark>,
    pub visible: Vec<usize>,
}

impl Browser {
    pub fn new(db: Connection, sessions: &[Session]) -> Result<Self> {
        let mut browser = Self {
            db,
            scope: Scope::All,
            query: String::new(),
            edit: None,
            list: ListState::default(),
            marks: Vec::new(),
            visible: Vec::new(),
        };
        browser.reload(sessions, None)?;
        Ok(browser)
    }

    pub fn selected<'a>(&self, sessions: &'a [Session]) -> Option<&'a Session> {
        sessions.get(*self.visible.get(self.list.selected()?)?)
    }

    pub fn reload(&mut self, sessions: &[Session], preferred: Option<usize>) -> Result<()> {
        self.marks = storage::marks(&self.db, sessions)?;
        self.filter(sessions, preferred);
        Ok(())
    }

    pub fn query(&self) -> &str {
        match &self.edit {
            Some(Edit::Search { input, .. }) => input,
            _ => &self.query,
        }
    }

    pub fn prompt(&self) -> Option<(&'static str, &str)> {
        match &self.edit {
            Some(Edit::Search { input, .. }) => Some((" / ", input)),
            Some(Edit::Tags(input)) => Some((" Tags (comma-separated): ", input)),
            None => None,
        }
    }

    pub fn reset_filters(&mut self) {
        self.query.clear();
        self.scope = Scope::All;
    }

    pub fn starred_only(&self) -> bool {
        self.scope == Scope::Starred
    }

    pub fn scope(&self) -> &'static str {
        match self.scope {
            Scope::All => "All",
            Scope::NeedsYou => "Needs you",
            Scope::Starred => "Starred",
        }
    }

    fn filter(&mut self, sessions: &[Session], preferred: Option<usize>) {
        let query = self.query();
        let candidates = sessions.iter().enumerate().filter_map(|(i, s)| {
            let mark = &self.marks[i];
            if (self.scope == Scope::NeedsYou && s.state != "blocked")
                || (self.scope == Scope::Starred && !mark.starred)
            {
                return None;
            }
            let text = if query.is_empty() {
                String::new()
            } else {
                format!(
                    "{} {} {} {} {} {} {} {} {}",
                    s.agent.label(),
                    s.agent.id(),
                    s.conversation_id.as_deref().unwrap_or_default(),
                    s.group,
                    s.cwd,
                    s.state,
                    s.location,
                    s.model
                        .as_ref()
                        .map(|m| format!("{} {}", m.label(), m.search()))
                        .unwrap_or_default(),
                    mark.tags
                )
            };
            Some((i, text))
        });
        self.visible = super::fuzzy(query, candidates);
        let row = preferred
            .and_then(|id| self.visible.iter().position(|&i| i == id))
            .or_else(|| (!self.visible.is_empty()).then_some(0));
        self.list.select(row);
    }

    pub fn key(&mut self, code: KeyCode, sessions: &[Session]) -> Result<()> {
        let preferred = self
            .list
            .selected()
            .and_then(|row| self.visible.get(row))
            .copied();
        let key = || {
            preferred
                .and_then(|i| sessions[i].key())
                .context("No verified conversation ID for this session")
        };
        if let Some(edit) = &mut self.edit {
            let (Edit::Search { input, .. } | Edit::Tags(input)) = edit;
            match code {
                KeyCode::Esc => {
                    let restore = match edit {
                        Edit::Search { original, .. } => *original,
                        Edit::Tags(_) => preferred,
                    };
                    self.edit = None;
                    self.filter(sessions, restore);
                    return Ok(());
                }
                KeyCode::Enter => {
                    match edit {
                        Edit::Search { input, .. } => self.query = input.trim().to_owned(),
                        Edit::Tags(tags) => {
                            storage::set_tags(&self.db, &key()?, tags)?;
                            self.edit = None;
                            return self.reload(sessions, preferred);
                        }
                    }
                    self.edit = None;
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Delete => input.clear(),
                KeyCode::Char(c) if !c.is_control() => input.push(c),
                _ => return Ok(()),
            }
        } else {
            match code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.list.select_previous();
                    return Ok(());
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.list.select_next();
                    return Ok(());
                }
                KeyCode::Home => {
                    self.list.select_first();
                    return Ok(());
                }
                KeyCode::End => {
                    self.list.select_last();
                    return Ok(());
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    self.scope = match (self.scope, code) {
                        (Scope::All, KeyCode::Tab) | (Scope::Starred, KeyCode::BackTab) => {
                            Scope::NeedsYou
                        }
                        (Scope::NeedsYou, KeyCode::Tab) | (Scope::All, KeyCode::BackTab) => {
                            Scope::Starred
                        }
                        _ => Scope::All,
                    };
                }
                KeyCode::Char('/') => {
                    self.edit = Some(Edit::Search {
                        input: self.query.clone(),
                        original: preferred,
                    })
                }
                KeyCode::Esc => self.query.clear(),
                KeyCode::Char('*') => {
                    storage::toggle_star(&self.db, &key()?)?;
                    return self.reload(sessions, preferred);
                }
                KeyCode::Char('t') => {
                    key()?;
                    if let Some(i) = preferred {
                        self.edit = Some(Edit::Tags(self.marks[i].tags.clone()));
                    }
                }
                _ => return Ok(()),
            }
        }
        let selection = if matches!(self.edit, Some(Edit::Search { .. })) {
            None
        } else {
            preferred
        };
        self.filter(sessions, selection);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Agent;

    fn sessions() -> Vec<Session> {
        ["working", "blocked", "done"]
            .into_iter()
            .enumerate()
            .map(|(i, state)| Session {
                host_id: Some("host".into()),
                conversation_id: Some(i.to_string()),
                location: format!("block:{i}"),
                managed_pid: None,
                model: None,
                permissions: None,
                agent: Agent::Pi,
                group: "work".into(),
                state: state.into(),
                cwd: "/dev/maestro".into(),
            })
            .collect()
    }

    #[test]
    fn search_and_attention_filters_compose_and_keep_the_same_selection() -> anyhow::Result<()> {
        let sessions = sessions();
        let mut browser = Browser::new(Connection::open_in_memory()?, &sessions)?;
        browser.key(KeyCode::Tab, &sessions)?;
        assert_eq!(browser.visible, [1]);
        for c in "/PI mstr".chars() {
            browser.key(KeyCode::Char(c), &sessions)?;
        }
        assert_eq!(browser.visible, [1]);
        browser.key(KeyCode::Char('x'), &sessions)?;
        assert!(browser.selected(&sessions).is_none());
        browser.key(KeyCode::Esc, &sessions)?;
        assert_eq!(browser.visible, [1]);
        browser.key(KeyCode::BackTab, &sessions)?;
        assert_eq!(browser.selected(&sessions).unwrap().location, "block:1");
        for c in "/done".chars() {
            browser.key(KeyCode::Char(c), &sessions)?;
        }
        assert_eq!(browser.selected(&sessions).unwrap().location, "block:2");
        browser.key(KeyCode::Esc, &sessions)?;
        assert_eq!(browser.selected(&sessions).unwrap().location, "block:1");
        Ok(())
    }

    #[test]
    fn labels_survive_a_restart_and_do_not_leak_to_a_reused_block() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state.sqlite3");
        let mut sessions = sessions();
        let mut browser = Browser::new(Connection::open(&path)?, &sessions)?;
        for c in "*t rust,  query, rust".chars() {
            browser.key(KeyCode::Char(c), &sessions)?;
        }
        browser.key(KeyCode::Enter, &sessions)?;
        drop(browser);
        sessions.swap(0, 2);
        let mut browser = Browser::new(Connection::open(&path)?, &sessions)?;
        browser.key(KeyCode::BackTab, &sessions)?;
        assert_eq!(browser.visible, [2]);
        assert_eq!(browser.marks[2].tags, "rust, query");
        for c in "/query".chars() {
            browser.key(KeyCode::Char(c), &sessions)?;
        }
        assert_eq!(browser.visible, [2]);
        sessions[2].conversation_id = None;
        let mut browser = Browser::new(Connection::open(&path)?, &sessions)?;
        browser.key(KeyCode::BackTab, &sessions)?;
        assert!(browser.visible.is_empty());
        browser.key(KeyCode::Tab, &sessions)?;
        browser.list.select(Some(2));
        assert!(browser.key(KeyCode::Char('*'), &sessions).is_err());
        Ok(())
    }
}
