use anyhow::Result;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Stylize},
    text::Line,
};

use crate::managed::workers::{Activity, Worker};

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
        title.push_span(format!("   {key} {action}").dim());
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

    #[test]
    fn collapsing_preserves_approval_status_and_gives_space_back_to_history() -> Result<()> {
        let workers = Ok(vec![Worker {
            agent: Agent::Antigravity,
            id: "01234567-abcd-4123-a000-000000000000".into(),
            activity: Activity::Blocked,
            editing: false,
        }]);
        for (width, collapsed, rows) in [(76, false, 2), (76, true, 1), (40, false, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, 10))?;
            terminal.draw(|frame| {
                let area = frame.area();
                let history = render(frame, area, &workers, collapsed, Some("Esc w"));
                assert_eq!(history.height, 10 - rows);
            })?;
            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(text.contains("Needs approval"));
            assert_eq!(text.contains("Antigravity"), rows == 2);
            assert_eq!(text.contains("Esc w"), width == 76);
        }
        Ok(())
    }
}
