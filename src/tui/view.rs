//! Draws `App`. Sheet text reaches a span only as `SafeText`, so no cell can move the cursor,
//! write the clipboard (OSC 52), open a link, or reorder the text around it.

use super::app::{
    self, App, Banner, Book, Input, Modal, Picker, ReviewPane, Screen, TabState, Typed,
};
use crate::engine::model::{Cell, ColumnKind, WriteMode};
use crate::engine::{ColumnAccess, Proposal, Review, TabSummary};
use crate::review;
use crate::text::{SafeText, grouped, literal};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Shown before the name of a column that agents cannot see.
const AGENTS_BLOCKED: &str = "⊘ ";
/// Diff lines a confirm box lists before summarizing the rest.
const DIFF_LINES: usize = 12;

pub fn render(frame: &mut Frame, app: &App) {
    let [body, footer] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
    let pending = app.pending.len();
    match &app.screen {
        Screen::Picker(picker) => draw_picker(frame, body, picker, pending),
        Screen::Book(book) => draw_book(frame, body, book, pending),
    }
    frame.render_widget(footer_line(app, footer.width), footer);
    if let Some(pane) = &app.review {
        draw_review(frame, body, &app.pending, pane);
    }
    if app.help {
        draw_box(frame, body, " Keys ", help_lines(&app.screen));
    }
}

fn draw_picker(frame: &mut Frame, area: Rect, picker: &Picker, pending: usize) {
    let mut lines = vec![
        Line::styled(
            " peek · open a spreadsheet",
            Style::new().add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
    ];
    if picker.sheets.is_empty() {
        lines.push(Line::raw(
            "  Nothing is registered yet. Paste a spreadsheet URL or id below.",
        ));
    }
    let alias_width = picker
        .sheets
        .iter()
        .map(|s| s.alias.as_str().len())
        .max()
        .unwrap_or(0);
    for (i, sheet) in picker.sheets.iter().enumerate() {
        let text = format!(
            " {} {:<alias_width$}  {}",
            if i == picker.selected { "›" } else { " " },
            sheet.alias.as_str(),
            sheet.id
        );
        let style = if i == picker.selected && picker.input.text.is_empty() {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
        };
        lines.push(Line::styled(text, style));
    }
    lines.push(Line::raw(""));
    let mut open = vec![Span::raw(" Open: ")];
    open.extend(input_spans(&picker.input, area.width.saturating_sub(8)));
    lines.push(Line::from(open));
    if picker.opening {
        lines.push(Line::raw(""));
        lines.push(Line::raw(" Opening…"));
    }
    if pending > 0 {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            format!(" {}. Press p to review.", awaiting(pending)),
            Style::new().add_modifier(Modifier::BOLD),
        ));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// `2 proposals from agents await review`.
fn awaiting(pending: usize) -> String {
    match pending {
        1 => "1 proposal from an agent awaits review".to_owned(),
        n => format!("{n} proposals from agents await review"),
    }
}

fn draw_book(frame: &mut Frame, area: Rect, book: &Book, pending: usize) {
    let [strip, letters, header, grid, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);
    let (tab, state) = book.current();
    let rows = state.rows(tab);
    let gutter = usize::from(app::gutter(rows));
    let columns = visible(state, usize::from(area.width).saturating_sub(gutter));

    frame.render_widget(tab_strip(book), strip);
    let mut letter_spans = vec![Span::raw(" ".repeat(gutter))];
    let mut header_spans = vec![Span::styled(
        format!("{:>w$} ", 1, w = gutter - 1),
        Style::new().add_modifier(Modifier::DIM),
    )];
    for (i, &(c, width)) in columns.iter().enumerate() {
        let gap = if i == 0 { "" } else { " " };
        let column = &tab.columns[c];
        letter_spans.push(Span::styled(
            format!("{gap}{}", fit(&column.col.letters(), width, false)),
            Style::new().add_modifier(Modifier::DIM),
        ));
        let (name, style) = match column.access {
            ColumnAccess::AgentsBlocked { .. } => (
                format!("{AGENTS_BLOCKED}{}", SafeText::new(column.name.as_str())),
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ),
            _ => (
                SafeText::new(column.name.as_str()).to_string(),
                Style::new().add_modifier(Modifier::BOLD),
            ),
        };
        header_spans.push(Span::raw(gap));
        header_spans.push(Span::styled(fit(&name, width, false), style));
    }
    frame.render_widget(Line::from(letter_spans), letters);
    frame.render_widget(Line::from(header_spans), header);

    let lines: Vec<Line> = (0..grid.height)
        .map(|i| state.top + u32::from(i))
        .take_while(|&r| r < rows)
        .map(|r| grid_line(tab, state, r, &columns, gutter))
        .collect();
    frame.render_widget(Paragraph::new(lines), grid);
    frame.render_widget(
        Line::styled(
            status_text(tab, state, pending),
            Style::new().add_modifier(Modifier::REVERSED),
        ),
        status,
    );
    if let Some(modal) = &book.modal {
        draw_modal(frame, area, tab, state, modal);
    }
}

fn tab_strip(book: &Book) -> Line<'_> {
    let mut spans = vec![Span::raw(" ")];
    for (i, tab) in book.workbook.tabs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" │ "));
        }
        let style = if i == book.tab {
            Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::new()
        };
        spans.push(Span::styled(
            SafeText::new(tab.title.as_str()).to_string(),
            style,
        ));
    }
    Line::from(spans)
}

