use anyhow::Result;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Stylize},
    text::Line,
};

use crate::managed::workers::{Activity, Worker};

pub(super) struct Panel(String);

impl Panel {
    pub fn open(workers: &[Worker]) -> Option<Self> {
        Some(Self(workers.first()?.id.clone()))
    }

    pub fn selected<'a>(&self, workers: &'a [Worker]) -> Option<&'a Worker> {
        workers.iter().find(|w| w.id == self.0)
    }

    pub fn navigate(&mut self, workers: &[Worker], down: bool) {
        let i = workers.iter().position(|w| w.id == self.0).unwrap_or(0);
        let i = if down { i + 1 } else { i.saturating_sub(1) };
        if let Some(worker) = workers.get(i) {
            self.0.clone_from(&worker.id);
        }
    }

    pub fn render(
        &self,
        frame: &mut Frame,
        tabs: Rect,
        body: Rect,
        workers: &[Worker],
    ) -> &'static str {
        use ratatui::widgets::{List, ListState};
        frame.render_widget(" Workers · this conversation".cyan().bold(), tabs);
        let selected = workers.iter().position(|w| w.id == self.0);
        let rows = workers.iter().map(|w| {
            let (label, color) = status(w);
            let access = if w.editing { "Edit" } else { "Review" };
            Line::from(vec![
                format!("{} · ", w.agent.label()).into(),
                label.fg(color),
                format!(" · {} · {access}", &w.id[..8]).dim(),
            ])
        });
        frame.render_stateful_widget(
            List::new(rows)
                .highlight_symbol("› ")
                .highlight_style(ratatui::style::Style::new().reversed()),
            body,
            &mut ListState::default().with_selected(selected),
        );
        " Enter inspect   x cancel   r retry   Esc back"
    }
}

fn status(worker: &Worker) -> (&'static str, Color) {
    use Activity::*;
    match worker.activity {
        Blocked => ("Needs approval", Color::Yellow),
        Unconfirmed => ("Delivery unknown", Color::Yellow),
        Disconnected => ("Disconnected", Color::Red),
        Pending => ("Result pending", Color::Yellow),
        Failed => ("Failed", Color::Red),
        Working if worker.editing => ("Editing", Color::Green),
        Working => ("Reviewing", Color::Green),
        Waiting => ("Waiting", Color::Gray),
        Cancelled => ("Cancelled", Color::Gray),
        Incomplete => ("Incomplete", Color::Yellow),
        Complete => ("Complete", Color::Green),
    }
}

pub(super) fn render(
    frame: &mut Frame,
    mut area: Rect,
    workers: &Result<Vec<Worker>>,
    collapsed: bool,
    shortcut: Option<&str>,
) -> Rect {
    if area.height < 2 {
        return area;
    }
    let Ok(workers) = workers else {
        area.height -= 1;
        frame.render_widget(
            " Worker status unavailable".yellow(),
            Rect::new(area.x, area.bottom(), area.width, 1),
        );
        return area;
    };
    let Some(first) = workers.first() else {
        return area;
    };
    let count = workers.len();
    let done = workers
        .iter()
        .filter(|w| {
            matches!(
                w.activity,
                Activity::Complete
                    | Activity::Incomplete
                    | Activity::Failed
                    | Activity::Cancelled
                    | Activity::Pending
                    | Activity::Unconfirmed
            )
        })
        .count();
    // Leave room for the transcript even when many children are active.
    let can_expand = area.width >= 56 && area.height >= 3;
    let visible = if collapsed || !can_expand {
        0
    } else {
        count.min(usize::from(area.height / 3).min(5))
    };
    area.height -= visible as u16 + 1;
    let mut row = Rect::new(area.x, area.bottom(), area.width, 1);
    let mut title = Line::from(" Workers  ".cyan().bold());
    if visible == 0 {
        let (label, color) = status(first);
        title.push_span(format!("{done}/{count} · "));
        title.push_span(label.fg(color));
    } else {
        title.push_span(format!("{done} of {count} finished"));
        if visible < count {
            title.push_span(format!(" · {} more", count - visible).dim());
        }
    }
    if can_expand && let Some(key) = shortcut {
        let action = if collapsed { "expand" } else { "collapse" };
        title.push_span(format!("   {key} {action}   /workers").dim());
    }
    frame.render_widget(title, row);
    for worker in workers.iter().take(visible) {
        row.y += 1;
        let (label, color) = status(worker);
        let task = if worker.editing { "Edit" } else { "Review" };
        frame.render_widget(
            Line::from(vec![
                format!("   {:<14}", worker.agent.label()).bold(),
                format!("{task:<7} · {}   ", &worker.id[..8]).dim(),
                label.fg(color),
            ]),
            row,
        );
    }
    area
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Agent;
    use ratatui::{Terminal, backend::TestBackend};

    fn panel(activity: Activity, width: u16, collapsed: bool, rows: u16) -> Result<String> {
        let workers = Ok(vec![Worker {
            agent: Agent::Antigravity,
            id: "01234567-abcd-4123-a000-000000000000".into(),
            activity,
            editing: false,
        }]);
        let mut terminal = Terminal::new(TestBackend::new(width, 10))?;
        terminal.draw(|frame| {
            let history = render(frame, frame.area(), &workers, collapsed, Some("Esc w"));
            assert_eq!(history.height, 10 - rows);
        })?;
        Ok(terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect())
    }

    #[test]
    fn a_finished_review_can_be_incomplete_even_in_the_summary() -> Result<()> {
        let full = panel(Activity::Incomplete, 76, false, 2)?;
        assert!(full.contains("1 of 1 finished") && full.contains("Incomplete"));
        assert!(!full.contains("Complete"));
        assert!(panel(Activity::Incomplete, 40, false, 1)?.contains("1/1 · Incomplete"));
        Ok(())
    }

    #[test]
    fn collapsing_preserves_approval_status_and_gives_space_back_to_history() -> Result<()> {
        for (width, collapsed, rows) in [(76, false, 2), (76, true, 1), (40, false, 1)] {
            let text = panel(Activity::Blocked, width, collapsed, rows)?;
            assert!(text.contains("Needs approval"));
            assert_eq!(text.contains("Antigravity"), rows == 2);
            assert_eq!(text.contains("Esc w"), width == 76);
        }
        Ok(())
    }
}
