//! The TUI as a human drives it. Messages go through `update`, the commands it returns run
//! against the in-memory spreadsheet through the shell's own `exec`, and screens are rendered
//! to a `TestBackend`. A few transitions that need exact timing are driven with hand-built
//! messages instead.

use super::app::{self, App, Banner, Cmd, Modal, Msg, PAGE, Screen};
use super::{exec, view};
use crate::config::Home;
use crate::config::tests::{ID, write_config};
use crate::engine::model::{
    Cell, CellRef, Col, ColumnKind, ColumnName, GridSize, Row, RowCount, SpreadsheetId,
    SpreadsheetRef, TabId, TabTitle,
};
use crate::engine::{
    Agent, AgentEdit, Book, ColumnAccess, ColumnInfo, Cursor, Edit, Error, Human, Peek, RowValues,
    RowsPage, TabSummary, Workbook,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use std::collections::VecDeque;
use std::sync::Arc;
use tempfile::TempDir;

const HOSTILE: &str = "\u{1b}]52;c;ZXZpbA==\u{7}pwned\u{1b}[2J";
const SIZE: Size = Size {
    width: 90,
    height: 12,
};

fn id() -> SpreadsheetId {
    SpreadsheetId::parse(ID).unwrap()
}

fn at(a1: &str) -> CellRef {
    CellRef::parse(a1).unwrap()
}

/// Accounts: three accounts, an Email column agents cannot see, and dates in Opened. Notes: a
/// cell that tries to write the clipboard and clear the screen.
fn book() -> Book {
    let t = |s: &str| Cell::from(s);
    let n = Cell::Number;
    let accounts = vec![
        vec![
            t("Type"),
            t("Balance"),
            t("Status"),
            t("Email"),
            t("Opened"),
        ],
        vec![
            t("Litigation"),
            n(-50.0),
            t("Open"),
            t("ann@example.com"),
            n(45292.0),
        ],
        vec![
            t("Retail"),
            n(120.0),
            t("Closed"),
            t("bo@example.com"),
            n(45293.0),
        ],
        vec![
            t("Litigation"),
            n(0.0),
            t("Open"),
            t("cy@example.com"),
            n(45294.0),
        ],
    ];
    let notes = vec![
        vec![t("Note")],
        vec![t("Call back Tuesday")],
        vec![t(HOSTILE)],
    ];
    Book::new()
        .with_tab(&id(), "Accounts", accounts)
        .with_date_columns(&id(), "Accounts", &[4])
        .with_tab(&id(), "Notes", notes)
}

struct Harness {
    _dir: TempDir,
    book: Arc<Book>,
    peek: Peek<Human>,
    app: App,
}

impl Harness {
    /// Opens `open` the way `peek open <open>` does, and runs every command that follows.
    async fn open(book: Book, open: &str) -> Self {
        Harness::after_proposals(book, open, Vec::new()).await
    }

    /// As `open`, once an agent has proposed `edits` to accounts, each with its note.
    async fn after_proposals(book: Book, open: &str, edits: Vec<(AgentEdit, &str)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let grant = if edits.is_empty() { "read" } else { "propose" };
        write_config(
            dir.path(),
            &format!("[[sheet]]\nalias = \"accounts\"\nid = \"{ID}\"\nagent = \"{grant}\"\n"),
        );
        let book = Arc::new(book);
        let agent = Peek::with_memory(Home::at(dir.path()), book.clone(), Agent);
        let accounts = SpreadsheetRef::parse("accounts").unwrap();
        for (edit, note) in edits {
            let note = Some(note.to_owned());
            agent.propose(&accounts, edit, note, None).await.unwrap();
        }
        let peek = Peek::with_memory(Home::at(dir.path()), book.clone(), Human::for_test());
        let (app, cmds) = App::start(peek.list(), Some(open), SIZE);
        let mut harness = Harness {
            _dir: dir,
            book,
            peek,
            app,
        };
        harness.run(cmds).await;
        harness
    }

    async fn run(&mut self, cmds: Vec<Cmd>) {
        let mut queue = VecDeque::from(cmds);
        while let Some(cmd) = queue.pop_front() {
            let msg = exec(&self.peek, cmd).await;
            queue.extend(app::update(&mut self.app, msg));
        }
    }

    async fn send(&mut self, msg: Msg) {
        let cmds = app::update(&mut self.app, msg);
        self.run(cmds).await;
    }

    async fn press(&mut self, code: KeyCode) {
        self.send(Msg::Key(KeyEvent::from(code))).await;
    }

    async fn ctrl(&mut self, c: char) {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        self.send(Msg::Key(key)).await;
    }

    async fn typed(&mut self, text: &str) {
        for c in text.chars() {
            self.press(KeyCode::Char(c)).await;
        }
    }

    fn screen(&self) -> Vec<String> {
        screen(&self.app)
    }

    fn puts(&self) -> Vec<String> {
        let calls = self.book.calls();
        calls.into_iter().filter(|c| c.starts_with("put")).collect()
    }
}

/// Every line of the rendered screen, with trailing spaces trimmed.
fn screen(app: &App) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(app.size.width, app.size.height)).unwrap();
    terminal.draw(|frame| view::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer();
    let width = usize::from(buffer.area.width);
    buffer
        .content
        .chunks(width)
        .map(|row| {
            let line: String = row.iter().map(|cell| cell.symbol()).collect();
            line.trim_end().to_owned()
        })
        .collect()
}