/// The columns from `state.left` that fit in `width`, each with the width it gets. The first
/// is cut to fit when even it is too wide.
fn visible(state: &TabState, width: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut used = 0;
    for (c, &w) in state.widths.iter().enumerate().skip(state.left) {
        let w = usize::from(w);
        let need = if out.is_empty() { w } else { w + 1 };
        if used + need > width {
            if out.is_empty() {
                out.push((c, width));
            }
            break;
        }
        out.push((c, w));
        used += need;
    }
    out
}

fn grid_line<'a>(
    tab: &TabSummary,
    state: &TabState,
    row: u32,
    columns: &[(usize, usize)],
    gutter: usize,
) -> Line<'a> {
    let number = format!("{:>w$} ", row + 2, w = gutter - 1);
    let mut spans = vec![Span::styled(
        number,
        Style::new().add_modifier(Modifier::DIM),
    )];
    if state.cell(row, 0).is_none() && !tab.columns.is_empty() {
        spans.push(Span::styled(
            "loading…",
            Style::new().add_modifier(Modifier::DIM),
        ));
        return Line::from(spans);
    }
    for (i, &(c, width)) in columns.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        let kind = app::kind(tab.columns[c].access);
        let cell = state.cell(row, c).unwrap_or(&Cell::Empty);
        let right = matches!(cell, Cell::Number(_)) && kind != ColumnKind::Mixed;
        let text = fit(app::shown(cell, kind).as_str(), width, right);
        let style = if row == state.row && c == state.col {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
        };
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

fn status_text(tab: &TabSummary, state: &TabState, pending: usize) -> String {
    let (rows, at_least) = state.rows_label(tab);
    let columns = tab.columns.len();
    let mut text = format!(
        " {} · {}{} data row{} · grid {}×{} · {columns} column{}",
        SafeText::new(tab.title.as_str()),
        grouped(rows),
        if at_least { "+" } else { "" },
        if rows == 1 && !at_least { "" } else { "s" },
        grouped(tab.grid.rows),
        grouped(tab.grid.cols),
        if columns == 1 { "" } else { "s" },
    );
    match pending {
        0 => {}
        1 => text.push_str(" · 1 proposal to review (p)"),
        n => text.push_str(&format!(" · {n} proposals to review (p)")),
    }
    let hidden: Vec<String> = tab
        .columns
        .iter()
        .filter(|c| matches!(c.access, ColumnAccess::AgentsBlocked { .. }))
        .map(|c| SafeText::new(c.name.as_str()).to_string())
        .collect();
    if !hidden.is_empty() {
        text.push_str(&format!(
            " · {AGENTS_BLOCKED}hidden from agents: {}",
            hidden.join(", ")
        ));
    }
    text
}

