//! Drawing. Reads `App`, and writes back only the list scroll position and page size.

use crate::{
    app::{App, Indexing},
    book::Book,
    indexer::EXTENSIONS,
    search::Query,
    share::{Share, Stage},
    text::{html_to_text, human_bytes, thousands},
};
use ratatui::{
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Gauge, Padding, Paragraph, Wrap},
    Frame,
};
use ratatui_image::{protocol::StatefulProtocol, StatefulImage};
use std::sync::LazyLock;

const WORMHOLE_URL: &str = "https://github.com/magic-wormhole/magic-wormhole";
const PROMPT: &str = "> ";
/// Below this width the preview pane is dropped and the list gets the whole screen.
const MIN_WIDTH_FOR_PREVIEW: u16 = 80;
/// Below this height the preview is text only.
const MIN_HEIGHT_FOR_COVER: u16 = 16;

/// Honour <https://no-color.org>: emphasis then comes from bold, dim and reverse only.
static NO_COLOR: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()));

fn fg(color: Color) -> Style {
    if *NO_COLOR {
        Style::new()
    } else {
        Style::new().fg(color)
    }
}

fn accent() -> Style {
    fg(Color::Cyan).bold()
}

fn dim() -> Style {
    Style::new().dim()
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let [prompt, info, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(f.area());

    draw_prompt(f, app, prompt);
    draw_info(f, app, info);
    if body.width >= MIN_WIDTH_FOR_PREVIEW {
        let [list, preview] =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .areas(body);
        draw_list(f, app, list);
        draw_preview(f, app, preview);
    } else {
        draw_list(f, app, body);
    }
    draw_footer(f, app, footer);

    if let Some(share) = &app.share {
        draw_share(f, share, f.area());
    }
}

fn draw_prompt(f: &mut Frame, app: &App, area: Rect) {
    let line = Line::from(vec![
        Span::styled(PROMPT, accent()),
        Span::raw(app.input.text()),
    ]);
    f.render_widget(line, area);
    if app.share.is_none() {
        let x = PROMPT.len() + Span::raw(app.input.before_cursor()).width();
        let x = area.x + (x as u16).min(area.width.saturating_sub(1));
        f.set_cursor_position((x, area.y));
    }
}

/// The counter line under the prompt: `3/5,212 · indexing 40/900 ─────────`.
fn draw_info(f: &mut Frame, app: &App, area: Rect) {
    let mut text = format!(
        "  {}/{}",
        thousands(app.matches().len()),
        thousands(app.book_count())
    );
    match app.indexing {
        Indexing::Scanning => text.push_str(" · scanning…"),
        Indexing::Parsing { done, total } if total > 0 => {
            text.push_str(&format!(
                " · indexing {}/{}",
                thousands(done),
                thousands(total)
            ));
        }
        Indexing::Parsing { .. } | Indexing::Done => {}
    }
    text.push(' ');
    let rule = "─".repeat(area.width as usize);
    f.render_widget(
        Line::from(vec![Span::raw(text), Span::raw(rule)]).style(dim()),
        area,
    );
}

fn draw_list(f: &mut Frame, app: &mut App, area: Rect) {
    let height = area.height as usize;
    let count = app.matches().len();
    // Scroll so the selection stays visible.
    app.page_size = height.max(1);
    app.list_offset = app.list_offset.min(count.saturating_sub(height));
    if let Some(selected) = app.selected {
        if selected < app.list_offset {
            app.list_offset = selected;
        } else if height > 0 && selected >= app.list_offset + height {
            app.list_offset = selected + 1 - height;
        }
    }

    if count == 0 {
        f.render_widget(
            Paragraph::new(empty_message(app)).wrap(Wrap { trim: false }),
            area,
        );
        return;
    }

    // Only the visible rows are built: formatting every match on every frame is what
    // makes large libraries sluggish.
    let end = (app.list_offset + height).min(count);
    for (row, position) in (app.list_offset..end).enumerate() {
        let book = app.book(app.matches()[position]);
        let row_area = Rect {
            y: area.y + row as u16,
            height: 1,
            ..area
        };
        let selected = app.selected == Some(position);
        draw_row(f, book, &app.query, selected, row_area);
    }
}

fn draw_row(f: &mut Frame, book: &Book, query: &Query, selected: bool, area: Rect) {
    let format = book.format();
    let [left, right] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(format.len() as u16 + 2),
    ])
    .areas(area);

    let match_style = if selected {
        Style::new().underlined()
    } else {
        fg(Color::Green).bold()
    };
    let mut spans = vec![Span::raw(if selected { "▌ " } else { "  " })];
    spans.extend(highlighted(
        book.display_title(),
        query,
        Style::new(),
        match_style,
    ));
    if !book.author.is_empty() {
        spans.push(Span::raw("  "));
        spans.extend(highlighted(&book.author, query, dim(), match_style));
    }
    f.render_widget(Line::from(spans), left);
    f.render_widget(
        Line::from(format).style(dim()).alignment(Alignment::Center),
        right,
    );
    if selected {
        // Reverse video is readable on every colour scheme, light or dark.
        f.buffer_mut()
            .set_style(area, Style::new().add_modifier(Modifier::REVERSED));
    }
}

