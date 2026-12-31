//! The box that reads out a hovered study object, beside the cursor.

use super::super::painting::PaintInputs;
use iced::theme::palette::Extended;
use iced::widget::canvas;
use iced::{Point, Rectangle, Size};

const TEXT_SIZE: f32 = 11.0;
const CHAR_WIDTH: f32 = TEXT_SIZE * 0.65;
const LINE_HEIGHT: f32 = 14.0;
const PADDING: f32 = 6.0;

/// Draws `lines` beside `position`, flipped and clamped to stay inside `plot`.
/// All coordinates are widget-local.
pub(super) fn draw(
    frame: &mut PaintInputs,
    plot: Rectangle,
    position: Point,
    lines: Vec<String>,
    palette: &Extended,
) {
    if lines.is_empty() {
        return;
    }
    let longest = lines.iter().map(|line| line.chars().count()).max();
    let size = Size::new(
        longest.unwrap_or_default() as f32 * CHAR_WIDTH + PADDING * 2.0,
        lines.len() as f32 * LINE_HEIGHT + PADDING * 2.0,
    );
    let gap = 12.0;
    let x = if position.x + gap + size.width <= plot.x + plot.width {
        position.x + gap
    } else {
        (position.x - gap - size.width).max(plot.x)
    };
    let y = (position.y + gap)
        .min(plot.y + plot.height - size.height)
        .max(plot.y);

    frame.with_clip(plot, |frame| {
        frame.fill_rectangle(Point::new(x, y), size, palette.background.strong.color);
        for (index, content) in lines.into_iter().enumerate() {
            frame.fill_text(canvas::Text {
                content,
                position: Point::new(x + PADDING, y + PADDING + index as f32 * LINE_HEIGHT),
                size: TEXT_SIZE.into(),
                font: crate::style::AZERET_MONO,
                color: palette.background.strong.text,
                ..Default::default()
            });
        }
    });
}