fn footer_line(app: &App, width: u16) -> Line<'static> {
    let (text, style) = match &app.banner {
        Some(Banner::Error(e)) => (
            SafeText::new(e).to_string(),
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Some(Banner::Info(i)) => (SafeText::new(i).to_string(), Style::new()),
        None => (
            hints(app).to_owned(),
            Style::new().add_modifier(Modifier::DIM),
        ),
    };
    Line::styled(fit(&format!(" {text}"), usize::from(width), false), style)
}

fn hints(app: &App) -> &'static str {
    if app.review.is_some() {
        return "y approve and write · n reject · Tab next · j k scroll · Esc close";
    }
    match &app.screen {
        Screen::Picker(_) if !app.pending.is_empty() => {
            "↑↓ choose · Enter open · p review proposals · ? help · q quit"
        }
        Screen::Picker(_) => {
            "↑↓ choose · Enter open · type or paste a URL, id, or alias · ? help · q quit"
        }
        Screen::Book(book) => match &book.modal {
            None if !app.pending.is_empty() => {
                "←↓↑→ move · e edit · a append · [ ] tab · p proposals · r reload · ? help · q quit"
            }
            None => "←↓↑→ move · e edit · a append · [ ] tab · r reload · ? help · q quit",
            Some(Modal::Edit { .. }) => "Enter review · Ctrl-T text · Esc cancel",
            Some(Modal::Append { .. }) => {
                "Tab next field · Enter review · Ctrl-T text · Esc cancel"
            }
            Some(Modal::Confirm(_)) => "y write · n cancel",
            Some(Modal::Stale { .. }) => "any key closes",
            Some(Modal::Proposing | Modal::Applying(_)) => "",
        },
    }
}

fn help_lines(screen: &Screen) -> Vec<Line<'static>> {
    let keys: &[(&str, &str)] = match screen {
        Screen::Picker(_) => &[
            ("↑ ↓", "choose a registered spreadsheet"),
            ("Enter", "open it, or the URL, id, or alias typed"),
            ("Esc", "clear what was typed, or quit"),
            ("p", "review the edits agents proposed"),
            ("q", "quit (when nothing is typed)"),
        ],
        Screen::Book(_) => &[
            ("← ↓ ↑ → / h j k l", "move"),
            ("PgUp PgDn", "page up or down"),
            ("g G", "first or last row"),
            ("0 $", "first or last column"),
            ("Tab ] / Shift-Tab [", "next or previous tab"),
            ("e", "edit the cell: a leading = is a formula"),
            ("Ctrl-T", "while editing, write the text as typed"),
            ("a", "append a row below the data"),
            ("y n", "write or cancel a reviewed change"),
            ("p", "review the edits agents proposed"),
            ("r", "reload the workbook"),
            ("q", "quit"),
        ],
    };
    let mut lines: Vec<Line> = keys
        .iter()
        .map(|(key, what)| Line::raw(format!(" {key:<20} {what}")))
        .collect();
    if matches!(screen, Screen::Book(_)) {
        lines.push(Line::raw(""));
        lines.push(Line::raw(format!(
            " {AGENTS_BLOCKED}marks a column agents cannot see"
        )));
    }
    lines.push(Line::raw(""));
    lines.push(Line::raw(" Any key closes this."));
    lines
}