fn book_of(app: &App) -> &app::Book {
    match &app.screen {
        Screen::Book(book) => book,
        Screen::Picker(_) => panic!("expected the book screen"),
    }
}

#[tokio::test]
async fn the_book_shows_tabs_header_counts_and_what_agents_cannot_see() {
    let h = Harness::open(book(), "accounts").await;
    assert_eq!(
        h.screen(),
        [
            " Accounts │ Notes",
            "   A          B       C      D               E",
            " 1 Type       Balance Status ⊘ Email         Opened",
            " 2 Litigation     -50 Open   ann@example.com 2024-01-01",
            " 3 Retail         120 Closed bo@example.com  2024-01-02",
            " 4 Litigation       0 Open   cy@example.com  2024-01-03",
            "",
            "",
            "",
            "",
            " Accounts · 3 data rows · grid 1,000×26 · 5 columns · ⊘ hidden from agents: Email",
            " ←↓↑→ move · e edit · a append · [ ] tab · r reload · ? help · q quit",
        ]
    );
}

#[tokio::test]
async fn escape_sequences_in_cells_render_inert() {
    let mut h = Harness::open(book(), "accounts").await;
    h.press(KeyCode::Char(']')).await;
    let lines = h.screen();
    assert_eq!(lines[0], " Accounts │ Notes");
    assert_eq!(lines[3], " 2 Call back Tuesday");
    assert_eq!(lines[4], " 3 \u{FFFD}]52;c;ZXZpbA==\u{FFFD}pwned\u{FFFD}[…");
    assert!(
        lines
            .iter()
            .flat_map(|l| l.chars())
            .all(|c| !c.is_control()),
        "{lines:?}"
    );
}

#[tokio::test]
async fn an_edit_shows_its_diff_and_writes_only_on_y() {
    let mut h = Harness::open(book(), "accounts").await;
    h.press(KeyCode::Char('l')).await;
    h.press(KeyCode::Char('e')).await;
    h.ctrl('u').await;
    h.typed("-60").await;
    h.press(KeyCode::Enter).await;
    let confirm = h.screen();
    assert!(
        confirm
            .iter()
            .any(|l| l.contains("Write to 'Accounts'!B2?")),
        "{confirm:#?}"
    );
    assert!(
        confirm.iter().any(|l| l.contains("B2     -50  →  -60")),
        "{confirm:#?}"
    );
    assert!(h.puts().is_empty(), "nothing is written before y");

    h.press(KeyCode::Char('y')).await;
    assert_eq!(h.puts(), ["put 'Accounts'!B2"]);
    assert_eq!(
        h.book.cell(&id(), "Accounts", at("B2")),
        Cell::Number(-60.0)
    );
    let lines = h.screen();
    assert_eq!(
        lines[3],
        " 2 Litigation     -60 Open   ann@example.com 2024-01-01"
    );
    assert_eq!(lines[11], " Wrote 1 cell to 'Accounts'!B2");
}

#[tokio::test]
async fn n_cancels_a_reviewed_edit_without_writing() {
    let mut h = Harness::open(book(), "accounts").await;
    h.press(KeyCode::Char('e')).await;
    h.typed("x").await;
    h.press(KeyCode::Enter).await;
    h.press(KeyCode::Char('n')).await;
    assert!(h.puts().is_empty());
    assert!(book_of(&h.app).modal.is_none());
    assert_eq!(
        h.app.banner,
        Some(Banner::Info("Cancelled. Nothing was written".to_owned()))
    );
}

