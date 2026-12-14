use std::{env, fs, os::unix::fs::DirBuilderExt, path::PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use crate::{Session, plain};

pub fn cache() -> Result<Connection> {
    open(directory("XDG_CACHE_HOME", ".cache")?, "index.sqlite3")
}

pub fn state() -> Result<Connection> {
    open(state_dir()?, "state.sqlite3")
}

pub fn state_dir() -> Result<PathBuf> {
    directory("XDG_STATE_HOME", ".local/state")
}

fn directory(var: &str, fallback: &str) -> Result<PathBuf> {
    let dir = env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::home_dir().map(|p| p.join(fallback)))
        .context("Cannot locate Maestro storage")?
        .join("maestro");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir)
}

fn open(dir: PathBuf, name: &str) -> Result<Connection> {
    let path = dir.join(name);
    Connection::open(&path).with_context(|| format!("Cannot open {}", path.display()))
}

#[derive(Default)]
pub struct Mark {
    pub starred: bool,
    pub tags: String,
}

pub fn marks(db: &Connection, sessions: &[Session]) -> Result<Vec<Mark>> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS marks (
        session TEXT PRIMARY KEY,
        starred INTEGER NOT NULL DEFAULT 0,
        tags TEXT NOT NULL DEFAULT ''
    )",
    )?;
    let mut query = db.prepare("SELECT starred, tags FROM marks WHERE session = ?")?;
    sessions
        .iter()
        .map(|session| {
            let mark = query
                .query_row([session.key()], |row| {
                    Ok(Mark {
                        starred: row.get(0)?,
                        tags: plain(&row.get::<_, String>(1)?),
                    })
                })
                .optional()?;
            Ok(mark.unwrap_or_default())
        })
        .collect()
}

pub fn toggle_star(db: &Connection, key: &str) -> Result<()> {
    db.execute(
        "INSERT INTO marks(session, starred) VALUES (?, 1)
         ON CONFLICT(session) DO UPDATE SET starred = NOT starred",
        [key],
    )?;
    Ok(())
}

pub fn set_tags(db: &Connection, key: &str, input: &str) -> Result<()> {
    let mut tags = Vec::new();
    for tag in input
        .split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
    {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    db.execute(
        "INSERT INTO marks(session, tags) VALUES (?, ?)
         ON CONFLICT(session) DO UPDATE SET tags = excluded.tags",
        [key, &tags.join(", ")],
    )?;
    Ok(())
}
