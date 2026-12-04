//! What a Surface shows where its content would be: nothing yet, nothing found, or what failed.
//! One block, so a Surface's "nothing here" reads the same whichever file drew it.

use kanade_runtime::{Center, Column, Rectangle, Size, Text, Widget, children};

use crate::theme;

/*
 * `icon`, `title`, `detail` and `extra` in the middle of `width` by `height`: the title in the
 * body's ink, the detail quieter and elided only when it does not fit, since elided text fills its
 * width
 */
pub fn block(
    icon: Box<dyn Widget>,
    title: &str,
    detail: &str,
    extra: Vec<Box<dyn Widget>>,
    width: f32,
    height: f32,
) -> Rectangle {
    let mut lines = children![
        icon,
        Text::new(title)
            .size(theme::text::BODY)
            .color(theme::island().on_surface)
            .weight(theme::text::SEMIBOLD),
    ];

    if !detail.is_empty() {
        let text = Text::new(detail)
            .size(theme::text::LABEL_SMALL)
            .color(theme::island().on_surface_variant)
            .weight(theme::text::MEDIUM);

        lines.push(Box::new(match text.width() {
            Size::Fixed(natural) if natural <= width => text,
            _ => text.elide(),
        }));
    }

    lines.extend(extra);

    Rectangle::new()
        .width(width)
        .height(height)
        .align_child(Center, Center)
        .child(Column::new(lines).gap(6.0).align(Center))
}