#[tokio::test]
async fn a_leading_equals_writes_a_formula_and_ctrl_t_writes_text() {
    let mut h = Harness::open(book(), "accounts").await;
    h.press(KeyCode::Char('l')).await;
    h.press(KeyCode::Char('e')).await;
    h.ctrl('u').await;
    h.typed("=1+1").await;
    h.press(KeyCode::Enter).await;
    assert!(
        h.screen()
            .iter()
            .any(|l| l.contains("Sheets evaluates the formula."))
    );
    h.press(KeyCode::Char('y')).await;
    assert_eq!(h.puts(), ["put user-entered 'Accounts'!B2"]);

    h.press(KeyCode::Char('j')).await;
    h.press(KeyCode::Char('e')).await;
    h.ctrl('u').await;
    h.typed("=1+1").await;
    h.ctrl('t').await;
    h.press(KeyCode::Enter).await;
    h.press(KeyCode::Char('y')).await;
    assert_eq!(
        h.puts(),
        ["put user-entered 'Accounts'!B2", "put 'Accounts'!B3"]
    );
    assert_eq!(h.book.cell(&id(), "Accounts", at("B3")), Cell::from("=1+1"));
}

#[test]
fn typed_input_reads_as_numbers_booleans_formulas_or_text() {
    use app::{Input, Typed};
    let value = |text: &str| Input::with(text).typed().unwrap();
    assert_eq!(value("-60"), Typed::Value(Cell::Number(-60.0)));
    assert_eq!(value(" 1.5 "), Typed::Value(Cell::Number(1.5)));
    assert_eq!(value("TRUE"), Typed::Value(Cell::Bool(true)));
    assert_eq!(value(""), Typed::Value(Cell::Empty));
    assert_eq!(value("  "), Typed::Value(Cell::Empty));
    assert_eq!(value("inf"), Typed::Value(Cell::from("inf")));
    assert_eq!(value("Open"), Typed::Value(Cell::from("Open")));
    assert!(matches!(value("=SUM(B2:B4)"), Typed::Formula(_)));
    assert!(Input::with("=").typed().is_err());
    let forced = Input {
        text_only: true,
        ..Input::with("=SUM(B2:B4)")
    };
    assert_eq!(forced.typed(), Ok(Typed::Value(Cell::from("=SUM(B2:B4)"))));
}

#[tokio::test]
async fn a_text_cell_that_looks_like_a_number_stays_text_when_saved_unchanged() {
    let mut book = book();
    book = book.with_tab(
        &id(),
        "Codes",
        vec![vec![Cell::from("Code")], vec![Cell::from("007")]],
    );
    let mut h = Harness::open(book, "accounts").await;
    h.press(KeyCode::Char('[')).await;
    h.press(KeyCode::Char('e')).await;
    h.press(KeyCode::Enter).await;
    let lines = h.screen();
    assert!(
        lines.iter().any(|l| l.contains("Nothing changes")),
        "{lines:#?}"
    );
    h.press(KeyCode::Char('y')).await;
    assert!(h.puts().is_empty());
    assert_eq!(
        h.app.banner,
        Some(Banner::Info(
            "Already in place. Nothing was written".to_owned()
        ))
    );
}

#[tokio::test]
async fn a_cell_changed_since_the_review_is_not_written_and_shows_its_new_value() {
    let mut h = Harness::open(book(), "accounts").await;
    h.press(KeyCode::Char('l')).await;
    h.press(KeyCode::Char('e')).await;
    h.ctrl('u').await;
    h.typed("7").await;
    h.press(KeyCode::Enter).await;
    h.book.set(&id(), "Accounts", at("B2"), Cell::Number(99.0));
    h.press(KeyCode::Char('y')).await;
    assert!(h.puts().is_empty(), "a stale edit writes nothing");
    let lines = h.screen();
    assert!(
        lines.iter().any(|l| l.contains("Changed since you looked")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("B2     you saw -50   now 99")),
        "{lines:#?}"
    );
    h.press(KeyCode::Esc).await;
    assert_eq!(
        h.screen()[3],
        " 2 Litigation      99 Open   ann@example.com 2024-01-01"
    );
}