fn draw_modal(frame: &mut Frame, area: Rect, tab: &TabSummary, state: &TabState, modal: &Modal) {
    let title = SafeText::new(tab.title.as_str());
    let inner = usize::from(area.width).saturating_sub(8).min(72);
    let (heading, lines) = match modal {
        Modal::Edit { at, input } => {
            let kind = app::kind(tab.columns[state.col].access);
            let now = state.cell(state.row, state.col).unwrap_or(&Cell::Empty);
            let mut new = vec![Span::raw(" New  ")];
            new.extend(input_spans(input, inner.saturating_sub(6) as u16));
            let mut lines = vec![
                Line::raw(format!(" Now  {}", app::shown(now, kind))),
                Line::from(new),
                Line::raw(""),
                Line::styled(
                    format!(" Writes {}", meaning(input)),
                    Style::new().add_modifier(Modifier::DIM),
                ),
            ];
            if kind == ColumnKind::Date {
                lines.push(Line::styled(
                    " Dates are day numbers: =DATE(2024,1,31) enters one",
                    Style::new().add_modifier(Modifier::DIM),
                ));
            }
            (format!(" Edit {at} · {title} "), lines)
        }
        Modal::Append { fields, focus } => {
            let name_width = tab
                .columns
                .iter()
                .map(|c| SafeText::new(c.name.as_str()).as_str().width())
                .max()
                .unwrap_or(0)
                .min(20);
            let room = usize::from(area.height).saturating_sub(8).max(1);
            let first = focus.saturating_sub(room - 1);
            let mut lines: Vec<Line> = tab
                .columns
                .iter()
                .zip(fields)
                .enumerate()
                .skip(first)
                .take(room)
                .map(|(i, (column, input))| {
                    let name = fit(
                        SafeText::new(column.name.as_str()).as_str(),
                        name_width,
                        false,
                    );
                    let mut spans = vec![Span::raw(format!(
                        " {} {name}  ",
                        if i == *focus { "›" } else { " " }
                    ))];
                    if i == *focus {
                        spans.extend(input_spans(
                            input,
                            inner.saturating_sub(name_width + 5) as u16,
                        ));
                    } else {
                        spans.push(Span::raw(SafeText::new(&input.text).to_string()));
                    }
                    Line::from(spans)
                })
                .collect();
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                " Appended values are written as typed. A leading = stays text.",
                Style::new().add_modifier(Modifier::DIM),
            ));
            (format!(" Append a row · {title} "), lines)
        }
        Modal::Proposing => (
            " Reading ".to_owned(),
            vec![Line::raw(" Reading the cells this would change…")],
        ),
        Modal::Applying(_) => (" Writing ".to_owned(), vec![Line::raw(" Writing…")]),
        Modal::Confirm(proposal) => (
            format!(
                " Write to {}? ",
                SafeText::new(&proposal.target().to_string())
            ),
            confirm_lines(proposal),
        ),
        Modal::Stale { proposal, current } => {
            let origin = proposal.target().rect.top_left();
            let mut lines = vec![Line::raw(
                " Nothing was written. These cells changed after you looked:",
            )];
            for d in proposal.diff().iter().take(DIFF_LINES) {
                let now = current
                    .rows()
                    .nth((d.at.row.0 - origin.row.0) as usize)
                    .and_then(|row| row.get((d.at.col.0 - origin.col.0) as usize))
                    .unwrap_or(&Cell::Empty);
                lines.push(Line::raw(format!(
                    " {:<6} you saw {}   now {}",
                    d.at.to_string(),
                    literal(&d.before, false),
                    literal(now, false),
                )));
            }
            lines.push(Line::raw(""));
            lines.push(Line::raw(" The grid now shows the current values."));
            (" Changed since you looked ".to_owned(), lines)
        }
    };
    draw_box(frame, area, &heading, lines);
}