/// `text` as spans in `base` style, with the parts matching `query` in `match_style` too.
fn highlighted<'a>(text: &'a str, query: &Query, base: Style, match_style: Style) -> Vec<Span<'a>> {
    let mut spans = Vec::new();
    let mut at = 0;
    for range in query.highlights(text) {
        if range.start > at {
            spans.push(Span::styled(&text[at..range.start], base));
        }
        at = range.end;
        spans.push(Span::styled(&text[range], base.patch(match_style)));
    }
    if at < text.len() {
        spans.push(Span::styled(&text[at..], base));
    }
    spans
}

/// What to say instead of an empty list.
fn empty_message(app: &App) -> Text<'static> {
    let root = app.root.display();
    let lines = if app.book_count() > 0 {
        vec![Line::from(format!(
            "  No books match “{}”",
            app.input.text().trim()
        ))]
    } else if matches!(app.indexing, Indexing::Done) {
        vec![
            Line::from(format!("  No ebooks found in {root}")),
            Line::from(""),
            Line::from(format!("  Looked for: {}", EXTENSIONS.join(", "))),
            Line::from("  Run `booksearch <folder>` to search somewhere else."),
        ]
    } else {
        vec![Line::from(format!("  Looking for ebooks in {root}…"))]
    };
    Text::from(lines).style(dim())
}

fn draw_preview(f: &mut Frame, app: &mut App, area: Rect) {
    let block = Block::new()
        .borders(Borders::LEFT)
        .border_style(dim())
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if app.selected_book().is_none() {
        return;
    }

    // The cover area is reserved even for a book without a cover, so the text below it
    // doesn't jump as the selection moves.
    let show_cover = app.picker.is_some() && inner.height >= MIN_HEIGHT_FOR_COVER;
    let cover_height = if show_cover { inner.height * 9 / 20 } else { 0 };
    let [cover, _gap, details] = Layout::vertical([
        Constraint::Length(cover_height),
        Constraint::Length(u16::from(show_cover)),
        Constraint::Min(0),
    ])
    .areas(inner);

    if show_cover {
        match app.selected_cover() {
            Some(image) => {
                f.render_stateful_widget(StatefulImage::<StatefulProtocol>::default(), cover, image)
            }
            None => {
                let middle = Rect {
                    y: cover.y + cover.height / 2,
                    height: 1,
                    ..cover
                };
                f.render_widget(Line::from("no cover").style(dim()).centered(), middle);
            }
        }
    }
    if let Some(book) = app.selected_book() {
        f.render_widget(
            Paragraph::new(details_text(book)).wrap(Wrap { trim: false }),
            details,
        );
    }
}

/// Details worth showing, in display order: (key as the parsers store it, label).
const DETAIL_FIELDS: [(&str, &str); 6] = [
    ("Series", "Series"),
    ("Publisher", "Publisher"),
    ("Published", "Published"),
    ("Languages", "Language"),
    ("Tags", "Tags"),
    ("Rating", "Rating"),
];

