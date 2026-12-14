use std::collections::BTreeMap;

use anyhow::{Context, Result};
use ratatui::{style::Stylize, text::Line};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{Message, history::History};

#[derive(Clone, Copy, Default)]
struct Cursor {
    message: usize,
    line: usize,
}

pub(super) struct View {
    pub(super) history: History,
    state: Connection,
    top: Cursor,
    bottom: usize,
    expanded: Option<usize>,
    follow: bool,
    delta: isize,
    width: usize,
    pub literal: bool,
    cache: BTreeMap<usize, Vec<Line<'static>>>,
    live: String,
    last_reply: Option<Option<u64>>,
}

impl View {
    pub fn new(history: History, state: Connection) -> Result<Self> {
        state.execute_batch(
            "CREATE TABLE IF NOT EXISTS reading_positions (
            session TEXT PRIMARY KEY, entry_id TEXT NOT NULL, line INTEGER NOT NULL
        )",
        )?;
        let saved: Option<(String, usize)> = state
            .query_row(
                "SELECT entry_id, line FROM reading_positions WHERE session=?",
                [&history.key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let anchor = match saved {
            Some((id, line)) => history
                .position(&id)?
                .map(|message| Cursor { message, line }),
            None => None,
        };
        Ok(Self {
            history,
            state,
            top: anchor.unwrap_or_default(),
            bottom: 0,
            expanded: None,
            follow: anchor.is_none(),
            delta: 0,
            width: 0,
            literal: false,
            cache: BTreeMap::new(),
            live: String::new(),
            last_reply: None,
        })
    }

    pub fn append(
        &mut self,
        from: usize,
        records: Vec<crate::history::worker::Record>,
    ) -> Result<()> {
        self.history.append(from, records)?;
        self.cache.remove(&from);
        Ok(())
    }

    pub fn update(&mut self, history: History) -> Result<()> {
        if !self.follow && self.top.message < self.history.len {
            let id = self.history.entry_id(self.top.message)?;
            if let Some(message) = history.position(&id)? {
                self.top.message = message;
            } else {
                self.end();
            }
        }
        if let Some(position) = self.expanded {
            self.expanded = history.position(&self.history.entry_id(position)?)?;
        }
        self.history = history;
        self.last_reply = None;
        self.cache.clear();
        Ok(())
    }

    pub fn preview(&mut self, frame: &crate::managed::Preview) -> Result<()> {
        // A transcript refresh can beat the worker's message_end notification.
        if !frame.text.is_empty() && self.last_reply.is_none() {
            self.last_reply = Some(self.history.last_pi_reply()?);
        }
        let stale = self.history.agent() == crate::Agent::Antigravity
            && frame.saved < self.history.len as u64;
        let text =
            if stale || (frame.started.is_some() && self.last_reply.flatten() == frame.started) {
                ""
            } else {
                &frame.text
            };
        if self.live != text {
            self.live = text.to_owned();
            self.cache.remove(&self.history.len);
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        if self.follow || self.top.message >= self.history.len {
            self.state.execute(
                "DELETE FROM reading_positions WHERE session=?",
                [&self.history.key],
            )?;
        } else {
            let id = self.history.entry_id(self.top.message)?;
            self.state.execute(
                "INSERT OR REPLACE INTO reading_positions(session, entry_id, line) VALUES (?, ?, ?)",
                params![self.history.key, id, self.top.line])?;
        }
        Ok(())
    }

    pub fn diff(&mut self, key: char) -> Result<()> {
        anyhow::ensure!(self.history.len > 0, "No recorded edits in this chat.");
        let first = self.top.message;
        let current = self
            .expanded
            .filter(|pos| (first..=self.bottom).contains(pos));
        let next = match key {
            'd' if current.is_some() => None,
            'd' => Some(
                self.history
                    .edit_position(first, self.bottom, false)?
                    .context("No recorded edit in view. Use [ or ] to find one.")?,
            ),
            '[' => {
                let last = current
                    .map_or(Some(self.bottom), |p| p.checked_sub(1))
                    .context("No earlier edit.")?;
                Some(
                    self.history
                        .edit_position(0, last, false)?
                        .context("No earlier edit.")?,
                )
            }
            ']' => Some(
                self.history
                    .edit_position(current.map_or(first, |p| p + 1), self.history.len - 1, true)?
                    .context("No later edit.")?,
            ),
            _ => return Ok(()),
        };
        if let Some(message) = next {
            self.follow = false;
            self.top = Cursor { message, line: 0 };
        }
        self.expanded = next;
        self.cache.clear();
        Ok(())
    }

    pub fn toggle_markdown(&mut self) {
        self.literal = !self.literal;
        self.cache.clear();
    }

    pub fn home(&mut self) {
        self.follow = self.history.len == 0;
        self.top = Cursor::default();
    }

    pub fn end(&mut self) {
        self.follow = true;
    }

    pub fn scroll(&mut self, lines: isize) {
        self.delta = lines;
    }

    fn lines(&mut self, i: usize) -> Result<&[Line<'static>]> {
        use std::collections::btree_map::Entry;
        Ok(match self.cache.entry(i) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let message = if i == self.history.len {
                    Message {
                        author: self.history.agent().label(),
                        text: self.live.clone(),
                    }
                } else {
                    self.history.message(i)?
                };
                let mut lines = wrap(message, self.width, self.literal);
                if self.expanded == Some(i) {
                    self.history.edit(i, |number, kind, text| {
                        let text = crate::plain(text);
                        let row = match kind {
                            '@' => format!("  {text}").bold().cyan(),
                            '+' => format!("{number:>5} + {text}").green(),
                            '-' => format!("{number:>5} - {text}").red(),
                            _ => format!("{number:>5}   {text}").dim(),
                        };
                        super::markdown::wrap(&mut lines, &row.into(), self.width);
                    })?;
                }
                entry.insert(lines)
            }
        })
    }

