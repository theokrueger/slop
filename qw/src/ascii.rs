//! Unicode and truecolor rendering for image attachments in the transcript.

use std::num::NonZeroU32;
use std::sync::Once;

use image::DynamicImage;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// Dense-to-sparse unicode shade blocks. Artem maps brighter pixels to the
/// start of the ramp when not inverted, and darker pixels when inverted.
const UNICODE_RAMP: &str = "█▓▒░ ";

static FORCE_COLORS: Once = Once::new();

/// Render an image as unicode shade art sized to the available width.
///
/// The foreground colors come from artem's ANSI output and are parsed into
/// ratatui spans so the image renders inside the transcript rather than being
/// written directly to the terminal.
pub(crate) fn image_lines(
    image: DynamicImage,
    width: u16,
    theme: &Theme,
    background: Color,
) -> Vec<Line<'static>> {
    // Artem divides by its column count and can upscale a single row to
    // twice the source width when the whole image fits in one tile.
    if width == 0 || image.width() == 0 || image.height() == 0 {
        return Vec::new();
    }
    FORCE_COLORS.call_once(|| colored::control::set_override(true));
    let target_size =
        NonZeroU32::new(u32::from(width.saturating_sub(2))).unwrap_or(NonZeroU32::MIN);
    let image = if image.width() / target_size.get() > image.height() {
        image.thumbnail(target_size.get(), 1)
    } else {
        image
    };
    let config = artem::ConfigBuilder::new()
        .characters(UNICODE_RAMP.to_owned())
        .scale(0.5)
        .color(true)
        .invert(background_is_light(background))
        .target_size(target_size)
        .build();
    let rendered = artem::convert(image, &config);
    rendered
        .lines()
        .map(|line| ansi_line(line, theme))
        .collect()
}

fn background_is_light(color: Color) -> bool {
    match color {
        Color::Rgb(red, green, blue) => {
            u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114 > 127_500
        }
        Color::White
        | Color::LightRed
        | Color::LightGreen
        | Color::LightYellow
        | Color::LightBlue
        | Color::LightMagenta
        | Color::LightCyan => true,
        _ => false,
    }
}

fn ansi_line(line: &str, theme: &Theme) -> Line<'static> {
    let default_style = Style::default().fg(theme.fg);
    let mut spans = Vec::new();
    let mut text = String::new();
    let mut style = default_style;
    let mut chars = line.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\x1b' {
            text.push(character);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            let mut params = String::new();
            for next in chars.by_ref() {
                if next == 'm' {
                    break;
                }
                params.push(next);
            }
            push_span(&mut spans, &mut text, style);
            style = apply_sgr(style, &params, theme);
        }
    }
    push_span(&mut spans, &mut text, style);
    Line::from(spans)
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &mut String, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        text.clear();
        return;
    }
    spans.push(Span::styled(std::mem::take(text), style));
}

fn apply_sgr(mut style: Style, params: &str, theme: &Theme) -> Style {
    let values = params.split(';').collect::<Vec<_>>();
    let mut index = 0;
    while index < values.len() {
        let code = values[index].parse::<u16>().unwrap_or(0);
        match code {
            0 => style = Style::default().fg(theme.fg),
            1 => style = style.add_modifier(Modifier::BOLD),
            2 => style = style.add_modifier(Modifier::DIM),
            3 => style = style.add_modifier(Modifier::ITALIC),
            4 => style = style.add_modifier(Modifier::UNDERLINED),
            22 => {
                style = style.remove_modifier(Modifier::BOLD | Modifier::DIM);
            }
            23 => style = style.remove_modifier(Modifier::ITALIC),
            24 => style = style.remove_modifier(Modifier::UNDERLINED),
            30..=37 => style = style.fg(ansi_named(code - 30, false)),
            38 => {
                let (color, next) = extended_color(&values, index);
                if let Some(color) = color {
                    style = style.fg(color);
                }
                index = next;
                continue;
            }
            39 => style = style.fg(theme.fg),
            40..=47 => style = style.bg(ansi_named(code - 40, false)),
            48 => {
                let (color, next) = extended_color(&values, index);
                if let Some(color) = color {
                    style = style.bg(color);
                }
                index = next;
                continue;
            }
            49 => style = style.bg(Color::Reset),
            90..=97 => style = style.fg(ansi_named(code - 90, true)),
            100..=107 => style = style.bg(ansi_named(code - 100, true)),
            _ => {}
        }
        index += 1;
    }
    style
}