fn details_text(book: &Book) -> Text<'_> {
    let mut lines = vec![Line::from(book.display_title()).bold()];
    if !book.author.is_empty() {
        lines.push(Line::from(book.author.as_str()));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(format!("{} · {}", human_bytes(book.size), book.path)).style(dim()));

    let fields: Vec<(&str, &str)> = DETAIL_FIELDS
        .iter()
        .filter_map(|&(key, label)| Some((label, book.metadata.get(key)?.as_str())))
        .filter(|(_, value)| !value.is_empty())
        .collect();
    if !fields.is_empty() {
        lines.push(Line::from(""));
    }
    for (label, value) in fields {
        // Dates arrive as full timestamps; the day is enough.
        let value = match (label, value.split_once('T')) {
            ("Published", Some((date, _))) => date,
            _ => value,
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{label:<10}"), dim()),
            Span::raw(value),
        ]));
    }

    if let Some(description) = book.metadata.get("Comments") {
        lines.push(Line::from(""));
        lines.extend(
            html_to_text(description)
                .lines()
                .map(|l| Line::from(l.to_string())),
        );
    }
    if let Some(status) = book.status() {
        lines.push(Line::from(""));
        lines.push(Line::from(format!("No metadata: {status}")).style(fg(Color::Yellow)));
    }
    Text::from(lines)
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let line = match &app.notice {
        Some(n) if n.is_error => Line::from(format!("  {}", n.text)).style(fg(Color::Red).bold()),
        Some(n) => Line::from(format!("  {}", n.text)),
        None => Line::from("  ↑↓ select · enter share · ctrl-o open · esc quit").style(dim()),
    };
    f.render_widget(line, area);
}

fn centered(width: u16, height: u16, area: Rect) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

fn draw_share(f: &mut Frame, share: &Share, screen: Rect) {
    const WIDTH: u16 = 68;
    const CHROME: u16 = 6; // borders and padding, in either direction
    let text_width = WIDTH.min(screen.width).saturating_sub(CHROME).max(1);

    let mut lines = vec![Line::from(share.file_name.as_str()).bold(), Line::from("")];
    match &share.code {
        Some(code) => lines.extend([
            Line::from("On the receiving computer, run:"),
            Line::from(""),
            Line::from(format!("  wormhole receive {code}")).style(fg(Color::Yellow).bold()),
            Line::from(""),
            Line::from("No wormhole there yet? Install it from").style(dim()),
            Line::from(WORMHOLE_URL).style(dim()),
        ]),
        None => lines.push(Line::from("Getting a wormhole code…")),
    }
    let status = match &share.stage {
        Stage::Waiting if share.code.is_none() => Line::from(""),
        Stage::Waiting => Line::from("Waiting for the receiver…"),
        Stage::Connected => Line::from("Receiver connected, starting transfer…"),
        Stage::Sending { sent, total } => Line::from(format!(
            "Sending: {} of {}",
            human_bytes(*sent),
            human_bytes(*total)
        )),
        Stage::Done => Line::from("Sent.").style(fg(Color::Green).bold()),
        Stage::Failed(e) => Line::from(format!("Failed: {e}")).style(fg(Color::Red).bold()),
    };
    // Only the status can be long enough to wrap (an error message). Word wrapping can
    // need a line more than the character count suggests.
    let status_height = match status.width().div_ceil(text_width as usize) as u16 {
        0 | 1 => 1,
        n => n + 1,
    };
    let text_height = lines.len() as u16 + 1 + status_height;
    lines.push(Line::from(""));
    lines.push(status);

    // Under the text: a progress bar while sending, otherwise a QR code of the code for
    // phone apps, if there is room for all of it. Half a QR code is noise.
    let qr = match (&share.stage, &share.code) {
        (Stage::Waiting, Some(code)) => qr_code(&format!("wormhole-transfer:{code}")),
        _ => None,
    }
    .filter(|qr| text_height + 1 + qr.lines().count() as u16 + CHROME - 2 <= screen.height);
    let extra_height = match (&share.stage, &qr) {
        (Stage::Sending { .. }, _) => 2,
        (_, Some(qr)) => 1 + qr.lines().count() as u16,
        _ => 0,
    };

    let area = centered(WIDTH, text_height + extra_height + CHROME - 2, screen);
    let hint = if share.finished() {
        " enter close "
    } else {
        " esc cancel "
    };
    let block = Block::bordered()
        .title(" Share via magic-wormhole ")
        .title_bottom(Line::from(hint).style(dim()).right_aligned())
        .padding(Padding::symmetric(2, 1));
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);

    let [text_area, _gap, extra_area] = Layout::vertical([
        Constraint::Length(text_height),
        Constraint::Length(u16::from(extra_height > 0)),
        Constraint::Min(0),
    ])
    .areas(inner);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), text_area);

    if let Stage::Sending { sent, total } = share.stage {
        let ratio = if total == 0 {
            0.0
        } else {
            (sent as f64 / total as f64).clamp(0.0, 1.0)
        };
        f.render_widget(
            Gauge::default().gauge_style(fg(Color::Green)).ratio(ratio),
            extra_area,
        );
    } else if let Some(qr) = qr {
        // Black on white whatever the terminal's colours: scanners expect dark-on-light.
        let style = Style::new().fg(Color::Black).bg(Color::White);
        let width = qr.lines().next().map_or(0, |l| l.chars().count()) as u16;
        let qr_area = centered(width, extra_area.height, extra_area);
        f.render_widget(Paragraph::new(qr).style(style), qr_area);
    }
}