    fn previous(&mut self, mut cursor: Cursor, mut n: usize) -> Result<Cursor> {
        while cursor.line < n && cursor.message > 0 {
            n -= cursor.line;
            cursor.message -= 1;
            cursor.line = self.lines(cursor.message)?.len();
        }
        cursor.line = cursor.line.saturating_sub(n);
        Ok(cursor)
    }

    pub fn window(&mut self, width: usize, height: usize) -> Result<Vec<Line<'static>>> {
        if width == 0 || height == 0 {
            return Ok(Vec::new());
        }
        let len = self.history.len + usize::from(!self.live.is_empty());
        if self.top.message >= len {
            self.end();
        }
        if len == 0 {
            return Ok(vec!["No saved messages yet.".into()]);
        }
        if self.width != width {
            self.width = width;
            self.cache.clear();
        }
        let end = Cursor {
            message: len,
            line: 0,
        };
        if self.follow {
            self.top = self.previous(end, height)?;
        } else {
            self.top.line = self.top.line.min(self.lines(self.top.message)?.len() - 1);
        }
        let delta = std::mem::take(&mut self.delta);
        if delta < 0 {
            self.top = self.previous(self.top, delta.unsigned_abs())?;
        }
        let mut skip = delta.max(0) as usize;
        while skip > 0 && self.top.message < end.message {
            let available = self.lines(self.top.message)?.len() - self.top.line;
            if skip < available {
                self.top.line += skip;
                break;
            }
            skip -= available;
            self.top.message += 1;
            self.top.line = 0;
        }

        // If a resize or scroll exposes the end, fill the screen back from the last message.
        let mut rows = Vec::with_capacity(height);
        let mut cursor = self.top;
        loop {
            if cursor.message == end.message
                && rows.len() < height
                && self.top.message + self.top.line > 0
            {
                self.top = self.previous(end, height)?;
                cursor = self.top;
                rows.clear();
            }
            if rows.len() == height || cursor.message == end.message {
                break;
            }
            let lines = self.lines(cursor.message)?;
            let line_count = lines.len();
            let stop = line_count.min(cursor.line + height - rows.len());
            rows.extend_from_slice(&lines[cursor.line..stop]);
            self.bottom = cursor.message;
            if stop < line_count {
                break;
            }
            cursor.message += 1;
            cursor.line = 0;
        }
        self.follow = cursor.message == end.message;
        self.cache
            .retain(|i, _| *i >= self.top.message && *i <= cursor.message);
        Ok(rows)
    }
}