#[tokio::test]
async fn an_append_writes_one_row_below_the_data() {
    let mut h = Harness::open(book(), "accounts").await;
    h.press(KeyCode::Char('a')).await;
    h.typed("Retail").await;
    h.press(KeyCode::Tab).await;
    h.typed("5").await;
    h.press(KeyCode::Enter).await;
    let lines = h.screen();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("Write to 'Accounts'!A5:E5?")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("A5     (empty)  →  \"Retail\""))
    );
    assert!(lines.iter().any(|l| l.contains("B5     (empty)  →  5")));
    h.press(KeyCode::Char('y')).await;
    assert_eq!(h.puts(), ["put 'Accounts'!A5:E5"]);
    let lines = h.screen();
    assert_eq!(lines[6], " 5 Retail           5");
    assert!(
        lines[10].starts_with(" Accounts · 4 data rows"),
        "{}",
        lines[10]
    );
}

#[tokio::test]
async fn opening_a_sheet_that_is_not_shared_leaves_a_banner_on_the_picker() {
    let other = "1NoTsHaReDxXxXxXxXxXxXxXxXxXxXxXxXxXxXxXxXxX";
    let h = Harness::open(book(), other).await;
    assert!(matches!(h.app.screen, Screen::Picker(ref p) if !p.opening));
    assert_eq!(
        h.app.banner,
        Some(Banner::Error(
            "spreadsheet not shared with peek-bot@acme.iam.gserviceaccount.com (or it does not \
             exist). Share it from the Sheets UI"
                .to_owned()
        ))
    );
    let footer = &h.screen()[11];
    assert!(
        footer.starts_with(" spreadsheet not shared with peek-bot@acme.iam.gserviceaccount.com")
            && footer.ends_with('…')
            && footer.chars().count() == usize::from(SIZE.width),
        "{footer:?}"
    );
}

#[tokio::test]
async fn pasted_text_never_runs_book_keys() {
    let mut h = Harness::open(book(), "accounts").await;
    h.send(Msg::Paste("eqy".to_owned())).await;
    assert!(!h.app.quit);
    assert!(book_of(&h.app).modal.is_none());
}

#[tokio::test]
async fn q_quits_but_types_inside_an_edit() {
    let mut h = Harness::open(book(), "accounts").await;
    h.press(KeyCode::Char('e')).await;
    h.ctrl('u').await;
    h.typed("q").await;
    assert!(!h.app.quit);
    assert!(matches!(
        book_of(&h.app).modal,
        Some(Modal::Edit { ref input, .. }) if input.text == "q"
    ));
    h.press(KeyCode::Esc).await;
    h.press(KeyCode::Char('q')).await;
    assert!(h.app.quit);
}

#[tokio::test]
async fn g_jumps_to_the_last_row_of_a_long_tab() {
    let mut rows = vec![vec![Cell::from("Entry"), Cell::from("Amount")]];
    rows.extend((1..=1204).map(|i| {
        vec![
            Cell::from(format!("e{i}").as_str()),
            Cell::Number(f64::from(i)),
        ]
    }));
    let book = Book::new().with_tab(&id(), "Ledger", rows);
    let mut h = Harness::open(book, "accounts").await;
    h.press(KeyCode::Char('G')).await;
    let lines = h.screen();
    assert_eq!(lines[9], "1205 e1204   1204", "{lines:#?}");
    assert!(
        lines[10].starts_with(" Ledger · 1,204 data rows"),
        "{}",
        lines[10]
    );
    h.press(KeyCode::Char('g')).await;
    assert_eq!(h.screen()[3], "   2 e1         1");
}

#[tokio::test]
async fn a_smaller_terminal_scrolls_to_keep_the_cursor_on_screen() {
    let mut rows = vec![vec![Cell::from("Entry")]];
    rows.extend((1..=20).map(|i| vec![Cell::from(format!("e{i}").as_str())]));
    let mut h = Harness::open(Book::new().with_tab(&id(), "Ledger", rows), "accounts").await;
    for _ in 0..6 {
        h.press(KeyCode::Char('j')).await;
    }
    assert_eq!(h.screen()[9], " 8 e7");
    let small = Size {
        width: 40,
        height: 8,
    };
    h.send(Msg::Resize(small)).await;
    let lines = h.screen();
    assert_eq!(lines.len(), 8);
    assert_eq!(&lines[3..6], [" 6 e5", " 7 e6", " 8 e7"]);
}

/// One tab of `rows` data rows, as describe reports it.
fn workbook(rows: u32) -> Workbook {
    Workbook {
        id: id(),
        title: "Ledger".to_owned(),
        tabs: vec![TabSummary {
            id: TabId(0),
            title: TabTitle::new("Ledger"),
            index: 0,
            grid: GridSize {
                rows: rows + 1,
                cols: 1,
            },
            data_rows: RowCount::Exact(rows),
            columns: vec![ColumnInfo {
                name: ColumnName::new("Entry"),
                header: ColumnName::new("Entry"),
                col: Col(0),
                access: ColumnAccess::Open(ColumnKind::Text),
            }],
        }],
    }
}

