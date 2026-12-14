use crate::{Message, plain_lines};
use serde::{Deserialize, Serialize};

// The live worker retains only public messages and structured changes, never ACP envelopes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Record {
    User(String),
    Reply(String),
    Tool {
        name: String,
        success: bool,
        changes: Vec<Change>,
    },
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub(super) path: String,
    pub(super) patch: String,
}

impl Change {
    pub fn review(&self) -> Option<String> {
        (!self.patch.is_empty()).then(|| format!("\n{}\n{}", self.path, self.patch))
    }

    pub fn from_text(path: &str, old: &str, new: &str) -> Self {
        // Retain only the changed hunks, not two copies of the entire file.
        let patch = similar::TextDiff::from_lines(old, new)
            .unified_diff()
            .to_string();
        Self {
            path: path.into(),
            patch,
        }
    }
}

impl Record {
    pub(super) fn message(&self) -> Message {
        let (author, text) = match self {
            Self::User(text) => ("You", plain_lines(text)),
            Self::Reply(text) => ("Antigravity", plain_lines(text)),
            Self::Error => (
                "Antigravity error",
                "Antigravity could not complete this turn. Check the connection and agent profile."
                    .into(),
            ),
            Self::Tool { name, success, .. } => {
                let text = if !success {
                    format!("{name} · failed")
                } else if self.is_edit() {
                    let (add, remove) = self.edit(|_, _, _| {});
                    format!("edit · ok · +{add} -{remove}")
                } else {
                    format!("{name} · ok")
                };
                ("Tool", text)
            }
        };
        Message { author, text }
    }

    pub(super) fn is_edit(&self) -> bool {
        matches!(self, Self::Tool{success:true,changes,..} if !changes.is_empty())
    }

    pub(super) fn edit(&self, emit: impl FnMut(usize, char, &str)) -> (usize, usize) {
        match self {
            Self::Tool {
                success: true,
                changes,
                ..
            } => super::edit::changes(changes, emit),
            _ => (0, 0),
        }
    }
}
