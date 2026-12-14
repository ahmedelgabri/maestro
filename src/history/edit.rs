use serde_json::Value;

use crate::Agent;

// The index counts changes without collecting file contents. Only an expanded row renders them.
pub(super) fn parse(
    agent: Agent,
    raw: &Value,
    mut emit: impl FnMut(usize, char, &str),
) -> Option<(usize, usize)> {
    let mut patch = Patch::new(&mut emit);
    match agent {
        Agent::Pi => {
            let message = &raw["message"];
            if message["role"] != "toolResult"
                || message["toolName"] != "edit"
                || message["isError"] != false
            {
                return None;
            }
            patch.unified(None, message["details"]["patch"].as_str()?)?;
        }
        Agent::Claude => {
            let blocks = raw["message"]["content"].as_array()?;
            if raw["type"] != "user"
                || blocks.len() != 1
                || blocks[0]["type"] != "tool_result"
                || blocks[0]["is_error"] == true
            {
                return None;
            }
            let result = &raw["toolUseResult"];
            (patch.emit)(0, '@', result["filePath"].as_str()?);
            if result["type"] == "create" {
                patch.file('+', result["content"].as_str()?);
            } else {
                for hunk in result["structuredPatch"].as_array()? {
                    patch.old = hunk["oldStart"].as_u64()?.try_into().ok()?;
                    patch.new = hunk["newStart"].as_u64()?.try_into().ok()?;
                    for line in hunk["lines"].as_array()? {
                        patch.line(line.as_str()?)?;
                    }
                }
            }
        }
        Agent::Codex => {
            let item = &raw["payload"]["item"];
            if item["type"] != "FileChange" || item["status"] != "completed" {
                return None;
            }
            for (path, change) in item["changes"].as_object()? {
                match change["type"].as_str()? {
                    "update" => patch.unified(
                        Some(change["move_path"].as_str().unwrap_or(path)),
                        change["unified_diff"].as_str()?,
                    )?,
                    kind @ ("add" | "delete") => {
                        (patch.emit)(0, '@', path);
                        patch.file(
                            if kind == "add" { '+' } else { '-' },
                            change["content"].as_str()?,
                        );
                    }
                    _ => return None,
                }
            }
        }
        Agent::Antigravity => return None,
    }
    (patch.added + patch.removed > 0).then_some((patch.added, patch.removed))
}

struct Patch<'a> {
    emit: &'a mut dyn FnMut(usize, char, &str),
    added: usize,
    removed: usize,
    old: usize,
    new: usize,
}

pub(super) fn changes(
    changes: &[super::worker::Change],
    mut emit: impl FnMut(usize, char, &str),
) -> (usize, usize) {
    let mut patch = Patch::new(&mut emit);
    for change in changes {
        patch.unified(Some(&change.path), &change.patch);
    }
    (patch.added, patch.removed)
}

impl<'a> Patch<'a> {
    fn new(emit: &'a mut dyn FnMut(usize, char, &str)) -> Self {
        Self {
            emit,
            added: 0,
            removed: 0,
            old: 0,
            new: 0,
        }
    }

    fn file(&mut self, sign: char, content: &str) {
        for (index, line) in content.lines().enumerate() {
            if sign == '+' {
                self.added += 1;
            } else {
                self.removed += 1;
            }
            (self.emit)(index + 1, sign, line);
        }
    }

    fn unified(&mut self, path: Option<&str>, patch: &str) -> Option<()> {
        // Skip file headers by position: changed source lines can also start with +++ or ---.
        let mut lines = patch.lines().peekable();
        let header = if lines.peek()?.starts_with("--- ") {
            lines.next()?;
            Some(lines.next()?.strip_prefix("+++ ")?)
        } else {
            None
        };
        (self.emit)(0, '@', path.or(header)?);
        let mut in_hunk = false;
        for line in lines {
            if let Some(header) = line.strip_prefix("@@ -") {
                let (ranges, _) = header.split_once(" @@")?;
                let (left, right) = ranges.split_once(" +")?;
                self.old = left.split(',').next()?.parse().ok()?;
                self.new = right.split(',').next()?.parse().ok()?;
                in_hunk = true;
            } else if in_hunk {
                self.line(line)?;
            } else {
                return None;
            }
        }
        Some(())
    }

    fn line(&mut self, line: &str) -> Option<()> {
        if line == r"\ No newline at end of file" {
            return Some(());
        }
        let sign = line.chars().next()?;
        match sign {
            '+' => self.added += 1,
            '-' => self.removed += 1,
            ' ' => {}
            _ => return None,
        }
        (self.emit)(
            if sign == '-' { self.old } else { self.new },
            sign,
            &line[1..],
        );
        if sign != '+' {
            self.old = self.old.checked_add(1)?;
        }
        if sign != '-' {
            self.new = self.new.checked_add(1)?;
        }
        Some(())
    }
}