/// Rows `from..to` of the Ledger, as page `from / PAGE` of a query over `total` rows.
fn page(from: u32, to: u32, total: u32, next: Option<Cursor>) -> RowsPage {
    RowsPage {
        columns: vec![ColumnName::new("Entry")],
        rows: (from..to)
            .map(|r| RowValues {
                row: Row(r + 1),
                values: vec![Cell::from(format!("e{r}").as_str())],
            })
            .collect(),
        matched: total,
        next,
    }
}

/// The Ledger opened, with page 0's request returned.
fn opened(rows: u32) -> (App, Vec<Cmd>) {
    let sheet = SpreadsheetRef::parse("accounts").unwrap();
    let (mut app, _) = App::start(Ok(Vec::new()), Some("accounts"), SIZE);
    let cmds = app::update(
        &mut app,
        Msg::Described {
            sheet,
            result: Ok(workbook(rows)),
        },
    );
    (app, cmds)
}

fn requested(cmds: &[Cmd]) -> Vec<(u32, Option<Cursor>)> {
    cmds.iter()
        .map(|cmd| match cmd {
            Cmd::Page { page, cursor, .. } => (*page, cursor.clone()),
            other => panic!("expected a page request, got {other:?}"),
        })
        .collect()
}

#[test]
fn a_far_page_is_fetched_with_page_zeros_cursor_moved_to_it() {
    let (mut app, cmds) = opened(1204);
    assert_eq!(requested(&cmds), [(0, None)]);
    let g = Msg::Key(KeyEvent::from(KeyCode::Char('G')));
    assert!(
        app::update(&mut app, g).is_empty(),
        "page 2 waits for page 0"
    );
    let anchor = Cursor::parse(&format!("{}.{PAGE}", "ab".repeat(16))).unwrap();
    let arrived = Msg::Page {
        tab: TabId(0),
        page: 0,
        result: Ok(page(0, PAGE, 1204, Some(anchor.clone()))),
    };
    let cmds = app::update(&mut app, arrived);
    assert_eq!(requested(&cmds), [(2, Some(anchor.at(2 * PAGE)))]);
}

#[test]
fn an_expired_cursor_drops_the_tab_and_starts_again_from_page_zero() {
    let (mut app, _) = opened(1204);
    let anchor = Cursor::parse(&format!("{}.{PAGE}", "ab".repeat(16))).unwrap();
    let first = page(0, PAGE, 1204, Some(anchor));
    app::update(
        &mut app,
        Msg::Page {
            tab: TabId(0),
            page: 0,
            result: Ok(first),
        },
    );
    let cmds = app::update(&mut app, Msg::Key(KeyEvent::from(KeyCode::Char('G'))));
    assert_eq!(requested(&cmds).len(), 1);
    let expired = Msg::Page {
        tab: TabId(0),
        page: 2,
        result: Err(Error::CursorExpired),
    };
    assert_eq!(requested(&app::update(&mut app, expired)), [(0, None)]);
    assert_eq!(
        app.banner, None,
        "an expired cursor is routine, not an error"
    );
}

#[test]
fn a_failed_page_shows_its_error_and_keeps_the_session() {
    let (mut app, _) = opened(3);
    let failed = Msg::Page {
        tab: TabId(0),
        page: 0,
        result: Err(Error::ApiDisabled),
    };
    assert!(app::update(&mut app, failed).is_empty());
    assert!(
        matches!(app.banner, Some(Banner::Error(ref e)) if e.starts_with("the Google Sheets API is disabled"))
    );
    assert!(!app.quit);
    assert!(matches!(app.screen, Screen::Book(_)));
}

#[test]
fn edits_propose_the_focused_cell() {
    let (mut app, _) = opened(3);
    app::update(
        &mut app,
        Msg::Page {
            tab: TabId(0),
            page: 0,
            result: Ok(page(0, 3, 3, None)),
        },
    );
    for key in [KeyCode::Char('j'), KeyCode::Char('e'), KeyCode::End] {
        app::update(&mut app, Msg::Key(KeyEvent::from(key)));
    }
    app::update(&mut app, Msg::Paste("!".to_owned()));
    let cmds = app::update(&mut app, Msg::Key(KeyEvent::from(KeyCode::Enter)));
    let [Cmd::Propose(_, Edit::Update { at, values, .. })] = cmds.as_slice() else {
        panic!("expected one update proposal, got {cmds:?}")
    };
    assert_eq!(at.to_string(), "A3");
    assert_eq!(values.rows().next().unwrap(), &[Cell::from("e1!")]);
    assert!(matches!(book_of(&app).modal, Some(Modal::Proposing)));
}

