use std::sync::LazyLock;

use merman::render::Renderer;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

static RENDERER: LazyLock<Renderer> = LazyLock::new(|| {
    Renderer::builder()
        .build()
        .expect("bounded Mermaid renderer configuration")
});

pub fn render(source: &str) -> Option<Vec<Line<'static>>> {
    let rendered = RENDERER.render_ascii(source).ok()?;
    Some(
        rendered
            .text
            .lines()
            .map(|line| {
                Line::from(Span::styled(
                    line.to_owned(),
                    Style::default().fg(Color::Rgb(0x6c, 0x71, 0xc4)),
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
        let flowchart = render("graph TD\nA[Start] --> B[Finish]").unwrap();
        assert!(
            flowchart
                .iter()
                .any(|line| { line.spans.iter().any(|span| span.content.contains("Start")) })
        );

        let sequence =
            render("sequenceDiagram\nparticipant A\nparticipant B\nA->>B: hello").unwrap();
        assert!(
            sequence
                .iter()
                .any(|line| { line.spans.iter().any(|span| span.content.contains("hello")) })
        );
    }
}
