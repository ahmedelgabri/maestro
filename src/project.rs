use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;

pub fn resolve(path: &Path) -> Result<String> {
    let path = path
        .canonicalize()
        .context("Cannot open project directory")?;
    ensure!(path.is_dir(), "Not a directory");
    let path = path.to_str().context("Non-UTF-8 project directory")?;
    ensure!(
        !path.chars().any(char::is_control),
        "Invalid project directory"
    );
    Ok(path.to_owned())
}

pub fn remember(db: &Connection, cwd: &str) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS recent_projects (path TEXT PRIMARY KEY)")?;
    db.execute(
        "INSERT OR REPLACE INTO recent_projects(path) VALUES (?)",
        [cwd],
    )?;
    db.execute(
        "DELETE FROM recent_projects WHERE rowid NOT IN
        (SELECT rowid FROM recent_projects ORDER BY rowid DESC LIMIT 10)",
        [],
    )?;
    Ok(())
}

pub fn directories(db: &Connection, cwd: &str) -> Result<Vec<(String, String)>> {
    let dir = Path::new(cwd);
    let mut rows = vec![("./   This directory".into(), cwd.to_owned())];
    if let Some(parent) = dir.parent() {
        rows.push(("../".into(), parent.to_string_lossy().into_owned()));
    }
    let mut recent = db.prepare("SELECT path FROM recent_projects ORDER BY rowid DESC")?;
    for path in recent.query_map([], |row| row.get::<_, String>(0))? {
        let path = path?;
        let p = Path::new(&path);
        if p != dir && p.parent() != Some(dir) && dir.parent() != Some(p) && p.is_dir() {
            rows.push((format!("Recent · {}", crate::plain(&path)), path));
        }
    }
    let start = rows.len();
    for entry in dir.read_dir().context("Cannot list project directory")? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.chars().any(char::is_control) && entry.path().is_dir() {
            rows.push((
                format!("{name}/"),
                entry.path().to_string_lossy().into_owned(),
            ));
        }
    }
    rows[start..].sort_unstable();
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_projects_survive_reopening_without_duplicates_or_missing_directories() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("state.sqlite3");
        let db = Connection::open(&path)?;
        let mut dirs = Vec::new();
        for name in ["current", "second repo", "third", "gone"] {
            let dir = root.path().join(name);
            std::fs::create_dir(&dir)?;
            let cwd = resolve(&dir)?;
            remember(&db, &cwd)?;
            dirs.push(cwd);
        }
        remember(&db, &dirs[1])?;
        drop(db);
        std::fs::remove_dir(&dirs[3])?;
        let entries = directories(&Connection::open(&path)?, &dirs[0])?;
        let recent: Vec<_> = entries
            .iter()
            .filter(|(s, _)| s.contains("Recent"))
            .map(|(_, p)| p)
            .collect();
        assert_eq!(recent, [&dirs[1], &dirs[2]]);
        assert!(resolve(&path).is_err());
        assert!(resolve(Path::new(&dirs[3])).is_err());
        Ok(())
    }
}