pub(super) fn wrap(message: Message, width: usize, literal: bool) -> Vec<Line<'static>> {
    if message.author == "Tool" {
        return textwrap::wrap(&format!("  · {}", message.text), width)
            .into_iter()
            .map(|line| line.into_owned().dim().into())
            .collect();
    }
    let author = match message.author {
        "You" => message.author.green(),
        "Pi error" | "Codex error" | "Claude Code error" | "Antigravity error" => {
            message.author.red()
        }
        _ => message.author.cyan(),
    };
    let mut lines = vec![Line::default(), author.bold().into()];
    if !literal && message.author != "You" {
        super::markdown::append(&mut lines, &message.text, width);
        return lines;
    }
    lines.extend(
        textwrap::wrap(&message.text, width)
            .into_iter()
            .map(|line| Line::from(line.into_owned())),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Agent;
    use std::{fs, io::Write};

    #[test]
    fn live_history_replaces_a_stale_preview_and_expands_only_changed_lines() -> Result<()> {
        use crate::history::worker::{Change, Record};
        let history = History::live("one", "/repo", vec![Record::User("update".into())]);
        let mut view = View::new(history, Connection::open_in_memory()?)?;
        let frame = crate::managed::Preview {
            running: true,
            saved: 1,
            text: "Ready".into(),
            ..Default::default()
        };
        view.preview(&frame)?;
        assert!(
            view.window(60, 20)?
                .iter()
                .any(|l| l.to_string().contains("Ready"))
        );
        view.append(
            1,
            vec![
                Record::Reply("Ready".into()),
                Record::Tool {
                    name: "edit".into(),
                    success: true,
                    changes: vec![Change::from_text(
                        "one.rs",
                        "old\nunchanged\nbefore\n",
                        "new\nunchanged\nafter\n",
                    )],
                },
            ],
        )?;
        view.preview(&frame)?;
        let rows = view.window(60, 20)?;
        assert_eq!(
            rows.iter()
                .filter(|l| l.to_string().contains("Ready"))
                .count(),
            1
        );
        assert!(rows.iter().all(|l| !l.to_string().contains("one.rs")));
        assert!(rows.iter().any(|l| l.to_string().contains("+2 -2")));
        view.diff('d')?;
        let expanded = view.window(60, 20)?;
        for expected in [
            "one.rs",
            "1 - old",
            "1 + new",
            "2   unchanged",
            "3 - before",
            "3 + after",
        ] {
            assert!(
                expanded.iter().any(|l| l.to_string().contains(expected)),
                "{expected}"
            );
        }
        view.diff('d')?;
        assert_eq!(rows, view.window(60, 20)?);
        Ok(())
    }

    #[test]
    fn claude_and_codex_use_the_same_inline_edit_controls() -> Result<()> {
        let claude = br#"{"type":"user","uuid":"a","sessionId":"one","parentUuid":null,"cwd":"/repo","message":{"role":"user","content":[{"type":"tool_result","is_error":false,"content":"private"}]},"toolUseResult":{"filePath":"one.rs","originalFile":"private","structuredPatch":[{"oldStart":8,"newStart":10,"lines":["-old","+new"," context"]}]}}
{"type":"user","uuid":"b","sessionId":"one","parentUuid":"a","cwd":"/repo","message":{"role":"user","content":[{"type":"tool_result","is_error":true}]},"toolUseResult":{"type":"create","filePath":"secret","content":"private"}}
"#;
        let codex = br#"{"type":"session_meta","ordinal":0,"payload":{"id":"one","cwd":"/repo","history_mode":"paginated"}}
{"type":"event_msg","ordinal":1,"payload":{"type":"item_completed","item":{"type":"FileChange","status":"completed","changes":{"one.rs":{"type":"update","unified_diff":"@@ -8,2 +10,2 @@\n-old\n+new\n context\n"},"two.rs":{"type":"add","content":"added\n"},"three.rs":{"type":"delete","content":"removed\n"}}}}}
{"type":"event_msg","ordinal":2,"payload":{"type":"item_completed","item":{"type":"FileChange","status":"failed","changes":{"secret":{"type":"add","content":"private"}}}}}
"#;
        for (agent, data) in [
            (Agent::Claude, claude.as_slice()),
            (Agent::Codex, codex.as_slice()),
        ] {
            let history = History::sample(agent, data, "one", "/repo")?;
            let mut view = View::new(history, Connection::open_in_memory()?)?;
            let initial = view.window(50, 20)?;
            assert!(initial.iter().any(|l| l.to_string().contains("edit · ok")));
            assert!(initial.iter().all(|l| !l.to_string().contains(".rs")));
            view.diff('d')?;
            let rows = view.window(50, 20)?;
            let text = rows
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            for expected in ["one.rs", "8 - old", "10 + new", "11   context"] {
                assert!(text.contains(expected), "{agent:?}: {text}");
            }
            assert!(!text.contains("private") && !text.contains("secret"));
            if agent == Agent::Codex {
                assert!(
                    text.contains("+2 -2")
                        && text.contains("1 + added")
                        && text.contains("1 - removed")
                );
            }
            view.diff('d')?;
            assert_eq!(view.window(50, 20)?, initial);
        }
        Ok(())
    }

    #[test]
    fn diffs_are_opt_in_and_follow_edit_identity_not_branch_position() -> Result<()> {
        let session = r#"{"type":"session","id":"one","cwd":"/repo"}
{"type":"message","id":"a","message":{"role":"toolResult","toolName":"edit","isError":false,"details":{"patch":"--- first\n+++ first\n@@ -4 +4 @@\n-old\n+new"}}}
{"type":"message","id":"b","parentId":"a","message":{"role":"toolResult","toolName":"edit","isError":false,"details":{"patch":"--- second\n+++ second\n@@ -8,2 +8,2 @@\n context\n--- old\n+++ new\n@@ -50 +60 @@\n-before\n+after\u001b[0m"}}}
"#;
        let history = |data: &str| History::sample(Agent::Pi, data.as_bytes(), "one", "/repo");
        let mut view = View::new(history(session)?, Connection::open_in_memory()?)?;
        let initial = view.window(24, 20)?;
        assert!(!initial.iter().any(|row| row.to_string().contains("second")));
        view.diff('d')?;
        let rows = view.window(24, 20)?;
        let text = rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("second") && !text.contains("first"));
        assert!(text.contains("8   context") && text.contains("9 - -- old"));
        assert!(text.contains("60 + after") && !text.contains('\x1b'));
        for (needle, color) in [
            ("before", ratatui::style::Color::Red),
            ("after", ratatui::style::Color::Green),
        ] {
            assert!(
                rows.iter()
                    .flat_map(|row| &row.spans)
                    .any(|s| s.content.contains(needle) && s.style.fg == Some(color))
            );
        }
        view.diff('[')?;
        assert!(
            view.window(24, 20)?
                .iter()
                .any(|row| row.to_string().contains("first"))
        );
        view.diff(']')?;
        assert_eq!(view.window(24, 20)?, rows);
        view.diff('d')?;
        assert_eq!(view.window(24, 20)?, initial);
        view.diff('d')?;
        let fork = format!(
            "{session}{}",
            r#"{"type":"message","id":"c","parentId":"a","message":{"role":"toolResult","toolName":"edit","isError":false,"details":{"patch":"--- other\n+++ other\n@@ -1 +1 @@\n-x\n+y"}}}"#
        );
        view.update(history(&fork)?)?;
        let rows = view.window(24, 20)?;
        assert_eq!(rows.len(), 2);
        view.diff('d')?;
        assert!(
            view.window(24, 20)?
                .iter()
                .any(|row| row.to_string().contains("other"))
        );
        Ok(())
    }

    #[test]
    fn narrow_tool_rows_keep_the_entire_summary_visible() {
        let message = Message {
            author: "Tool",
            text: "edit · ok · +120 -21 · 409 ms".into(),
        };
        let rows = wrap(message, 20, false);
        assert!(rows.iter().all(|row| row.width() <= 20));
        let text = rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(text.trim(), "· edit · ok · +120 -21 · 409 ms");
    }

    #[test]
    fn empty_history_can_be_closed_after_navigation() -> Result<()> {
        let data = br#"{"type":"session","id":"one","cwd":"/repo"}"#;
        let history = History::sample(Agent::Pi, data, "one", "/repo")?;
        let mut view = View::new(history, Connection::open_in_memory()?)?;
        view.home();
        view.window(40, 6)?;
        assert!(
            view.diff('d')
                .unwrap_err()
                .to_string()
                .contains("No recorded edit")
        );
        view.save()
    }

    #[test]
    fn saved_reply_replaces_the_stream_even_if_the_final_event_arrives_late() -> Result<()> {
        let prompt = r#"{"type":"session","id":"one","cwd":"/repo"}
{"type":"message","id":"a","message":{"role":"user","content":"question"}}
"#;
        let reply = r#"{"type":"message","id":"b","parentId":"a","message":{"role":"assistant","timestamp":42,"content":"final reply"}}
"#;
        let history = |data: &str| History::sample(Agent::Pi, data.as_bytes(), "one", "/repo");
        let mut view = View::new(history(prompt)?, Connection::open_in_memory()?)?;
        let mut frame = crate::managed::Preview {
            text: "partial reply".into(),
            started: Some(42),
            ..Default::default()
        };
        view.preview(&frame)?;
        assert_eq!(
            view.window(40, 6)?.last().unwrap().to_string(),
            "partial reply"
        );
        view.home();
        let top = view.window(40, 3)?;
        frame.text.push_str(" continued");
        view.preview(&frame)?;
        assert_eq!(view.window(40, 3)?, top);
        view.end();
        assert_eq!(
            view.window(40, 6)?.last().unwrap().to_string(),
            "partial reply continued"
        );

        view.update(history(&format!("{prompt}{reply}"))?)?;
        view.preview(&frame)?;
        let rows = view.window(40, 20)?;
        let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
        assert_eq!(text, ["", "You", "question", "", "Pi", "final reply"]);
        view.preview(&Default::default())?;
        assert_eq!(view.window(40, 20)?, rows);
        Ok(())
    }

    #[test]
    fn reading_position_survives_an_index_rebuild_but_end_follows_new_messages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("session.jsonl");
        let mut file = fs::File::create(&source)?;
        writeln!(file, r#"{{"type":"session","id":"one","cwd":"/repo"}}"#)?;
        let append = |file: &mut fs::File, i: usize| {
            let parent = i
                .checked_sub(1)
                .map(|p| format!(r#""{p}""#))
                .unwrap_or_else(|| "null".into());
            writeln!(
                file,
                r#"{{"type":"message","id":"{i}","parentId":{parent},"message":{{"role":"user","content":"message {i}"}}}}"#
            )
        };
        for i in 0..100 {
            append(&mut file, i)?;
        }
        let open = || {
            let history = History::open(
                Connection::open_in_memory()?,
                fs::File::open(&source)?,
                Agent::Pi,
                "one",
                "/repo",
            )?;
            View::new(history, Connection::open(dir.path().join("state.sqlite3"))?)
        };
        let mut view = open()?;
        assert_eq!(
            view.window(40, 6)?.last().unwrap().to_string(),
            "message 99"
        );
        assert!(view.cache.len() < 6);
        view.scroll(-9);
        let before = view.window(40, 6)?;
        append(&mut file, 100)?;
        view.update(open()?.history)?;
        assert_eq!(view.window(40, 6)?, before);
        view.save()?;
        drop(view);
        let mut reopened = open()?;
        assert_eq!(reopened.window(40, 6)?, before);
        reopened.end();
        reopened.window(40, 6)?;
        reopened.save()?;
        append(&mut file, 101)?;
        reopened.update(open()?.history)?;
        assert_eq!(
            reopened.window(40, 6)?.last().unwrap().to_string(),
            "message 101"
        );
        Ok(())
    }
}
