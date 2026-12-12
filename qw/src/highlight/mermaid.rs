use std::sync::LazyLock;

use merman::render::Renderer;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme::Theme;

static RENDERER: LazyLock<Renderer> = LazyLock::new(|| {
    Renderer::builder()
        .build()
        .expect("bounded Mermaid renderer configuration")
});

pub fn render(source: &str, theme: &Theme) -> Option<Vec<Line<'static>>> {
    let rendered = RENDERER.render_ascii(source).ok()?;
    Some(
        rendered
            .text
            .lines()
            .map(|line| {
                Line::from(Span::styled(
                    line.to_owned(),
                    Style::default().fg(theme.accent),
                ))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_mermaid_diagram_families() {
        let theme = Theme::from(&crate::config::Config::default());
        let flowchart = render("graph TD\nA[Start] --> B[Finish]", &theme).unwrap();
        assert!(
            flowchart
                .iter()
                .any(|line| { line.spans.iter().any(|span| span.content.contains("Start")) })
        );

        let sequence = render(
            "sequenceDiagram\nparticipant A\nparticipant B\nA->>B: hello",
            &theme,
        )
        .unwrap();
        assert!(
            sequence
                .iter()
                .any(|line| { line.spans.iter().any(|span| span.content.contains("hello")) })
        );
    }
}