/// `data` as a QR code drawn with half-block characters, including its quiet zone.
fn qr_code(data: &str) -> Option<String> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    Some(
        code.render::<qrcode::render::unicode::Dense1x2>()
            .quiet_zone(true)
            .build(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{app, library};
    use ratatui::{backend::TestBackend, Terminal};

    fn render(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        terminal.backend().to_string()
    }

    fn detailed_library() -> Vec<Book> {
        let mut books = library();
        let dune = &mut books[0];
        dune.size = 1_258_291;
        for (k, v) in [
            ("Publisher", "Ace Books"),
            ("Published", "1965-08-01T00:00:00+00:00"),
            ("Languages", "en"),
            ("Tags", "Science Fiction, Classics"),
            ("Title sort", "Dune"),
            ("Comments", "<p>Set on the desert planet <i>Arrakis</i>.</p><p>Winner of the Hugo &amp; Nebula awards.</p>"),
        ] {
            dune.metadata.insert(k.into(), v.into());
        }
        books
    }

    #[test]
    fn browse_with_filter_and_preview() {
        let (mut a, tx) = app(detailed_library());
        drop(tx);
        a.poll_background();
        a.set_filter("dune");
        insta::assert_snapshot!(render(&mut a, 100, 20));
    }

    #[test]
    fn narrow_terminal_drops_preview() {
        let (mut a, _tx) = app(detailed_library());
        insta::assert_snapshot!(render(&mut a, 50, 10));
    }

    #[test]
    fn empty_states() {
        let (mut a, tx) = app(Vec::new());
        insta::assert_snapshot!("scanning", render(&mut a, 70, 8));
        drop(tx);
        a.poll_background();
        insta::assert_snapshot!("no_books", render(&mut a, 70, 8));

        let (mut a, _tx) = app(library());
        a.set_filter("zzz");
        insta::assert_snapshot!("no_matches", render(&mut a, 70, 8));
    }

    #[test]
    fn list_scrolls_to_keep_selection_visible() {
        let (mut a, _tx) = app(library());
        a.selected = Some(5);
        render(&mut a, 60, 7); // 4 list rows
        assert_eq!((a.list_offset, a.page_size), (2, 4));
        a.selected = Some(0);
        render(&mut a, 60, 7);
        assert_eq!(a.list_offset, 0);
    }

    #[test]
    fn share_modal_stages() {
        let (mut a, _tx) = app(library());
        let code = Some("7-crossover-clockwork");
        a.share = Some(Share::stub("dune.epub", None, Stage::Waiting));
        insta::assert_snapshot!("share_allocating", render(&mut a, 80, 16));
        a.share = Some(Share::stub("dune.epub", code, Stage::Waiting));
        insta::assert_snapshot!("share_waiting_with_qr", render(&mut a, 80, 36));
        // Too short for the QR code: it is left out rather than cut off.
        insta::assert_snapshot!("share_waiting_short", render(&mut a, 80, 16));
        a.share = Some(Share::stub(
            "dune.epub",
            code,
            Stage::Sending {
                sent: 512 * 1024,
                total: 1024 * 1024,
            },
        ));
        insta::assert_snapshot!("share_sending", render(&mut a, 80, 18));
        a.share = Some(Share::stub(
            "dune.epub",
            code,
            Stage::Failed("the transfer failed: receiver rejected the file".into()),
        ));
        insta::assert_snapshot!("share_failed", render(&mut a, 80, 16));
    }

    #[test]
    fn highlights_split_text_into_spans() {
        let spans = highlighted(
            "Children of Dune",
            &Query::parse("dune"),
            Style::new(),
            Style::new().bold(),
        );
        let parts: Vec<(&str, bool)> = spans
            .iter()
            .map(|s| {
                (
                    s.content.as_ref(),
                    s.style.add_modifier.contains(Modifier::BOLD),
                )
            })
            .collect();
        assert_eq!(parts, [("Children of ", false), ("Dune", true)]);
    }
}
