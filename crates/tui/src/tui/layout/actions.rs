//! Action rows use the same positions for painting and mouse dispatch.
//! Preserve the caller's slot order, including when a row wraps.
use super::*;

pub(crate) struct ActionBar {
    items: Vec<(Rect, String, usize)>,
    width: u16,
    inline: bool,
}

impl ActionBar {
    pub(crate) fn new<'a>(width: u16, labels: impl IntoIterator<Item = &'a str>) -> Self {
        Self::mapped(width, labels.into_iter().enumerate())
    }

    pub(crate) fn mapped<'a>(
        width: u16,
        labels: impl IntoIterator<Item = (usize, &'a str)>,
    ) -> Self {
        let (mut x, mut y) = (0u16, 0u16);
        let items = labels
            .into_iter()
            .map(|(slot, label)| {
                let text = if label.starts_with('[') {
                    label.to_owned()
                } else {
                    format!("[{label}]")
                };
                let len = UnicodeWidthStr::width(text.as_str()).min(width as usize) as u16;
                if x > 0 && x.saturating_add(len) > width {
                    x = 0;
                    y += 1;
                }
                let rect = Rect::new(x, y, len, 1);
                x = rect.right().saturating_add(2);
                (rect, text, slot)
            })
            .collect();
        Self {
            items,
            width,
            inline: false,
        }
    }

    /// Keep a destructive last action next to the others. Used where it is one
    /// of the expected answers rather than a rarely needed extra.
    pub(crate) fn inline(mut self) -> Self {
        self.inline = true;
        self
    }

    pub(crate) fn height(&self) -> u16 {
        self.items.last().map_or(0, |(r, _, _)| r.bottom())
    }

    pub(crate) fn split(&self, area: Rect) -> [Rect; 2] {
        Layout::vertical([Constraint::Min(0), Constraint::Length(self.height())]).areas(area)
    }

    /// Splits a list screen into its content and a bordered actions panel
    /// sized for this row; render the row there with [`Self::render_panel`].
    pub(crate) fn split_panel(&self, area: Rect) -> [Rect; 2] {
        Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(self.height().saturating_add(2)),
        ])
        .areas(area)
    }

    /// Renders the row inside the shared actions panel. `focused` means
    /// keyboard focus is in the panel rather than in the list above it.
    pub(crate) fn render_panel(
        self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        ui: &mut UiLayout,
        focused: bool,
        selected: Option<usize>,
        warnings: &[usize],
    ) {
        let block = actions_panel(focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.render(frame, inner, ui, selected.filter(|_| focused), warnings);
    }

    pub(crate) fn render(
        self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        ui: &mut UiLayout,
        selected: Option<usize>,
        warnings: &[usize],
    ) {
        let last = self.items.len().saturating_sub(1);
        let top = area.bottom().saturating_sub(self.height()).max(area.y);
        for (index, (mut rect, text, slot)) in self.items.into_iter().enumerate() {
            let warning = warnings.contains(&slot);
            if warning && index == last && !self.inline {
                rect.x = self.width.saturating_sub(rect.width);
            }
            rect.x += area.x;
            rect.y += top;
            let rect = rect.intersection(area);
            if rect.is_empty() {
                continue;
            }
            let style = if selected == Some(slot) {
                Style::default()
                    .fg(theme::SELECTED_FG)
                    .bg(if warning {
                        theme::WARN
                    } else {
                        theme::SELECTED_BG
                    })
                    .add_modifier(Modifier::BOLD)
            } else if warning {
                Style::default().fg(theme::WARN)
            } else {
                Style::default().fg(theme::ACCENT)
            };
            frame.render_widget(Paragraph::new(text).style(style), rect);
            ui.buttons.push((rect, slot));
        }
    }
}
