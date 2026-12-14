use std::thread;

use anyhow::{Result, ensure};
use ratatui::{
    Frame, crossterm::event::KeyCode, layout::Rect, style::Stylize, text::Line, widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use crate::{
    Session,
    managed::{self, Action, Review},
};

pub(super) struct Panel {
    ticket: String,
    lookup: Option<thread::JoinHandle<Result<Review>>>,
    review: Option<Review>,
    selected: usize,
    offset: usize,
    page: usize,
    end: usize,
    visible: bool,
    unavailable: Option<String>,
}

impl Panel {
    pub fn open(target: Session, ticket: String) -> Self {
        let id = ticket.clone();
        Self {
            ticket,
            lookup: Some(thread::spawn(move || managed::review(&target, id))),
            review: None,
            selected: 0,
            offset: 0,
            page: 0,
            end: 0,
            visible: false,
            unavailable: None,
        }
    }

    pub fn ready(&self) -> bool {
        self.lookup.as_ref().is_some_and(|job| job.is_finished())
    }

    pub fn refresh(&mut self, ticket: Option<&str>) {
        if self.unavailable.is_some() {
            return;
        }
        if ticket != Some(&self.ticket) {
            // Keep focus until Esc. Enter intended for a withdrawn request must not send a draft.
            self.lookup = None;
            self.review = None;
            self.unavailable = Some(" Request expired or already answered.".into());
        } else if let Some(job) = self.lookup.take_if(|job| job.is_finished()) {
            match job.join() {
                Ok(Ok(review)) => self.review = Some(review),
                Ok(Err(e)) => self.unavailable = Some(format!(" {}", crate::plain(&e.to_string()))),
                Err(_) => self.unavailable = Some(" Cannot load request.".into()),
            }
        }
    }

    pub fn key(&mut self, code: KeyCode) -> Result<Option<Action>> {
        let Some(review) = &self.review else {
            return Ok(None);
        };
        match code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(review.choices.len() - 1),
            KeyCode::PageUp => self.offset = self.offset.saturating_sub(self.page),
            KeyCode::PageDown => self.offset = (self.offset + self.page).min(self.end),
            KeyCode::Enter => {
                ensure!(self.visible, "Resize to see the decision.");
                ensure!(
                    self.selected == 0 || self.offset == self.end,
                    "Page Down to review the full request."
                );
                return Ok(Some(Action::Decide {
                    ticket: self.ticket.clone(),
                    choice: self.selected,
                }));
            }
            _ => {}
        }
        Ok(None)
    }

    pub fn area(&self, body: Rect) -> Rect {
        let height = if let Some(review) = &self.review {
            let needed = review.details.split('\n').count()
                + review.patch.as_deref().map_or(0, |p| p.lines().count())
                + review.choices.len()
                + 4;
            body.height
                .min(needed.max(10).min(u16::MAX as usize) as u16)
        } else {
            1
        };
        Rect {
            y: body.bottom() - height,
            height,
            ..body
        }
    }

    pub fn render(&mut self, frame: &mut Frame, target: &Session, body: Rect) -> &'static str {
        self.visible = false;
        let Some(review) = &self.review else {
            frame.render_widget(
                self.unavailable
                    .as_deref()
                    .unwrap_or(" Checking request…")
                    .yellow(),
                body,
            );
            return " Esc back";
        };
        let width = usize::from(body.width);
        let height = usize::from(body.height);
        let n = review.choices.len();
        if height < n + 2 || width < 12 {
            frame.render_widget(" Resize to review".yellow(), body);
            return " Esc back";
        }
        let mut rows = Vec::new();
        let details = format!(
            "Project: {}\n{}{}",
            target.cwd,
            review.details,
            review.patch.as_deref().unwrap_or_default()
        );
        for line in details.split('\n') {
            let line = visible(line);
            let styled = match line.chars().next() {
                Some('+') => line.green(),
                Some('-') => line.red(),
                _ => line.into(),
            };
            super::markdown::wrap(&mut rows, &Line::from(styled), width);
        }
        self.page = height - n - 1;
        self.end = rows.len().saturating_sub(self.page);
        self.offset = self.offset.min(self.end);
        let shown = rows
            .into_iter()
            .skip(self.offset)
            .take(self.page)
            .collect::<Vec<_>>();
        let mut lines = vec![Line::from(
            format!(" Permission required · {}", target.agent.label())
                .bold()
                .yellow(),
        )];
        lines.extend(shown);
        self.visible = true;
        for (i, label) in review.choices.iter().enumerate() {
            let label = visible(label);
            if label.width() + 2 > width {
                self.visible = false;
            }
            lines.push(if i == self.selected {
                Line::from(format!("› {label}").reversed())
            } else {
                Line::from(format!("  {label}"))
            });
        }
        frame.render_widget(Paragraph::new(lines), body);
        if !self.visible {
            " Widen terminal to review   Esc back"
        } else if self.end > 0 {
            " PgUp/PgDn details   ↑↓ select   Enter confirm   Esc later"
        } else {
            " ↑↓ select   Enter confirm   Esc later"
        }
    }
}

// Never silently remove characters that could change the meaning of a command.
fn visible(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_control()
            || matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{feff}')
        {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_command_characters_cannot_control_or_reorder_the_terminal() {
        assert_eq!(visible("a\u{1b}[2J\r\u{202e}b"), r"a\u{1b}[2J\r\u{202e}b");
    }
}
