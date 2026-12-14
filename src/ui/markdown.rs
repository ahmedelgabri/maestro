use ratatui::{
    style::Style,
    text::{Line, Span, StyledGrapheme},
};
use tui_markdown::{Options, StyleSheet};
use unicode_width::UnicodeWidthStr;

#[derive(Clone)]
struct ChatStyle;

impl StyleSheet for ChatStyle {
    fn heading(&self, _: u8) -> Style {
        Style::new().bold().cyan()
    }

    fn heading_marker(&self, _: u8) -> &str {
        ""
    }

    fn code(&self) -> Style {
        Style::new().yellow()
    }
}

pub(super) fn append(rows: &mut Vec<Line<'static>>, input: &str, width: usize) {
    let options = Options::new(ChatStyle).table_width(width as u16);
    let text = tui_markdown::from_str_with_options(input, &options);
    for mut line in text.lines {
        // Markdown entities can reintroduce control characters after history sanitization.
        for span in &mut line.spans {
            if span.content.contains(char::is_control) {
                span.content = crate::plain(&span.content).into();
            }
        }
        wrap(rows, &line, width);
    }
}

// The viewport scrolls by physical rows, so wrapping must happen before caching, not in Paragraph.
pub(super) fn wrap(rows: &mut Vec<Line<'static>>, line: &Line<'_>, width: usize) {
    let mut row = Vec::new();
    let mut used = 0;
    let mut boundary = None;
    for g in line.styled_graphemes(Style::default()) {
        let cells = g.symbol.width();
        if !row.is_empty() && used + cells > width {
            let (cut, columns) = if g.is_whitespace() {
                (row.len(), used)
            } else {
                boundary.unwrap_or((row.len(), used))
            };
            rows.push(owned_line(row.drain(..cut)));
            used -= columns;
            boundary = None;
            if g.is_whitespace() {
                continue;
            }
        }
        used += cells;
        if g.is_whitespace() {
            boundary = Some((row.len() + 1, used));
        }
        row.push(g);
    }
    if !row.is_empty() || line.width() == 0 {
        rows.push(owned_line(row));
    }
}

fn owned_line<'a>(graphemes: impl IntoIterator<Item = StyledGrapheme<'a>>) -> Line<'static> {
    let mut line = Line::default();
    for g in graphemes {
        if let Some(last) = line.spans.last_mut()
            && last.style == g.style
        {
            last.content.to_mut().push_str(g.symbol);
        } else {
            line.push_span(Span::styled(g.symbol.to_owned(), g.style));
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Modifier};

    #[test]
    fn prose_wraps_at_cell_boundaries_without_losing_styles_or_decoding_terminal_commands() {
        let mut rows = Vec::new();
        append(&mut rows, "# Result\n\n**bold** `界界` &#27;[31m", 7);
        assert_eq!(rows[0].to_string(), "Result");
        assert!(
            rows.iter()
                .all(|l| l.width() <= 7 && !l.to_string().contains(char::is_control))
        );
        let spans: Vec<_> = rows.iter().flat_map(|l| &l.spans).collect();
        assert!(
            spans.iter().any(
                |s| s.content.contains("bold") && s.style.add_modifier.contains(Modifier::BOLD)
            )
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content.contains("界界") && s.style.fg == Some(Color::Yellow))
        );
    }

    #[test]
    fn fenced_code_keeps_indentation_and_syntax_colors_with_a_literal_fallback() {
        let mut rows = Vec::new();
        append(
            &mut rows,
            "```rust\n    let answer = 42;\n```\n\n```unknown-lang\n**literal**\n```",
            40,
        );
        let code = rows
            .iter()
            .find(|l| l.to_string() == "    let answer = 42;")
            .unwrap();
        let colors: std::collections::HashSet<_> =
            code.spans.iter().filter_map(|s| s.style.fg).collect();
        assert!(colors.len() > 1);
        assert!(rows.iter().any(|l| l.to_string() == "**literal**"));
    }
}
