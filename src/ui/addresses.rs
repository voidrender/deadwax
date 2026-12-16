//! The server address list, opened from settings.

use super::theme;
use super::widgets::{centered, display_width, truncate};
use crate::app::App;
use crate::app::login::normalize_server_url;
use crate::app::mouse::{HitMap, List, Target, fingerprint};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};

/// The blank row and the note row under the list.
const BELOW: usize = 2;
/// Borders and padding, around the list and the rows under it.
const CHROME: usize = 2 + 2 + BELOW;
const PRIMARY_TAG: &str = "primary ";

pub fn draw(frame: &mut Frame, area: Rect, app: &App, sel: usize, hits: &mut HitMap) {
    let alternates = &app.settings.alternate_urls;
    let rows = alternates.len() + 2;
    let height = u16::try_from(rows + CHROME).unwrap_or(u16::MAX);
    let rect = centered(
        area,
        super::settings::POPUP_WIDTH.min(area.width),
        height.min(area.height),
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .padding(Padding::new(1, 1, 1, 1))
        .title(Span::styled(" Server addresses ", theme::accent_bold()))
        .title_bottom(
            Line::from(vec![
                Span::styled(" a ", theme::muted()),
                Span::styled("add  ", theme::dim()),
                Span::styled("d ", theme::muted()),
                Span::styled("remove  ", theme::dim()),
                Span::styled("Esc ", theme::muted()),
                Span::styled("back ", theme::dim()),
            ])
            .right_aligned(),
        );
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    if inner.is_empty() {
        return;
    }

    let width = usize::from(inner.width);
    // The rows under the list stay in view, so the note can be read while
    // a long list scrolls.
    let height = usize::from(inner.height)
        .saturating_sub(BELOW)
        .clamp(1, rows);
    let urls = std::iter::once(app.server.as_str()).chain(alternates.iter().map(String::as_str));
    let offset = hits.scroll(
        List::Addresses,
        sel,
        rows,
        height,
        fingerprint(urls.clone()),
    );
    let active = app.active_address.as_deref();
    let mut lines: Vec<Line> = urls
        .enumerate()
        .map(|(i, url)| {
            let tag = if i == 0 { PRIMARY_TAG } else { "" };
            // Hand-written config entries may lack a scheme, while the
            // client's address has one.
            let in_use = active == Some(normalize_server_url(url).as_str());
            address_line(url, in_use, tag, i == sel, width)
        })
        .collect();
    let add_style = if sel == rows - 1 {
        theme::selected()
    } else {
        theme::accent()
    };
    lines.push(Line::styled(
        format!("{:<width$}", "   + Add address…"),
        add_style,
    ));
    let mut lines: Vec<Line> = lines.into_iter().skip(offset).take(height).collect();
    lines.push(Line::raw(""));
    if let Some(note) = &app.address_note {
        lines.push(Line::styled(
            truncate(&format!(" {note}"), width),
            theme::muted(),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
    let list = Rect {
        height: u16::try_from(height).unwrap_or(u16::MAX),
        ..inner
    };
    hits.add(
        list.intersection(inner),
        Target::Rows {
            list: List::Addresses,
            first: offset,
        },
    );
}

/// One address: a dot when requests go to it, the URL cut to fit, and a
/// tag on the right for the primary.
fn address_line(url: &str, active: bool, tag: &str, selected: bool, width: usize) -> Line<'static> {
    let marker = if active { " ● " } else { "   " };
    let room = width.saturating_sub(display_width(tag) + display_width(marker));
    let url = truncate(url, room);
    let gap = " ".repeat(room.saturating_sub(display_width(&url)));
    let (text, tag_style) = if selected {
        (theme::selected(), theme::selected())
    } else {
        (Style::new(), theme::dim())
    };
    let marker_style = if selected { text } else { theme::accent() };
    Line::from(vec![
        Span::styled(marker, marker_style),
        Span::styled(format!("{url}{gap}"), text),
        Span::styled(tag.to_string(), tag_style),
    ])
}

#[cfg(test)]
mod tests {
    use crate::app::{App, Popup};
    use crate::ui::testing::buffer_text;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::ui::draw(f, app)).unwrap();
        buffer_text(term.backend().buffer())
    }

    #[test]
    fn draws_primary_alternates_and_marker() {
        let mut app = App::logged_in("https://home.lan");
        app.settings.alternate_urls = vec!["https://a.example".into(), "https://b.example".into()];
        app.active_address = Some("https://b.example".into());
        app.address_note = Some("Reachable".into());
        app.popup = Some(Popup::Addresses { sel: 0 });
        let text = render(&mut app, 80, 24);
        let line = |needle: &str| {
            text.lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing:\n{text}"))
                .to_string()
        };
        assert!(line("https://home.lan").contains("primary"), "{text}");
        assert!(!line("https://a.example").contains('●'), "{text}");
        assert!(
            line("https://b.example").contains("● https://b.example"),
            "{text}"
        );
        line("+ Add address…");
        line("Server addresses");
        line("Reachable");
    }

    #[test]
    fn marks_an_alternate_written_without_a_scheme() {
        let mut app = App::logged_in("https://home.lan");
        app.settings.alternate_urls = vec!["b.example/".into()];
        app.active_address = Some("https://b.example".into());
        app.popup = Some(Popup::Addresses { sel: 0 });
        let text = render(&mut app, 80, 24);
        assert!(text.contains("● b.example"), "{text}");
    }

    #[test]
    fn long_lists_scroll_to_the_selection() {
        let mut app = App::logged_in("https://home.lan");
        app.settings.alternate_urls = (0..25).map(|i| format!("https://alt{i}.example")).collect();
        app.address_note = Some("Reachable".into());
        app.popup = Some(Popup::Addresses { sel: 0 });
        let text = render(&mut app, 80, 24);
        assert!(text.contains("https://home.lan"), "{text}");

        app.popup = Some(Popup::Addresses { sel: 26 });
        let text = render(&mut app, 80, 24);
        assert!(text.contains("+ Add address…"), "{text}");
        assert!(text.contains("https://alt24.example"), "{text}");
        assert!(text.contains("Reachable"), "{text}");
        assert!(!text.contains("https://home.lan"), "{text}");
    }

    #[test]
    fn tiny_terminals_do_not_panic() {
        let mut app = App::logged_in("https://home.lan");
        app.settings.alternate_urls = vec!["https://a.example".into()];
        app.popup = Some(Popup::Addresses { sel: 2 });
        for (w, h) in [(0, 0), (1, 1), (10, 4), (30, 6)] {
            render(&mut app, w, h);
        }
    }
}
