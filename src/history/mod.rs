mod antigravity;
mod claude;
mod codex;
mod edit;
mod pi;
pub mod worker;

use std::{
    fs::{self, File},
    hash::{DefaultHasher, Hasher},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::{Agent, Message, plain_lines, storage};

struct Source {
    agent: Agent,
    id: String,
    cwd: String,
}

struct Entry {
    id: String,
    parent: Option<String>,
    message: Option<Message>,
    edit: bool,
}

impl Source {
    fn start(&self, file: &mut BufReader<File>) -> Result<u64> {
        if matches!(self.agent, Agent::Claude | Agent::Antigravity) {
            // Claude uses branch metadata and Antigravity uses a separate session index.
            return Ok(0);
        }
        let mut line = Vec::new();
        let size = file.read_until(b'\n', &mut line)?;
        let header: Value = serde_json::from_slice(&line)?;
        match self.agent {
            Agent::Pi => ensure!(
                header["type"] == "session" && header["id"] == self.id && header["cwd"] == self.cwd,
                "Pi session ID or directory does not match"
            ),
            Agent::Codex => codex::validate(&header, &self.id, &self.cwd)?,
            _ => anyhow::bail!("Unsupported transcript header"),
        }
        Ok(size as u64)
    }

    fn entry(&self, raw: &Value, previous: Option<&str>) -> Result<Option<Entry>> {
        let entry = match self.agent {
            Agent::Pi => Some(pi::entry(raw)?),
            Agent::Claude => claude::entry(raw, &self.id)?,
            Agent::Codex => codex::entry(raw, previous)?,
            Agent::Antigravity => antigravity::entry(raw, previous)?,
        };
        let Some(mut entry) = entry else {
            return Ok(None);
        };
        if let Some(message) = &mut entry.message
            && message.author == "Tool"
            && let Some((added, removed)) = edit::parse(self.agent, raw, |_, _, _| {})
        {
            entry.edit = true;
            message.text = format!("edit · ok · +{added} -{removed}");
            if self.agent == Agent::Pi
                && let Some(ms) = raw["message"]["durationMs"].as_u64()
            {
                message.text.push_str(&format!(" · {ms} ms"));
            }
        }
        Ok(Some(entry))
    }
}

fn unique_file(dirs: impl IntoIterator<Item = PathBuf>, suffix: &str) -> Result<PathBuf> {
    let mut matched = None;
    for dir in dirs {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().ends_with(suffix) && entry.file_type()?.is_file()
            {
                ensure!(
                    matched.is_none(),
                    "More than one transcript matches this session"
                );
                matched = Some(entry.path());
            }
        }
    }
    matched.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No transcript matches the session ID",
        )
        .into()
    })
}

fn message_text(author: &'static str, content: &Value, block_type: &str) -> Option<Message> {
    let text = if let Some(s) = content.as_str() {
        s.to_owned()
    } else {
        content
            .as_array()?
            .iter()
            .filter(|part| part["type"] == block_type)
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let text = plain_lines(&text);
    (!text.is_empty()).then_some(Message { author, text })
}

pub fn read(agent: Agent, id: &str, cwd: &str) -> Result<History> {
    refresh(agent, id, cwd, None)?.context("No transcript")
}

#[derive(Clone, Copy, PartialEq)]
pub struct Revision {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl From<&fs::Metadata> for Revision {
    fn from(meta: &fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        }
    }
}

pub fn refresh(
    agent: Agent,
    id: &str,
    cwd: &str,
    previous: Option<Revision>,
) -> Result<Option<History>> {
    let path = match agent {
        Agent::Pi => pi::locate(id, cwd)?,
        Agent::Claude => claude::locate(id, cwd)?,
        Agent::Codex => codex::locate(id)?,
        Agent::Antigravity => antigravity::locate(id, cwd)?,
    };
    let file = File::open(path)?;
    if previous == Some(Revision::from(&file.metadata()?)) {
        return Ok(None);
    }
    History::open(storage::cache()?, file, agent, id, cwd).map(Some)
}

pub enum Update {
    Snapshot(History),
    Append {
        from: usize,
        records: Vec<worker::Record>,
    },
}

enum Records {
    File {
        db: Box<Connection>,
        file: BufReader<File>,
    },
    Live(Vec<worker::Record>),
}

pub struct History {
    source: Source,
    records: Records,
    pub revision: Option<Revision>,
    pub key: String,
    pub len: usize,
}

struct Checkpoint {
    source: String,
    modified: String,
    size: u64,
    indexed: u64,
    fingerprint: i64,
    leaf: Option<String>,
}

// Check the append boundary without storing a sample of the user's transcript.
fn fingerprint(file: &mut BufReader<File>, end: u64) -> Result<i64> {
    let start = end.saturating_sub(4096);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; (end - start) as usize];
    file.read_exact(&mut bytes)?;
    let mut hash = DefaultHasher::new();
    hash.write(&bytes);
    Ok(hash.finish() as i64)
}