/// An agent's edit setting Status on sheet row `row` of Accounts.
fn status(row: u32, value: &str) -> AgentEdit {
    AgentEdit::Update {
        tab: TabTitle::new("Accounts"),
        row: Row(row - 1),
        rows: vec![vec![(ColumnName::new("Status"), Cell::from(value))]],
    }
}

#[tokio::test]
async fn the_status_bar_counts_proposals_and_p_shows_one_with_its_note_and_diff() {
    let note = "Paid in full\u{1b}]52;c;ZXZpbA==\u{7}";
    let mut h =
        Harness::after_proposals(book(), "accounts", vec![(status(2, "Closed"), note)]).await;
    let lines = h.screen();
    assert!(
        lines[10].contains("· 5 columns · 1 proposal to review (p) ·"),
        "{}",
        lines[10]
    );
    assert!(lines[11].contains("p proposals"), "{}", lines[11]);

    h.press(KeyCode::Char('p')).await;
    let lines = h.screen();
    let shown = lines.join("\n");
    for expected in [
        " Proposal 1 of 1 · accounts ",
        "'Accounts'!C2",
        "  from an agent (peek mcp, pid ",
        "  note from the agent, unverified: \"Paid in full\u{FFFD}]52;c;ZXZpbA==\u{FFFD}\"",
        "    C2     \"Open\"  ->  \"Closed\"",
    ] {
        assert!(shown.contains(expected), "{expected:?} in\n{shown}");
    }
    assert!(
        lines
            .iter()
            .flat_map(|l| l.chars())
            .all(|c| !c.is_control())
    );
    assert!(lines[11].contains("y approve and write"), "{}", lines[11]);
    assert!(h.puts().is_empty(), "nothing is written before y");

    h.press(KeyCode::Char('y')).await;
    assert_eq!(h.puts(), ["put 'Accounts'!C2"]);
    assert!(
        h.app.review.is_none(),
        "the pane closes once nothing is left"
    );
    assert!(h.app.pending.is_empty());
    let lines = h.screen();
    assert_eq!(
        lines[3], " 2 Litigation     -50 Closed ann@example.com 2024-01-01",
        "the grid reloaded"
    );
    assert_eq!(lines[11], " wrote 1 cell to 'Accounts'!C2");
    assert!(!lines[10].contains("proposal"), "{}", lines[10]);
}

#[tokio::test]
async fn n_rejects_tab_moves_on_and_esc_closes_without_deciding() {
    let edits = vec![
        (status(2, "Closed"), "first"),
        (status(3, "Open"), "second"),
    ];
    let mut h = Harness::after_proposals(book(), "accounts", edits).await;
    h.press(KeyCode::Char('p')).await;
    assert!(
        h.screen()
            .join("\n")
            .contains(" Proposal 1 of 2 · accounts ")
    );
    h.press(KeyCode::Tab).await;
    let shown = h.screen().join("\n");
    assert!(shown.contains(" Proposal 2 of 2 · accounts "), "{shown}");
    assert!(shown.contains("'Accounts'!C3"), "{shown}");
    h.press(KeyCode::Char('n')).await;
    let shown = h.screen().join("\n");
    assert!(shown.contains(" Proposal 1 of 1 · accounts "), "{shown}");
    assert!(shown.contains("'Accounts'!C2"), "{shown}");
    assert_eq!(
        h.app.banner,
        Some(Banner::Info("rejected. Nothing was written".to_owned()))
    );
    h.press(KeyCode::Esc).await;
    assert!(h.app.review.is_none());
    assert!(h.puts().is_empty());
    let left = h.peek.pending().unwrap();
    assert_eq!(left.len(), 1, "Esc decided nothing");
    assert_eq!(left[0].proposal.target().to_string(), "'Accounts'!C2");
}

#[tokio::test]
async fn p_with_nothing_pending_says_so() {
    let mut h = Harness::open(book(), "accounts").await;
    h.press(KeyCode::Char('p')).await;
    assert!(h.app.review.is_none());
    assert_eq!(
        h.app.banner,
        Some(Banner::Info("No proposals wait for review".to_owned()))
    );
}
