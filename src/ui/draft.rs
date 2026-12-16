use anyhow::{Result, ensure};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    style::Stylize,
    text::Line,
    widgets::Paragraph,
};
use rusqlite::{Connection, OptionalExtension, params};

struct Recall {
    entry: String,
    text: String,
    cursor: usize,
    selected: Option<(String, String)>,
}

#[derive(Default)]
pub(super) struct Draft {
    recall: Option<Recall>,
    key: String,
    version: Option<String>,
    pub text: String,
    pub uncertain: bool,
    cursor: usize,
    selected: Option<(String, String)>,
}

impl Draft {
    pub fn load(db: &Connection, key: String) -> Result<Self> {
        db.execute_batch("CREATE TABLE IF NOT EXISTS drafts (
            session TEXT PRIMARY KEY, version TEXT NOT NULL, body TEXT NOT NULL, uncertain INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS draft_skills (
            session TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL
        )")?;
        let (version, text, uncertain, selected) = db
            .query_row(
                "SELECT version, body, uncertain, name, path FROM drafts
             LEFT JOIN draft_skills USING (session) WHERE session=?",
                [&key],
                |r| {
                    let name = r.get::<_, Option<String>>(3)?;
                    let path = r.get::<_, Option<String>>(4)?;
                    Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, name.zip(path)))
                },
            )
            .optional()?
            .unwrap_or_default();
        Ok(Self {
            recall: None,
            key,
            selected,
            version,
            cursor: text.len(),
            text,
            uncertain,
        })
    }

    pub fn save(&mut self, db: &Connection) -> Result<()> {
        // Browsing an old prompt must not overwrite the unfinished draft on exit.
        if self.uncertain {
            self.recall = None;
        } else {
            self.restore();
        }
        // A second TUI must not resend a stale draft or overwrite a newer one.
        let version = uuid::Uuid::new_v4().to_string();
        let transaction = db.unchecked_transaction()?;
        let changed = match &self.version {
            Some(previous) => db.execute(
                "UPDATE drafts SET version=?, body=?, uncertain=? WHERE session=? AND version=?",
                params![version, self.text, self.uncertain, self.key, previous],
            )?,
            None => db.execute(
                "INSERT OR IGNORE INTO drafts(session,version,body,uncertain) VALUES (?,?,?,?)",
                params![self.key, version, self.text, self.uncertain],
            )?,
        };
        ensure!(changed == 1, "Draft changed elsewhere. Reopen this chat.");
        if let Some((name, path)) = &self.selected {
            db.execute(
                "INSERT OR REPLACE INTO draft_skills(session,name,path) VALUES (?,?,?)",
                params![self.key, name, path],
            )?;
        } else {
            db.execute("DELETE FROM draft_skills WHERE session=?", [&self.key])?;
        }
        transaction.commit()?;
        self.version = Some(version);
        Ok(())
    }

    // Move the persisted draft to its verified chat before delivery. A crash must not
    // leave a second sendable copy at the new-chat prompt.
    pub fn attach(&mut self, db: &Connection, target: &mut Draft) -> Result<()> {
        let version = uuid::Uuid::new_v4().to_string();
        let transaction = db.unchecked_transaction()?;
        let changed = db.execute(
            "UPDATE drafts SET session=?, version=?, uncertain=1 WHERE session=? AND version=? AND body=? AND uncertain=0",
            params![target.key, version, self.key, self.version, self.text],
        )?;
        ensure!(
            changed == 1,
            "New chat draft changed elsewhere. Nothing sent."
        );
        db.execute(
            "UPDATE draft_skills SET session=? WHERE session=?",
            params![target.key, self.key],
        )?;
        transaction.commit()?;
        target.selected = self.selected.take();
        target.text = std::mem::take(&mut self.text);
        target.cursor = self.cursor;
        target.version = Some(version);
        target.uncertain = true;
        self.version = None;
        self.cursor = 0;
        Ok(())
    }

    pub fn recall(&mut self, history: &mut crate::history::History, older: bool) -> Result<()> {
        if self.uncertain {
            return Ok(());
        }
        let mut position = match &self.recall {
            Some(current) => match history.position(&current.entry)? {
                Some(index) => index,
                None => {
                    self.restore();
                    return Ok(());
                }
            },
            None if older => history.len,
            None => return Ok(()),
        };
        loop {
            if older {
                if position == 0 {
                    return Ok(());
                }
                position -= 1;
            } else {
                position += 1;
                if position >= history.len {
                    self.restore();
                    return Ok(());
                }
            }
            let prompt = history.message(position)?;
            if prompt.author != "You" {
                continue;
            }
            let entry = history.entry_id(position)?;
            if let Some(current) = &mut self.recall {
                current.entry = entry;
            } else {
                self.recall = Some(Recall {
                    entry,
                    text: std::mem::take(&mut self.text),
                    cursor: self.cursor,
                    selected: self.selected.take(),
                });
            }
            self.text = prompt.text;
            self.cursor = self.text.len();
            return Ok(());
        }
    }

    fn restore(&mut self) {
        if let Some(original) = self.recall.take() {
            self.text = original.text;
            self.cursor = original.cursor;
            self.selected = original.selected;
        }
    }

    pub fn ctrl_c(&mut self) -> Option<&'static str> {
        if self.uncertain {
            return Some(" Delivery unknown. Check history. Ctrl+U discards the draft.");
        }
        if self.text.is_empty() {
            return None;
        }
        self.clear();
        Some(" Draft cleared.")
    }

    pub fn clear(&mut self) {
        self.recall = None;
        self.selected = None;
        self.text.clear();
        self.cursor = 0;
        self.uncertain = false;
    }

    pub fn select_skill(&mut self, name: String, path: String) {
        self.insert(&format!("${name} "));
        self.selected = Some((name, path));
    }

    pub fn skill(&self) -> Option<String> {
        self.selected.as_ref().map(|(_, path)| path.clone())
    }

    fn check_skill(&mut self) {
        if let Some((name, _)) = &self.selected
            && crate::managed::invocation(&self.text) != Some(name.as_str())
        {
            self.selected = None;
        }
    }

    pub fn can_mention(&self) -> bool {
        !self.uncertain
            && (self.cursor == 0 || self.text[..self.cursor].ends_with(char::is_whitespace))
    }

    pub fn insert(&mut self, text: &str) {
        let text = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ");
        let text: String = text
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        self.recall = None;
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.check_skill();
    }

    pub fn key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('n') => self.insert("\n"),
                KeyCode::Char('u') => self.clear(),
                KeyCode::Char('r') => self.uncertain = false,
                _ => {}
            }
            return;
        }
        let before = &self.text[..self.cursor];
        let after = &self.text[self.cursor..];
        let prev = before.char_indices().next_back().map_or(0, |(i, _)| i);
        match key.code {
            KeyCode::Char(c) if !c.is_control() => {
                self.recall = None;
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.recall = None;
                self.text.drain(prev..self.cursor);
                self.cursor = prev;
            }
            KeyCode::Delete if !after.is_empty() => {
                self.recall = None;
                self.text.remove(self.cursor);
            }
            KeyCode::Left => self.cursor = prev,
            KeyCode::Right => self.cursor += after.chars().next().map_or(0, char::len_utf8),
            KeyCode::Home => self.cursor = before.rfind('\n').map_or(0, |i| i + 1),
            KeyCode::End => self.cursor += after.find('\n').unwrap_or(after.len()),
            _ => {}
        }
        self.check_skill();
    }

    pub fn render(&self, frame: &mut Frame, area: Rect) {
        if area.width < 4 || area.is_empty() {
            return;
        }
        let before = &self.text[..self.cursor];
        let row = before.matches('\n').count();
        let column = Line::from(before.rsplit('\n').next().unwrap_or_default()).width();
        let first = (row + 1).saturating_sub(area.height as usize);
        let offset = (column + 4).saturating_sub(area.width as usize);
        for (i, line) in self
            .text
            .split('\n')
            .skip(first)
            .take(area.height.into())
            .enumerate()
        {
            let y = area.y + i as u16;
            let active = first + i == row;
            let prefix = if active {
                " › ".cyan().bold()
            } else {
                "   ".into()
            };
            frame.render_widget(prefix, Rect::new(area.x, y, 3, 1));
            let scroll = if active { offset } else { 0 };
            frame.render_widget(
                Paragraph::new(line).scroll((0, u16::try_from(scroll).unwrap_or(u16::MAX))),
                Rect::new(area.x + 3, y, area.width - 3, 1),
            );
        }
        frame.set_cursor_position((
            area.x + 3 + (column - offset) as u16,
            area.y + (row - first) as u16,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_skips_non_prompts_and_preserves_the_original_draft() -> Result<()> {
        let data = br#"{"type":"session","id":"one","cwd":"/repo"}
{"type":"message","id":"a","message":{"role":"user","content":"first"}}
{"type":"message","id":"b","parentId":"a","message":{"role":"assistant","content":"reply"}}
{"type":"message","id":"c","parentId":"b","message":{"role":"user","content":"next\nline"}}
{"type":"message","id":"d","parentId":"c","message":{"role":"toolResult","toolName":"read"}}
"#;
        let mut history = crate::history::History::sample(crate::Agent::Pi, data, "one", "/repo")?;
        let db = Connection::open_in_memory()?;
        let mut draft = Draft::load(&db, "one".into())?;
        draft.select_skill("test".into(), "/skill".into());
        draft.insert("πx");
        draft.key(KeyEvent::from(KeyCode::Left));
        draft.recall(&mut history, true)?;
        assert_eq!(draft.text, "next\nline");
        assert!(draft.skill().is_none());
        draft.recall(&mut history, true)?;
        assert_eq!(draft.text, "first");
        draft.recall(&mut history, false)?;
        draft.recall(&mut history, false)?;
        draft.insert("β");
        assert_eq!(draft.text, "$test πβx");
        assert_eq!(draft.skill().as_deref(), Some("/skill"));
        draft.recall(&mut history, true)?;
        draft.save(&db)?;
        assert_eq!(Draft::load(&db, "one".into())?.text, "$test πβx");
        draft.uncertain = true;
        draft.recall(&mut history, true)?;
        assert_eq!(draft.text, "$test πβx");
        Ok(())
    }

    #[test]
    fn only_a_selected_skill_follows_the_draft_into_a_chat() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let load = |key: &str| Draft::load(&db, key.to_owned());
        let mut home = load("new")?;
        home.insert("$check test");
        assert!(home.skill().is_none());
        home.clear();
        home.select_skill(
            "check".into(),
            "/project/.agents/skills/check/SKILL.md".into(),
        );
        home.insert("test");
        home.save(&db)?;
        let mut chat = load("chat")?;
        load("new")?.attach(&db, &mut chat)?;
        assert_eq!(
            load("chat")?.skill().as_deref(),
            Some("/project/.agents/skills/check/SKILL.md")
        );
        chat.key(KeyEvent::from(KeyCode::Home));
        chat.key(KeyEvent::from(KeyCode::Delete));
        assert!(chat.skill().is_none());
        Ok(())
    }

    #[test]
    fn first_prompt_moves_once_and_stays_locked_until_acknowledged() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let load = |key: &str| Draft::load(&db, key.to_owned());
        let mut home = load("new")?;
        home.insert("question");
        home.save(&db)?;
        let mut stale = load("new")?;
        let mut chat = load("pi:one")?;
        home.attach(&db, &mut chat)?;
        assert!(load("new")?.text.is_empty());
        assert_eq!(load("pi:one")?.text, "question");
        assert!(load("pi:one")?.uncertain);
        assert!(chat.ctrl_c().is_some());
        assert!(chat.uncertain);
        assert_eq!(chat.text, "question");
        assert!(stale.attach(&db, &mut load("pi:two")?).is_err());
        assert!(load("pi:two")?.text.is_empty());
        Ok(())
    }

    #[test]
    fn pasted_drafts_survive_reopening_and_cannot_be_submitted_from_a_stale_editor() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let open = || Draft::load(&db, "pi:one".into());
        let mut draft = open()?;
        draft.insert("café\r\n🙂\u{1b}");
        draft.key(KeyEvent::from(KeyCode::Left));
        draft.insert("λ");
        draft.save(&db)?;
        let mut stale = open()?;
        assert_eq!(stale.text, "café\nλ🙂");
        draft.uncertain = true;
        draft.save(&db)?;
        assert!(open()?.uncertain);
        assert!(stale.save(&db).is_err());
        assert!(Draft::load(&db, "pi:two".into())?.text.is_empty());
        draft.clear();
        draft.save(&db)?;
        assert!(open()?.text.is_empty());
        Ok(())
    }
}