impl History {
    pub fn live(id: &str, cwd: &str, records: Vec<worker::Record>) -> Self {
        Self {
            source: Source {
                agent: Agent::Antigravity,
                id: id.into(),
                cwd: cwd.into(),
            },
            len: records.len(),
            records: Records::Live(records),
            revision: None,
            key: format!("local:agy:{id}"),
        }
    }

    pub fn append(&mut self, from: usize, records: Vec<worker::Record>) -> Result<()> {
        let Records::Live(rows) = &mut self.records else {
            anyhow::bail!("Not a live history")
        };
        ensure!(from == rows.len(), "Live history changed. Reopen the chat.");
        rows.extend(records);
        self.len = rows.len();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn sample(agent: Agent, data: &[u8], id: &str, cwd: &str) -> Result<Self> {
        use std::io::Write;
        let mut file = tempfile::tempfile()?;
        file.write_all(data)?;
        file.rewind()?;
        Self::open(Connection::open_in_memory()?, file, agent, id, cwd)
    }

    pub(crate) fn open(
        mut db: Connection,
        file: File,
        agent: Agent,
        id: &str,
        cwd: &str,
    ) -> Result<Self> {
        let meta = file.metadata()?;
        let size = meta.len();
        // Changing visibility or indexed metadata requires a fresh scan.
        let format = match agent {
            Agent::Pi => "pi-v3:",
            Agent::Codex => "codex-v3:",
            Agent::Claude => "claude-v4:",
            Agent::Antigravity => "agy-v1:",
        };
        let source = format!("{format}{}:{}", meta.dev(), meta.ino());
        let modified = format!("{}:{}", meta.mtime(), meta.mtime_nsec());
        let key = format!("local:{}:{id}", agent.id());
        let transcript = Source {
            agent,
            id: id.into(),
            cwd: cwd.into(),
        };
        let mut file = BufReader::new(file);
        let header_end = transcript.start(&mut file)?;
        ensure!(
            size >= header_end,
            "History changed while opening it. Refresh to retry."
        );

        db.execute_batch(include_str!("schema.sql"))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = tx
            .query_row(
                "SELECT source, modified, size, indexed, fingerprint, leaf
             FROM sessions WHERE key = ?1 AND cwd = ?2",
                params![key, cwd],
                |row| {
                    Ok(Checkpoint {
                        source: row.get(0)?,
                        modified: row.get(1)?,
                        size: row.get(2)?,
                        indexed: row.get(3)?,
                        fingerprint: row.get(4)?,
                        leaf: row.get(5)?,
                    })
                },
            )
            .optional()?;
        let mut indexed = header_end;
        let mut leaf = None;
        if let Some(old) = previous
            && old.source == source
            && (header_end..=old.size).contains(&old.indexed)
            && size >= old.size
            && (size > old.size || modified == old.modified)
            && fingerprint(&mut file, old.size)? == old.fingerprint
        {
            indexed = old.indexed;
            // A valid final record can be indexed before its newline arrives.
            if size > old.size && indexed > 0 && indexed == old.size {
                file.seek(SeekFrom::Start(indexed - 1))?;
                let mut boundary = [0; 2];
                file.read_exact(&mut boundary)?;
                if boundary[0] != b'\n' {
                    ensure!(boundary[1] == b'\n', "Invalid history record boundary");
                    indexed += 1;
                }
            }
            leaf = old.leaf;
        } else {
            tx.execute("DELETE FROM edits WHERE session = ?", [&key])?;
            tx.execute("DELETE FROM entries WHERE session = ?", [&key])?;
        }

        let (indexed, leaf) = scan(&tx, &key, &transcript, &mut file, size, indexed, leaf)?;
        let hash = fingerprint(&mut file, size)?;
        tx.execute(
            "INSERT OR REPLACE INTO sessions
             (key, cwd, source, modified, size, indexed, fingerprint, leaf)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![key, cwd, source, modified, size, indexed, hash, leaf],
        )?;
        tx.commit()?;
        // A second Maestro can index a different branch while this view is still open.
        db.execute_batch("BEGIN DEFERRED")?;
        let len = count(&db, &key)?;
        Ok(Self {
            records: Records::File {
                db: Box::new(db),
                file,
            },
            key,
            len,
            revision: Some(Revision::from(&meta)),
            source: transcript,
        })
    }

    pub fn position(&self, id: &str) -> Result<Option<usize>> {
        let Records::File { db, .. } = &self.records else {
            return Ok(id.parse().ok().filter(|&p| p < self.len));
        };
        Ok(db
            .query_row(
                "SELECT position FROM entries WHERE session=? AND id=? AND position IS NOT NULL",
                params![self.key, id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn entry_id(&self, position: usize) -> Result<String> {
        let Records::File { db, .. } = &self.records else {
            ensure!(position < self.len, "No such message");
            return Ok(position.to_string());
        };
        Ok(db.query_row(
            "SELECT id FROM entries WHERE session=? AND position=?",
            params![self.key, position],
            |r| r.get(0),
        )?)
    }

    fn record(&mut self, position: usize) -> Result<(String, Value)> {
        let Records::File { db, file } = &mut self.records else {
            anyhow::bail!("Not a file history")
        };
        let (id, offset, bytes): (String, u64, usize) = db
            .prepare_cached("SELECT id, start, bytes FROM entries WHERE session=? AND position=?")?
            .query_row(params![self.key, position], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        file.seek(SeekFrom::Start(offset))?;
        let mut line = vec![0; bytes];
        file.read_exact(&mut line)?;
        Ok((id, serde_json::from_slice(&line)?))
    }

    pub fn agent(&self) -> Agent {
        self.source.agent
    }

    pub fn edit_position(&self, first: usize, last: usize, forward: bool) -> Result<Option<usize>> {
        let aggregate = if forward { "MIN" } else { "MAX" };
        let db = match &self.records {
            Records::Live(rows) => {
                let mut edits =
                    (first..=last).filter(|&i| rows.get(i).is_some_and(worker::Record::is_edit));
                return Ok(if forward {
                    edits.next()
                } else {
                    edits.next_back()
                });
            }
            Records::File { db, .. } => db,
        };
        Ok(db.query_row(
            &format!(
                "SELECT {aggregate}(position) FROM edits JOIN entries USING(session, id)
                WHERE edits.session=? AND position BETWEEN ? AND ?"
            ),
            params![self.key, first, last],
            |r| r.get(0),
        )?)
    }

    pub fn edit(&mut self, position: usize, emit: impl FnMut(usize, char, &str)) -> Result<()> {
        if let Records::Live(rows) = &self.records {
            rows.get(position)
                .filter(|r| r.is_edit())
                .context("Missing edit")?
                .edit(emit);
            return Ok(());
        }
        let (id, raw) = self.record(position)?;
        let entry = self.source.entry(&raw, None)?.context("Missing edit")?;
        ensure!(entry.id == id && entry.edit, "Edit changed");
        edit::parse(self.agent(), &raw, emit).context("Invalid edit")?;
        Ok(())
    }

    pub fn last_pi_reply(&mut self) -> Result<Option<u64>> {
        if self.len == 0 || self.source.agent != Agent::Pi {
            return Ok(None);
        }
        let (_, entry) = self.record(self.len - 1)?;
        let message = &entry["message"];
        Ok(if message["role"] == "assistant" {
            message["timestamp"].as_u64()
        } else {
            None
        })
    }

    pub fn message(&mut self, position: usize) -> Result<Message> {
        if let Records::Live(rows) = &self.records {
            return Ok(rows.get(position).context("No such message")?.message());
        }
        let (id, entry) = self.record(position)?;
        self.source
            .entry(&entry, None)?
            .filter(|e| e.id == id)
            .and_then(|e| e.message)
            .context("History changed. Refresh to retry.")
    }
}

fn scan(
    db: &Connection,
    key: &str,
    source: &Source,
    file: &mut BufReader<File>,
    size: u64,
    mut indexed: u64,
    mut leaf: Option<String>,
) -> Result<(u64, Option<String>)> {
    file.seek(SeekFrom::Start(indexed))?;
    let mut input = file.take(size - indexed);
    let mut forked = false;
    let mut cwd_matches = leaf.is_some();
    let mut next_position = count(db, key)?;
    let mut line = Vec::new();
    let mut insert = db.prepare(
        "INSERT INTO entries(session, id, parent, start, bytes, visible, position)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    loop {
        line.clear();
        let bytes = input.read_until(b'\n', &mut line)?;
        if bytes == 0 {
            break;
        }
        // The writer may still be appending the last JSONL record.
        let entry: Value = match serde_json::from_slice(&line) {
            Ok(entry) => entry,
            Err(e) if e.is_eof() && !line.ends_with(b"\n") => break,
            Err(e) => return Err(e.into()),
        };
        let start = indexed;
        indexed += bytes as u64;
        let Some(node) = source.entry(&entry, leaf.as_deref())? else {
            continue;
        };
        if source.agent == Agent::Claude {
            cwd_matches = entry["cwd"] == source.cwd;
        }
        let parent = node.parent.as_deref();
        if parent != leaf.as_deref() {
            if let Some(parent) = parent {
                let found: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM entries WHERE session=? AND id=?)",
                    params![key, parent],
                    |r| r.get(0),
                )?;
                ensure!(found, "Broken history branch");
            }
            forked = true;
        }
        let visible = node.message.is_some();
        if node.edit {
            db.execute(
                "INSERT INTO edits(session,id) VALUES (?,?)",
                params![key, node.id],
            )?;
        }
        let position = (visible && !forked).then_some(next_position);
        insert.execute(params![
            key, node.id, parent, start, bytes, visible, position
        ])?;
        next_position += usize::from(visible);
        leaf = Some(node.id);
    }

    // Claude may flush queue metadata before writing the first branch node.
    if source.agent == Agent::Claude && leaf.is_none() {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
    }
    // A Claude session can move projects without changing its UUID.
    ensure!(
        source.agent != Agent::Claude || cwd_matches,
        "No Claude Code branch matching the current directory"
    );
    if forked {
        // Only a branch change needs to renumber the visible path. Ordinary appends are O(new entries).
        db.execute(
            "UPDATE entries SET position=NULL WHERE session=? AND position IS NOT NULL",
            [key],
        )?;
        db.execute(
            "WITH RECURSIVE path(id, parent, start, visible) AS (
                SELECT id, parent, start, visible FROM entries WHERE session=?1 AND id=?2
                UNION ALL
                SELECT e.id, e.parent, e.start, e.visible
                FROM entries e JOIN path p ON e.id=p.parent WHERE e.session=?1
             ), positions AS (
                SELECT id, row_number() OVER (ORDER BY start) - 1 AS pos FROM path WHERE visible
             )
             UPDATE entries SET position=positions.pos FROM positions
             WHERE session=?1 AND entries.id=positions.id",
            params![key, leaf],
        )?;
    }
    Ok((indexed, leaf))
}

fn count(db: &Connection, key: &str) -> rusqlite::Result<usize> {
    db.query_row(
        "SELECT COALESCE(MAX(position) + 1, 0) FROM entries WHERE session=? AND position IS NOT NULL",
        [key],
        |r| r.get(0),
    )
}
