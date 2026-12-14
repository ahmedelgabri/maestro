use serde::{Deserialize, Serialize};

use crate::plain;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub provider: String,
    pub id: String,
    pub effort: Option<String>,
}

impl Model {
    pub fn same_model(&self, other: &Self) -> bool {
        self.provider == other.provider && self.id == other.id
    }

    // Only a selection can defer to the native default. Prompt checks use exact equality.
    pub fn accepts(&self, actual: &Self) -> bool {
        self.same_model(actual) && (self.effort.is_none() || self.effort == actual.effort)
    }

    pub(super) fn variants<'a>(self, levels: impl Iterator<Item = &'a str>) -> Vec<Self> {
        let mut variants: Vec<_> = levels
            .filter(|s| !s.is_empty())
            .map(|s| Self {
                effort: Some(s.into()),
                ..self.clone()
            })
            .collect();
        if variants.is_empty() {
            variants.push(self);
        }
        variants
    }

    pub fn title(&self) -> String {
        let id = plain(&self.id);
        let mut parts: Vec<_> = id
            .split(['-', '_'])
            .filter(|s| !s.is_empty())
            .map(word)
            .collect();
        match parts.as_slice() {
            [family, version, ..]
                if family == "GPT" && version.starts_with(|c: char| c.is_ascii_digit()) =>
            {
                let name = format!("GPT-{version}");
                parts.splice(..2, [name]);
            }
            [family, _, major, minor, ..]
                if family == "Claude"
                    && major.len() == 1
                    && minor.len() == 1
                    && major.parse::<u8>().is_ok()
                    && minor.parse::<u8>().is_ok() =>
            {
                let version = format!("{major}.{minor}");
                parts.splice(2..4, [version]);
            }
            _ => {}
        }
        parts.join(" ")
    }

    pub fn provider_label(&self) -> String {
        match self.provider.as_str() {
            "antigravity" if self.id.starts_with("gemini-") => "Google".into(),
            "antigravity" if self.id.starts_with("claude-") => "Anthropic".into(),
            "firstParty" => "Anthropic".into(),
            "openai" => "OpenAI".into(),
            "openai-codex" => "OpenAI Codex".into(),
            other => word(&plain(other)),
        }
    }

    pub fn effort_label(&self) -> Option<String> {
        self.effort.as_deref().map(|s| match s {
            "xhigh" => "Extra High".into(),
            _ => word(&plain(s)),
        })
    }

    pub fn label(&self) -> String {
        let mut name = self.title();
        if let Some(level) = self.effort_label() {
            name.push_str(" · ");
            name.push_str(&level);
        }
        name
    }

    pub fn search(&self) -> String {
        let mut raw = format!("{}/{}", self.provider, self.id);
        if self.provider == "antigravity"
            && let Some(level) = &self.effort
        {
            raw.push('-');
            raw.push_str(level);
        }
        raw
    }
}

fn word(s: &str) -> String {
    if s == "gpt" {
        return "GPT".into();
    }
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn labels_do_not_change_native_identity_or_accept_a_different_effort() {
        let model = Model {
            provider: "firstParty".into(),
            id: "claude-opus-5-5".into(),
            effort: Some("xhigh".into()),
        };
        assert_eq!(model.label(), "Claude Opus 5.5 · Extra High");
        let gpt = Model {
            provider: "openai".into(),
            id: "gpt-6.3-astra".into(),
            effort: None,
        };
        assert_eq!(gpt.label(), "GPT-6.3 Astra");
        let mut other = model.clone();
        other.effort = Some("high".into());
        assert!(!model.accepts(&other));
        other.effort = None;
        assert!(other.accepts(&model));
        assert_ne!(other, model);
        other.provider = "other".into();
        assert!(!other.accepts(&model));
    }
}
