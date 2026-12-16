use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use nix::{
    errno::Errno,
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use tempfile::TempDir;

use crate::history::worker::Change;

pub(super) struct Workspace {
    project: PathBuf,
    source: File,
    dir: TempDir,
    child: File,
    baseline: BTreeMap<String, Option<Document>>,
}

#[derive(PartialEq, Eq)]
struct Document {
    text: String,
    executable: bool,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub(super) enum Kind {
    Create,
    Update,
    Delete,
}

#[derive(serde::Serialize)]
pub(super) struct Proposal {
    pub kind: Kind,
    pub change: Change,
    pub conflict: bool,
}

// Pin each directory separately: O_NOFOLLOW on the last component alone would
// still let a replaced intermediate directory redirect the read.
fn read(root: &File, path: &str) -> Result<Option<Document>> {
    let mut parts = path.split('/').peekable();
    let mut file = root.try_clone()?;
    while let Some(part) = parts.next() {
        let mut flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
        if parts.peek().is_some() {
            flags |= OFlag::O_DIRECTORY;
        }
        file = match openat(&file, part, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::ENOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
    }
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "Expected a regular file with one link"
    );
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    ensure!(!text.contains('\0'), "Binary changes are not supported");
    Ok(Some(Document {
        text,
        executable: meta.mode() & 0o111 != 0,
    }))
}

fn same_directory(path: &Path, pinned: &File) -> Result<bool> {
    let expected = pinned.metadata()?;
    let actual = path.symlink_metadata()?;
    Ok(actual.is_dir() && actual.dev() == expected.dev() && actual.ino() == expected.ino())
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // TempDir removes whatever occupies the original pathname.
        if !matches!(same_directory(self.path(), &self.child), Ok(true)) {
            self.dir.disable_cleanup(true);
        }
    }
}

impl Workspace {
    // The caller supplies only authorized paths. A missing file reserves a
    // possible creation; nothing else from the checkout is copied or returned.
    pub fn prepare(project: &Path, files: &[&str]) -> Result<Self> {
        let project = project.canonicalize()?;
        let source = File::open(&project)?;
        ensure!(source.metadata()?.is_dir(), "Invalid project");
        let tmp = std::env::temp_dir().canonicalize()?;
        ensure!(
            !tmp.starts_with(&project),
            "Workspace would be inside the project"
        );
        let dir = tempfile::Builder::new()
            .prefix("ma-task-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(tmp)?;
        let child = File::open(dir.path())?;
        let mut baseline = BTreeMap::new();
        for &path in files {
            ensure!(
                !path.chars().any(char::is_control)
                    && path.split('/').all(|part| !matches!(part, "" | "." | "..")
                        && !part.eq_ignore_ascii_case(".git")
                        && !part.eq_ignore_ascii_case(".jj")),
                "Invalid workspace path"
            );
            let original = read(&source, path)?;
            let target = dir.path().join(path);
            fs::create_dir_all(target.parent().unwrap())?;
            if let Some(doc) = &original {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(if doc.executable { 0o700 } else { 0o600 })
                    .open(target)?
                    .write_all(doc.text.as_bytes())?;
            }
            ensure!(
                baseline.insert(path.into(), original).is_none(),
                "Duplicate workspace file"
            );
        }
        Ok(Self {
            project,
            source,
            dir,
            child,
            baseline,
        })
    }

    pub fn remove_orphan(path: &Path, cwd: &File) -> Result<()> {
        ensure!(
            path.parent() == Some(std::env::temp_dir().canonicalize()?.as_path())
                && path
                    .file_name()
                    .is_some_and(|s| s.as_encoded_bytes().starts_with(b"ma-task-"))
                && same_directory(path, cwd)?,
            "Orphan workspace changed"
        );
        fs::remove_dir_all(path)?;
        Ok(())
    }

    // An uncertain startup or shutdown must not remove a live worker's cwd.
    pub fn worker_active(&mut self, active: bool) {
        self.dir.disable_cleanup(active);
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn paths(&self) -> Vec<&str> {
        self.baseline.keys().map(String::as_str).collect()
    }

    // Only shorten references to files in this assignment. Keep line anchors
    // and URL escaping, and never interpret a link as a request to read a file.
    pub fn project_references(&self, finding: &str) -> String {
        const ESCAPE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
            .remove(b'/')
            .remove(b'.')
            .remove(b'-')
            .remove(b'_')
            .remove(b'~');
        fn cites(text: &str, path: &str) -> bool {
            let Some(tail) = text.strip_prefix(path) else {
                return false;
            };
            tail.is_empty()
                || tail.starts_with(|c: char| c.is_whitespace() || "`)'\"]>:#,;".contains(c))
                || tail == "."
                || tail.starts_with(". ")
        }

        let Some(root) = self.path().to_str() else {
            return finding.to_owned();
        };
        let mut text = finding.to_owned();
        for prefix in [
            format!("{root}/"),
            format!("file://{}/", utf8_percent_encode(root, ESCAPE)),
        ] {
            let mut offsets = Vec::new();
            for (i, _) in text.rmatch_indices(&prefix) {
                if text[..i].ends_with(|c: char| !c.is_whitespace() && !"`('\"[<".contains(c)) {
                    continue;
                }
                let rest = &text[i + prefix.len()..];
                if self.baseline.keys().any(|path| {
                    cites(rest, path) || cites(rest, &utf8_percent_encode(path, ESCAPE).to_string())
                }) {
                    offsets.push(i);
                }
            }
            for i in offsets {
                text.replace_range(i..i + prefix.len(), "./");
            }
        }
        text
    }

    pub fn proposals(&self) -> Result<Vec<Proposal>> {
        ensure!(
            same_directory(&self.project, &self.source)?
                && same_directory(self.path(), &self.child)?,
            "Workspace identity changed"
        );
        let mut edits = Vec::new();
        for (path, before) in &self.baseline {
            let after = read(&self.child, path)?;
            if &after == before {
                continue;
            }
            let (kind, old, new) = match (before, &after) {
                (Some(a), Some(b)) => {
                    ensure!(a.executable == b.executable, "Executable flag changed");
                    (Kind::Update, a.text.as_str(), b.text.as_str())
                }
                (Some(a), None) => (Kind::Delete, a.text.as_str(), ""),
                (None, Some(b)) => {
                    ensure!(!b.executable, "Executable creation not supported");
                    (Kind::Create, "", b.text.as_str())
                }
                (None, None) => unreachable!(),
            };
            edits.push(Proposal {
                kind,
                change: Change::from_text(path, old, new),
                conflict: read(&self.source, path)? != *before,
            });
        }
        Ok(edits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn proposals_include_only_child_edits_and_report_stale_parent_files() -> Result<()> {
        let project = tempfile::tempdir()?;
        let source = project.path();
        fs::create_dir(source.join("src"))?;
        fs::write(source.join("src/main.rs"), "uncommitted\n")?;
        fs::write(source.join("remove"), "old\n")?;
        fs::write(source.join("private"), "not in scope")?;
        let files = ["src/main.rs", "remove", "new file"];
        let a = Workspace::prepare(source, &files)?;
        let b = Workspace::prepare(source, &files)?;
        assert!(!a.path().join("private").exists());
        assert!(a.proposals()?.is_empty());
        fs::write(a.path().join("src/main.rs"), "child\n")?;
        fs::remove_file(a.path().join("remove"))?;
        fs::write(a.path().join("new file"), "created\n")?;
        assert!(b.proposals()?.is_empty());
        assert_eq!(
            fs::read_to_string(source.join("src/main.rs"))?,
            "uncommitted\n"
        );
        assert!(source.join("remove").exists());
        assert!(!source.join("new file").exists());

        fs::write(source.join("src/main.rs"), "parent continued\n")?;
        fs::write(source.join("new file"), "parent created\n")?;
        let edits = a.proposals()?;
        assert_eq!(edits.len(), 3);
        assert_eq!(edits[0].kind, Kind::Create);
        assert!(edits[0].conflict);
        assert_eq!(edits[1].kind, Kind::Delete);
        assert!(!edits[1].conflict);
        assert_eq!(edits[2].kind, Kind::Update);
        assert!(edits[2].conflict);
        let patch = edits[2].change.review().unwrap();
        assert!(patch.contains("src/main.rs") && patch.contains("-uncommitted\n+child"));
        assert!(!patch.contains("parent continued"));
        let dir = a.path().to_owned();
        drop(a);
        assert!(!dir.exists() && b.path().is_dir());
        assert_eq!(
            fs::read_to_string(source.join("src/main.rs"))?,
            "parent continued\n"
        );
        Ok(())
    }

    #[test]
    fn only_assigned_file_references_use_project_paths() -> Result<()> {
        let project = tempfile::tempdir()?;
        let copy = Workspace::prepare(project.path(), &["src/a b.rs", "main.rs"])?;
        let dir = copy.path().display();
        let other = format!(
            "{dir}/main.rs.bak {dir}/../main.rs {dir}/other https://host{dir}/main.rs {dir}/main.rs/sub"
        );
        let input =
            format!("See [a](file://{dir}/src/a%20b.rs#L1) and {dir}/src/a b.rs:9.\n{other}");
        assert_eq!(
            copy.project_references(&input),
            format!("See [a](./src/a%20b.rs#L1) and ./src/a b.rs:9.\n{other}")
        );
        Ok(())
    }

    #[test]
    fn orphan_cleanup_never_removes_a_replacement_directory() -> Result<()> {
        let project = tempfile::tempdir()?;
        let copy = Workspace::prepare(project.path(), &[])?;
        let moved = project.path().join("moved");
        fs::rename(copy.path(), &moved)?;
        fs::create_dir(copy.path())?;
        assert!(Workspace::remove_orphan(copy.path(), &copy.child).is_err());
        assert!(copy.path().is_dir());
        fs::remove_dir(copy.path())?;
        symlink(&moved, copy.path())?;
        assert!(Workspace::remove_orphan(copy.path(), &copy.child).is_err());
        fs::remove_file(copy.path())?;
        Ok(())
    }

    #[test]
    fn scratch_is_private_and_a_replaced_checkout_cannot_receive_a_result() -> Result<()> {
        let project = tempfile::tempdir()?;
        let source = project.path().join("source");
        fs::create_dir(&source)?;
        let workspace = Workspace::prepare(&source, &["new"])?;
        assert_eq!(workspace.path().metadata()?.mode() & 0o777, 0o700);
        fs::write(workspace.path().join("new"), "proposed")?;
        fs::rename(&source, project.path().join("moved"))?;
        fs::create_dir(&source)?;
        assert!(workspace.proposals().is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires Git and Jujutsu CLIs"]
    fn real_checkouts_keep_their_working_state_and_repository_metadata() -> Result<()> {
        for (git, jj) in [(true, false), (false, true), (true, true)] {
            let root = tempfile::tempdir()?;
            let project = root.path().join("checkout");
            fs::create_dir(&project)?;
            let vcs = |args: &[&str]| -> Result<Vec<u8>> {
                let output = std::process::Command::new(if jj { "jj" } else { "git" })
                    .current_dir(&project)
                    .env_clear()
                    .env("PATH", std::env::var_os("PATH").unwrap())
                    .env("HOME", root.path())
                    .env("JJ_USER", "Workspace Test")
                    .env("JJ_EMAIL", "test@example.invalid")
                    .args(args)
                    .output()?;
                ensure!(
                    output.status.success(),
                    "Fixture command failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(output.stdout)
            };
            if jj {
                vcs(&[
                    "git",
                    "init",
                    if git { "--colocate" } else { "--no-colocate" },
                ])?;
                fs::write(project.join("example"), "before snapshot\n")?;
                vcs(&["status"])?;
            } else {
                vcs(&["init", "--quiet"])?;
            }
            assert_eq!(project.join(".git").exists(), git);
            assert_eq!(project.join(".jj").exists(), jj);
            let revision = || {
                if jj {
                    vcs(&[
                        "op",
                        "log",
                        "--ignore-working-copy",
                        "-n1",
                        "--no-graph",
                        "-T",
                        "id",
                    ])
                } else {
                    vcs(&["--no-optional-locks", "status", "--porcelain"])
                }
            };
            fs::write(project.join("example"), "pending edits\n")?;
            let before = revision()?;
            let child = Workspace::prepare(&project, &["example"])?;
            assert!(!child.path().join(".git").exists() && !child.path().join(".jj").exists());
            assert_eq!(
                fs::read_to_string(child.path().join("example"))?,
                "pending edits\n"
            );
            fs::write(child.path().join("example"), "proposed\n")?;
            let edits = child.proposals()?;
            assert_eq!(edits.len(), 1);
            assert!(!edits[0].conflict);
            assert!(
                edits[0]
                    .change
                    .review()
                    .unwrap()
                    .contains("-pending edits\n+proposed")
            );
            drop(child);
            assert_eq!(
                fs::read_to_string(project.join("example"))?,
                "pending edits\n"
            );
            assert_eq!(revision()?, before);
        }
        Ok(())
    }

    #[test]
    fn unconfirmed_shutdown_retains_the_workspace() -> Result<()> {
        let project = tempfile::tempdir()?;
        let mut workspace = Workspace::prepare(project.path(), &[])?;
        let path = workspace.path().to_owned();
        workspace.worker_active(true);
        drop(workspace);
        assert!(path.is_dir());
        fs::remove_dir(path)?;
        Ok(())
    }

    #[test]
    fn cleanup_does_not_remove_a_replacement_directory() -> Result<()> {
        let project = tempfile::tempdir()?;
        let workspace = Workspace::prepare(project.path(), &["example"])?;
        let location = workspace.path().to_owned();
        fs::rename(&location, project.path().join("moved"))?;
        fs::create_dir(&location)?;
        fs::write(location.join("unrelated"), "keep")?;
        assert!(workspace.proposals().is_err());
        drop(workspace);
        let kept = location.join("unrelated").exists();
        if kept {
            fs::remove_dir_all(location)?;
        }
        assert!(kept);
        Ok(())
    }

    #[test]
    fn refuses_repository_metadata_and_links_before_and_after_launch() -> Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/a"), "original")?;
        symlink("src", root.join("alias"))?;
        for name in [
            "../escape",
            "/absolute",
            "alias/a",
            ".jj/repo",
            "nested/.GIT/config",
            "src/../b",
            "src//a",
        ] {
            assert!(Workspace::prepare(root, &[name]).is_err(), "{name}");
        }
        let workspace = Workspace::prepare(root, &["src/a"])?;
        fs::remove_dir_all(workspace.path().join("src"))?;
        symlink(root.join("src"), workspace.path().join("src"))?;
        assert!(workspace.proposals().is_err());
        let workspace = Workspace::prepare(root, &["src/a"])?;
        let file = workspace.path().join("src/a");
        fs::remove_file(&file)?;
        fs::hard_link(root.join("src/a"), file)?;
        assert!(workspace.proposals().is_err());
        Ok(())
    }
}