fn extended_color(values: &[&str], start: usize) -> (Option<Color>, usize) {
    match values.get(start + 1).copied() {
        Some("2") => {
            let component = |offset: usize| {
                values
                    .get(start + offset)
                    .and_then(|value| value.parse::<u8>().ok())
            };
            let color = match (component(2), component(3), component(4)) {
                (Some(red), Some(green), Some(blue)) => Some(Color::Rgb(red, green, blue)),
                _ => None,
            };
            (color, start + 5)
        }
        Some("5") => {
            let color = values
                .get(start + 2)
                .and_then(|value| value.parse::<u8>().ok())
                .map(Color::Indexed);
            (color, start + 3)
        }
        _ => (None, start + 1),
    }
}

fn ansi_named(index: u16, bright: bool) -> Color {
    match (index, bright) {
        (0, false) => Color::Black,
        (1, false) => Color::Red,
        (2, false) => Color::Green,
        (3, false) => Color::Yellow,
        (4, false) => Color::Blue,
        (5, false) => Color::Magenta,
        (6, false) => Color::Cyan,
        (7, false) => Color::Gray,
        (0, true) => Color::DarkGray,
        (1, true) => Color::LightRed,
        (2, true) => Color::LightGreen,
        (3, true) => Color::LightYellow,
        (4, true) => Color::LightBlue,
        (5, true) => Color::LightMagenta,
        (6, true) => Color::LightCyan,
        (7, true) => Color::White,
        _ => Color::Reset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;

    #[test]
    fn parses_truecolor_and_basic_ansi_into_spans() {
        let theme = Theme::from(&crate::config::Config::default());
        let line = ansi_line("\x1b[38;2;10;20;30mA\x1b[0m\x1b[31mB\x1b[0m", &theme);
        assert_eq!(line.spans.len(), 2);
        assert_eq!(line.spans[0].content, "A");
        assert_eq!(line.spans[0].style.fg, Some(Color::Rgb(10, 20, 30)));
        assert_eq!(line.spans[1].content, "B");
        assert_eq!(line.spans[1].style.fg, Some(Color::Red));
    }

    #[test]
    fn handles_empty_images_and_wide_strips_in_narrow_views() {
        let theme = Theme::from(&crate::config::Config::default());
        for (width, height, cells) in [(0, 1, 80), (1, 0, 80), (1, 1, 0)] {
            assert!(
                image_lines(
                    DynamicImage::new_rgb8(width, height),
                    cells,
                    &theme,
                    theme.tool_bg
                )
                .is_empty()
            );
        }
        let strip = DynamicImage::new_rgb8(65536, 1);
        assert_eq!(image_lines(strip, 1, &theme, theme.tool_bg).len(), 1);
    }

    #[test]
    fn chooses_unicode_shades_and_colors_for_an_image() {
        let theme = Theme::from(&crate::config::Config::default());
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_fn(8, 8, |x, y| {
            if (x + y) % 2 == 0 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 0])
            }
        }));
        let lines = image_lines(image, 40, &theme, theme.tool_bg);
        assert!(!lines.is_empty());
        let rendered = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(
            rendered.chars().any(|ch| UNICODE_RAMP.contains(ch)),
            "{rendered:?}"
        );
        assert!(
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .any(|span| span.style.fg.is_some_and(|color| color != theme.fg)),
            "expected colored image spans"
        );
    }
}