/// One pending proposal, as `peek review` prints it, scrolled to `pane.scroll`.
fn draw_review(frame: &mut Frame, area: Rect, pending: &[Review], pane: &ReviewPane) {
    let Some(review) = pending.get(pane.selected) else {
        return;
    };
    let all = review::describe(review);
    let room = usize::from(area.height).saturating_sub(2).max(1);
    let scroll = pane.scroll.min(all.len().saturating_sub(1));
    let mut lines: Vec<Line> = all
        .iter()
        .skip(scroll)
        .take(room)
        .map(|l| Line::raw(l.clone()))
        .collect();
    let below = all.len().saturating_sub(scroll + room);
    if below > 0 {
        lines.pop();
        lines.push(Line::styled(
            format!("  ↓ {} more lines (j)", below + 1),
            Style::new().add_modifier(Modifier::DIM),
        ));
    }
    let title = if pane.busy {
        " Writing… ".to_owned()
    } else {
        format!(
            " Proposal {} of {} · {} ",
            pane.selected + 1,
            pending.len(),
            review::sheet(review)
        )
    };
    draw_box(frame, area, &title, lines);
}

fn confirm_lines(proposal: &Proposal) -> Vec<Line<'static>> {
    let formula = proposal.mode() == WriteMode::UserEntered;
    let diff = proposal.diff();
    let mut lines: Vec<Line> = diff
        .iter()
        .take(DIFF_LINES)
        .map(|d| {
            Line::raw(format!(
                " {:<6} {}  →  {}",
                d.at.to_string(),
                literal(&d.before, false),
                literal(&d.after, formula)
            ))
        })
        .collect();
    if diff.len() > DIFF_LINES {
        lines.push(Line::raw(format!(
            " … and {} more cells",
            diff.len() - DIFF_LINES
        )));
    }
    if diff.is_empty() {
        lines.push(Line::raw(" Nothing changes: the cells already hold this."));
    }
    if formula {
        lines.push(Line::raw(""));
        lines.push(Line::raw(" Sheets evaluates the formula."));
    }
    lines
}

/// What saving `input` writes, in words.
fn meaning(input: &Input) -> String {
    match input.typed() {
        Ok(Typed::Value(Cell::Empty)) => "nothing: it clears the cell".to_owned(),
        Ok(Typed::Value(Cell::Text(_))) if input.text_only => "text (Ctrl-T)".to_owned(),
        Ok(Typed::Value(Cell::Text(_))) => "text".to_owned(),
        Ok(Typed::Value(Cell::Number(_))) => "a number".to_owned(),
        Ok(Typed::Value(Cell::Bool(_))) => "TRUE or FALSE".to_owned(),
        Ok(Typed::Formula(_)) => "a formula, which Sheets evaluates".to_owned(),
        Err(e) => SafeText::new(&e.to_string()).to_string(),
    }
}

/// The input with a reversed cell at the cursor, scrolled to keep the cursor in `width`.
fn input_spans(input: &Input, width: u16) -> Vec<Span<'static>> {
    let shown: Vec<char> = SafeText::new(&input.text).as_str().chars().collect();
    let room = usize::from(width).max(2) - 1;
    let start = input.cursor.saturating_sub(room);
    let before: String = shown[start..input.cursor].iter().collect();
    let at = shown.get(input.cursor).copied().unwrap_or(' ');
    let after: String = shown
        .iter()
        .skip(input.cursor + 1)
        .take(room.saturating_sub(input.cursor - start))
        .collect();
    vec![
        Span::raw(before),
        Span::styled(
            at.to_string(),
            Style::new().add_modifier(Modifier::REVERSED),
        ),
        Span::raw(after),
    ]
}

fn draw_box(frame: &mut Frame, area: Rect, title: &str, lines: Vec<Line>) {
    let content = lines.iter().map(Line::width).max().unwrap_or(0);
    let width = (content.max(title.width()) + 4)
        .max(40)
        .min(usize::from(area.width)) as u16;
    let height = (lines.len() + 2).min(usize::from(area.height)) as u16;
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title.to_owned())),
        rect,
    );
}

/// `text` cut or padded to exactly `width` columns. A cut ends in `…`.
fn fit(text: &str, width: usize, right: bool) -> String {
    let full = text.width();
    if full <= width {
        let pad = " ".repeat(width - full);
        return if right {
            format!("{pad}{text}")
        } else {
            format!("{text}{pad}")
        };
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    if width > 0 {
        out.push('…');
        used += 1;
    }
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}
