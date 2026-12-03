//! The TUI as data. `update` takes one message and returns the commands for the shell to run
//! against `Peek<Human>`, so tests drive the whole TUI with no terminal and no network. The view
//! reads `App` and nothing else.

use crate::engine::model::{
    Block, Cell, CellRef, ColumnKind, Formula, ParseError, Row, RowCount, SpreadsheetRef, TabId,
    TabTitle,
};
use crate::engine::{
    ApplyOutcome, ChangeId, ColumnAccess, Cursor, Edit, Error, Limit, Listed, Proposal, Review,
    RowValues, RowsPage, Status, TabSummary, Workbook,
};
use crate::review;
use crate::text::SafeText;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use std::collections::{HashMap, HashSet};
use unicode_width::UnicodeWidthStr;

/// Rows per page. Each page is one `query`, and the engine's snapshot cache makes every page
/// after the first cost no extra read of the tab.
pub const PAGE: u32 = Limit::MAX;

/// Lines around the grid: tab strip, column letters, header row, status bar, and footer.
const CHROME: u16 = 5;
const MIN_WIDTH: u16 = 3;
const MAX_WIDTH: u16 = 24;

pub struct App {
    pub screen: Screen,
    /// One line in the footer. An info line clears on the next key; an error stays until Esc
    /// or the next banner.
    pub banner: Option<Banner>,
    pub help: bool,
    /// Agents' proposals waiting for review, as last read from the ledger.
    pub pending: Vec<Review>,
    /// Open over whichever screen is showing.
    pub review: Option<ReviewPane>,
    pub size: Size,
    pub quit: bool,
}

/// The pane that shows one pending proposal at a time.
#[derive(Default)]
pub struct ReviewPane {
    /// Index into `App::pending`.
    pub selected: usize,
    /// Lines of the selected proposal scrolled past.
    pub scroll: usize,
    /// An approval or rejection is in flight.
    pub busy: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Banner {
    Info(String),
    Error(String),
}

pub enum Screen {
    Picker(Picker),
    Book(Box<Book>),
}

pub struct Picker {
    /// The registered spreadsheets.
    pub sheets: Vec<Listed>,
    pub selected: usize,
    /// A URL, id, or alias typed or pasted instead of picking.
    pub input: Input,
    /// A describe is in flight.
    pub opening: bool,
}

pub struct Book {
    pub sheet: SpreadsheetRef,
    pub workbook: Workbook,
    /// Index into `workbook.tabs`.
    pub tab: usize,
    /// One per tab of `workbook`.
    pub tabs: HashMap<TabId, TabState>,
    pub modal: Option<Modal>,
}

/// Where the cursor sits on one tab, what is scrolled into view, and the tab's loaded pages.
pub struct TabState {
    /// Data row index: 0 is sheet row 2, the first row under the header.
    pub row: u32,
    /// Index into the tab's named columns.
    pub col: usize,
    pub top: u32,
    pub left: usize,
    /// Display width of each named column, grown as pages arrive.
    pub widths: Vec<u16>,
    pub pages: Pages,
}

/// The page cache of one tab, keyed by page number. Dropped whole whenever the tab may have
/// changed: after an apply, an expired cursor, or a reload.
#[derive(Default)]
pub struct Pages {
    loaded: HashMap<u32, Vec<RowValues>>,
    loading: HashSet<u32>,
    /// Page 0's next cursor. Moved to any offset, it fetches any later page directly.
    anchor: Option<Cursor>,
    /// The exact data row count, which every page reports.
    counted: Option<u32>,
}

pub enum Modal {
    Edit {
        at: CellRef,
        input: Input,
    },
    Append {
        fields: Vec<Input>,
        focus: usize,
    },
    Proposing,
    Confirm(Proposal),
    Applying(Proposal),
    /// The target changed after the proposal was read, so nothing was written.
    Stale {
        proposal: Proposal,
        current: Block,
    },
}

/// A one-line text field. `text_only` (Ctrl-T) writes what was typed as text, even when it
/// looks like a number, a boolean, or a formula.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Input {
    pub text: String,
    /// Characters before the cursor.
    pub cursor: usize,
    pub text_only: bool,
}

/// What an input means once written.
#[derive(Debug, PartialEq)]
pub enum Typed {
    Value(Cell),
    Formula(Formula),
}

pub enum Msg {
    Key(KeyEvent),
    Paste(String),
    Resize(Size),
    Described {
        sheet: SpreadsheetRef,
        result: Result<Workbook, Error>,
    },
    Page {
        tab: TabId,
        page: u32,
        result: Result<RowsPage, Error>,
    },
    Proposed(Result<Proposal, Error>),
    Applied(Result<ApplyOutcome, Error>),
    /// `open` opens the review pane once the list arrives.
    Pending {
        open: bool,
        result: Result<Vec<Review>, Error>,
    },
    Decided {
        change: ChangeId,
        result: Result<Status, Error>,
    },
}

/// The engine calls the TUI makes.
#[derive(Debug)]
pub enum Cmd {
    Describe(SpreadsheetRef),
    Page {
        sheet: SpreadsheetRef,
        tab: TabTitle,
        id: TabId,
        page: u32,
        cursor: Option<Cursor>,
    },
    Propose(SpreadsheetRef, Edit),
    Apply(Proposal),
    Pending {
        open: bool,
    },
    Approve(ChangeId),
    Reject(ChangeId),
}

impl App {
    /// The picker over the registered sheets, opening `open` at once when given.
    pub fn start(
        sheets: Result<Vec<Listed>, Error>,
        open: Option<&str>,
        size: Size,
    ) -> (App, Vec<Cmd>) {
        let (sheets, banner) = match sheets {
            Ok(sheets) => (sheets, None),
            Err(e) => (Vec::new(), Some(Banner::Error(e.to_string()))),
        };
        let mut app = App {
            screen: Screen::Picker(Picker {
                sheets,
                selected: 0,
                input: Input::with(open.unwrap_or_default()),
                opening: false,
            }),
            banner,
            help: false,
            pending: Vec::new(),
            review: None,
            size,
            quit: false,
        };
        let mut cmds = vec![Cmd::Pending { open: false }];
        if open.is_some() {
            cmds.extend(open_picked(&mut app));
        }
        (app, cmds)
    }
}

pub fn update(app: &mut App, msg: Msg) -> Vec<Cmd> {
    match msg {
        Msg::Key(key) => key_pressed(app, key),
        Msg::Paste(text) => {
            if let Some(input) = focused_input(&mut app.screen) {
                input.insert(&text);
            }
            Vec::new()
        }
        Msg::Resize(size) => {
            app.size = size;
            match &mut app.screen {
                Screen::Book(book) => book.settle(size),
                Screen::Picker(_) => Vec::new(),
            }
        }
        Msg::Described { sheet, result } => described(app, sheet, result),
        Msg::Page { tab, page, result } => paged(app, tab, page, result),
        Msg::Proposed(result) => {
            if let Screen::Book(book) = &mut app.screen {
                match result {
                    Ok(proposal) => book.modal = Some(Modal::Confirm(proposal)),
                    Err(e) => {
                        book.modal = None;
                        app.banner = Some(Banner::Error(e.to_string()));
                    }
                }
            }
            Vec::new()
        }
        Msg::Applied(result) => applied(app, result),
        Msg::Pending { open, result } => listed(app, open, result),
        Msg::Decided { change, result } => decided(app, change, result),
    }
}

/// Rows of the grid on a terminal `size` high.
pub fn grid_rows(size: Size) -> u32 {
    u32::from(size.height.saturating_sub(CHROME).max(1))
}

/// Width of the row-number gutter for a tab of `rows` data rows, its trailing space included.
pub fn gutter(rows: u32) -> u16 {
    let digits = (rows + 1).to_string().len() as u16;
    digits.max(2) + 1
}

fn key_pressed(app: &mut App, key: KeyEvent) -> Vec<Cmd> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.quit = true;
        return Vec::new();
    }
    if matches!(app.banner, Some(Banner::Info(_))) {
        app.banner = None;
    }
    if app.help {
        app.help = false;
        return Vec::new();
    }
    if app.review.is_some() {
        return review_key(app, key);
    }
    match &app.screen {
        Screen::Picker(_) => picker_key(app, key),
        Screen::Book(book) if book.modal.is_some() => modal_key(app, key),
        Screen::Book(_) => book_key(app, key),
    }
}

fn picker_key(app: &mut App, key: KeyEvent) -> Vec<Cmd> {
    let Screen::Picker(picker) = &mut app.screen else {
        return Vec::new();
    };
    if picker.opening {
        return Vec::new();
    }
    let empty = picker.input.text.is_empty();
    match key.code {
        KeyCode::Enter => return open_picked(app),
        KeyCode::Esc if empty => app.quit = true,
        KeyCode::Esc => picker.input = Input::default(),
        KeyCode::Char('q') if empty => app.quit = true,
        KeyCode::Char('?') if empty => app.help = true,
        KeyCode::Char('p') if empty => return vec![Cmd::Pending { open: true }],
        KeyCode::Up => picker.selected = picker.selected.saturating_sub(1),
        KeyCode::Down => {
            picker.selected = (picker.selected + 1).min(picker.sheets.len().saturating_sub(1));
        }
        _ => picker.input.key(key),
    }
    Vec::new()
}

/// Opens what was typed, or else the selected registered sheet.
fn open_picked(app: &mut App) -> Vec<Cmd> {
    let Screen::Picker(picker) = &mut app.screen else {
        return Vec::new();
    };
    let typed = picker.input.text.trim();
    let sheet = if typed.is_empty() {
        match picker.sheets.get(picker.selected) {
            Some(listed) => SpreadsheetRef::Alias(listed.alias.clone()),
            None => {
                app.banner = Some(Banner::Error(
                    "Nothing is registered yet. Paste a spreadsheet URL or id".to_owned(),
                ));
                return Vec::new();
            }
        }
    } else {
        match SpreadsheetRef::parse(typed) {
            Ok(sheet) => sheet,
            Err(e) => {
                app.banner = Some(Banner::Error(e.to_string()));
                return Vec::new();
            }
        }
    };
    picker.opening = true;
    vec![Cmd::Describe(sheet)]
}

fn book_key(app: &mut App, key: KeyEvent) -> Vec<Cmd> {
    let size = app.size;
    let Screen::Book(book) = &mut app.screen else {
        return Vec::new();
    };
    let step = match key.code {
        KeyCode::Up | KeyCode::Char('k') => Step::Up,
        KeyCode::Down | KeyCode::Char('j') => Step::Down,
        KeyCode::Left | KeyCode::Char('h') => Step::Left,
        KeyCode::Right | KeyCode::Char('l') => Step::Right,
        KeyCode::PageUp => Step::PageUp,
        KeyCode::PageDown => Step::PageDown,
        KeyCode::Char('g') | KeyCode::Home => Step::Top,
        KeyCode::Char('G') | KeyCode::End => Step::Bottom,
        KeyCode::Char('0') => Step::First,
        KeyCode::Char('$') => Step::Last,
        KeyCode::Tab | KeyCode::Char(']') => Step::NextTab,
        KeyCode::BackTab | KeyCode::Char('[') => Step::PreviousTab,
        KeyCode::Char('e') => {
            if let Err(why) = book.begin_edit() {
                app.banner = Some(Banner::Info(why.to_owned()));
            }
            return Vec::new();
        }
        KeyCode::Char('a') => {
            if let Err(why) = book.begin_append() {
                app.banner = Some(Banner::Info(why.to_owned()));
            }
            return Vec::new();
        }
        KeyCode::Char('r') => {
            return vec![
                Cmd::Describe(book.sheet.clone()),
                Cmd::Pending { open: false },
            ];
        }
        KeyCode::Char('p') => return vec![Cmd::Pending { open: true }],
        KeyCode::Char('?') => {
            app.help = true;
            return Vec::new();
        }
        KeyCode::Char('q') => {
            app.quit = true;
            return Vec::new();
        }
        KeyCode::Esc => {
            app.banner = None;
            return Vec::new();
        }
        _ => return Vec::new(),
    };
    book.step(step, size)
}

fn modal_key(app: &mut App, key: KeyEvent) -> Vec<Cmd> {
    let Screen::Book(book) = &mut app.screen else {
        return Vec::new();
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match (&mut book.modal, key.code) {
        (Some(Modal::Edit { .. } | Modal::Append { .. }), KeyCode::Esc) => book.modal = None,
        (Some(Modal::Edit { .. } | Modal::Append { .. }), KeyCode::Enter) => {
            return match book.edit_from_modal() {
                Ok(edit) => {
                    book.modal = Some(Modal::Proposing);
                    vec![Cmd::Propose(book.sheet.clone(), edit)]
                }
                Err(why) => {
                    app.banner = Some(Banner::Error(why));
                    Vec::new()
                }
            };
        }
        (Some(Modal::Edit { input, .. }), KeyCode::Char('t')) if ctrl => {
            input.text_only = !input.text_only;
        }
        (Some(Modal::Edit { input, .. }), _) => input.key(key),
        (Some(Modal::Append { fields, focus }), KeyCode::Char('t')) if ctrl => {
            fields[*focus].text_only = !fields[*focus].text_only;
        }
        (Some(Modal::Append { fields, focus }), KeyCode::Tab | KeyCode::Down) => {
            *focus = (*focus + 1) % fields.len();
        }
        (Some(Modal::Append { fields, focus }), KeyCode::BackTab | KeyCode::Up) => {
            *focus = (*focus + fields.len() - 1) % fields.len();
        }
        (Some(Modal::Append { fields, focus }), _) => fields[*focus].key(key),
        (Some(Modal::Confirm(_)), KeyCode::Char('y')) => {
            let Some(Modal::Confirm(proposal)) = book.modal.take() else {
                unreachable!("matched a confirm modal")
            };
            book.modal = Some(Modal::Applying(proposal.clone()));
            return vec![Cmd::Apply(proposal)];
        }
        (Some(Modal::Confirm(_)), KeyCode::Char('n') | KeyCode::Esc) => {
            book.modal = None;
            app.banner = Some(Banner::Info("Cancelled. Nothing was written".to_owned()));
        }
        (Some(Modal::Stale { .. }), _) => book.modal = None,
        _ => {}
    }
    Vec::new()
}

fn review_key(app: &mut App, key: KeyEvent) -> Vec<Cmd> {
    let Some(pane) = &mut app.review else {
        return Vec::new();
    };
    let Some(selected) = app.pending.get(pane.selected) else {
        app.review = None;
        return Vec::new();
    };
    if pane.busy {
        return Vec::new();
    }
    let count = app.pending.len();
    let lines = review::describe(selected).len();
    let change = selected.proposal.id();
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => app.review = None,
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
            (pane.selected, pane.scroll) = ((pane.selected + 1) % count, 0);
        }
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
            (pane.selected, pane.scroll) = ((pane.selected + count - 1) % count, 0);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            pane.scroll = (pane.scroll + 1).min(lines.saturating_sub(1));
        }
        KeyCode::Up | KeyCode::Char('k') => pane.scroll = pane.scroll.saturating_sub(1),
        KeyCode::Char('y') => {
            pane.busy = true;
            return vec![Cmd::Approve(change)];
        }
        KeyCode::Char('n') => {
            pane.busy = true;
            return vec![Cmd::Reject(change)];
        }
        _ => {}
    }
    Vec::new()
}

/// A fresh read of the ledger. The pane closes once nothing is left to review.
fn listed(app: &mut App, open: bool, result: Result<Vec<Review>, Error>) -> Vec<Cmd> {
    match result {
        Ok(pending) => app.pending = pending,
        Err(e) => {
            app.banner = Some(Banner::Error(e.to_string()));
            return Vec::new();
        }
    }
    if app.pending.is_empty() {
        app.review = None;
        if open {
            app.banner = Some(Banner::Info("No proposals wait for review".to_owned()));
        }
        return Vec::new();
    }
    if open && app.review.is_none() {
        app.review = Some(ReviewPane::default());
    }
    if let Some(pane) = &mut app.review {
        pane.selected = pane.selected.min(app.pending.len() - 1);
    }
    Vec::new()
}

/// Says what the decision came to, re-reads the ledger, and reloads the open workbook if the
/// proposal was for it.
fn decided(app: &mut App, change: ChangeId, result: Result<Status, Error>) -> Vec<Cmd> {
    if let Some(pane) = &mut app.review {
        (pane.busy, pane.scroll) = (false, 0);
    }
    let review = app
        .pending
        .iter()
        .find(|r| r.proposal.id() == change)
        .cloned();
    app.banner = match (&result, &review) {
        (Ok(status), Some(review)) => Some(Banner::Info(review::decided(*status, review))),
        (Err(e), _) => Some(Banner::Error(e.to_string())),
        (Ok(_), None) => None,
    };
    let mut cmds = vec![Cmd::Pending { open: false }];
    if let (Screen::Book(book), Some(review)) = (&app.screen, review)
        && book.workbook.id == *review.proposal.spreadsheet()
    {
        cmds.push(Cmd::Describe(book.sheet.clone()));
    }
    cmds
}

fn described(app: &mut App, sheet: SpreadsheetRef, result: Result<Workbook, Error>) -> Vec<Cmd> {
    let size = app.size;
    let workbook = match result {
        Ok(workbook) => workbook,
        Err(e) => {
            if let Screen::Picker(picker) = &mut app.screen {
                picker.opening = false;
            }
            app.banner = Some(Banner::Error(e.to_string()));
            return Vec::new();
        }
    };
    if let Screen::Book(book) = &mut app.screen {
        return book.reload(workbook, size);
    }
    let mut book = Book::new(sheet, workbook);
    let cmds = book.settle(size);
    app.screen = Screen::Book(Box::new(book));
    cmds
}

fn paged(app: &mut App, tab: TabId, page: u32, result: Result<RowsPage, Error>) -> Vec<Cmd> {
    let size = app.size;
    let Screen::Book(book) = &mut app.screen else {
        return Vec::new();
    };
    let Some(summary) = book.workbook.tabs.iter().find(|t| t.id == tab) else {
        return Vec::new();
    };
    let state = book.tabs.get_mut(&tab).expect("every tab has state");
    // A page dropped from the cache while in flight answers for contents that may be gone.
    if !state.pages.loading.remove(&page) {
        return Vec::new();
    }
    match result {
        Ok(rows) => {
            let names = summary.columns.iter().map(|c| &c.name);
            if !rows.columns.iter().eq(names) {
                app.banner = Some(Banner::Info(
                    "The header row changed, so the workbook was reloaded".to_owned(),
                ));
                return vec![Cmd::Describe(book.sheet.clone())];
            }
            if page == 0 {
                state.pages.anchor = rows.next;
            }
            state.pages.counted = Some(rows.matched);
            state.widen(summary, &rows.rows);
            state.pages.loaded.insert(page, rows.rows);
        }
        Err(Error::CursorExpired) => state.pages = Pages::default(),
        Err(e) => {
            app.banner = Some(Banner::Error(e.to_string()));
            return Vec::new();
        }
    }
    if book.workbook.tabs[book.tab].id == tab {
        book.settle(size)
    } else {
        Vec::new()
    }
}

fn applied(app: &mut App, result: Result<ApplyOutcome, Error>) -> Vec<Cmd> {
    let size = app.size;
    let Screen::Book(book) = &mut app.screen else {
        return Vec::new();
    };
    let Some(Modal::Applying(proposal)) = book.modal.take() else {
        return Vec::new();
    };
    if let Some(state) = book.tabs.get_mut(&proposal.tab_id()) {
        state.pages = Pages::default();
    }
    match result {
        Ok(ApplyOutcome::Applied { cells }) => {
            let plural = if cells == 1 { "" } else { "s" };
            app.banner = Some(Banner::Info(format!(
                "Wrote {cells} cell{plural} to {}",
                proposal.target()
            )));
        }
        Ok(ApplyOutcome::AlreadyApplied) => {
            app.banner = Some(Banner::Info(
                "Already in place. Nothing was written".to_owned(),
            ));
        }
        Ok(ApplyOutcome::Stale { current }) => {
            book.modal = Some(Modal::Stale { proposal, current });
        }
        Err(e) => app.banner = Some(Banner::Error(e.to_string())),
    }
    book.settle(size)
}

fn focused_input(screen: &mut Screen) -> Option<&mut Input> {
    match screen {
        Screen::Picker(picker) if !picker.opening => Some(&mut picker.input),
        Screen::Book(book) => match &mut book.modal {
            Some(Modal::Edit { input, .. }) => Some(input),
            Some(Modal::Append { fields, focus }) => fields.get_mut(*focus),
            _ => None,
        },
        Screen::Picker(_) => None,
    }
}

enum Step {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Top,
    Bottom,
    First,
    Last,
    NextTab,
    PreviousTab,
}

impl Book {
    fn new(sheet: SpreadsheetRef, workbook: Workbook) -> Self {
        let tabs = workbook
            .tabs
            .iter()
            .map(|t| (t.id, TabState::new(t)))
            .collect();
        Book {
            sheet,
            workbook,
            tab: 0,
            tabs,
            modal: None,
        }
    }

    pub fn current(&self) -> (&TabSummary, &TabState) {
        let tab = &self.workbook.tabs[self.tab];
        (tab, &self.tabs[&tab.id])
    }

    /// A fresh describe: same tab and cursor where they still exist, every page dropped.
    fn reload(&mut self, workbook: Workbook, size: Size) -> Vec<Cmd> {
        let current = self.workbook.tabs[self.tab].id;
        let mut old = std::mem::take(&mut self.tabs);
        self.tabs = workbook
            .tabs
            .iter()
            .map(|t| {
                let mut state = TabState::new(t);
                if let Some(was) = old.remove(&t.id) {
                    (state.row, state.col, state.top, state.left) =
                        (was.row, was.col, was.top, was.left);
                }
                (t.id, state)
            })
            .collect();
        self.tab = workbook
            .tabs
            .iter()
            .position(|t| t.id == current)
            .unwrap_or(0);
        self.workbook = workbook;
        self.settle(size)
    }

    fn step(&mut self, step: Step, size: Size) -> Vec<Cmd> {
        let tabs = self.workbook.tabs.len();
        let page = grid_rows(size);
        let tab = &self.workbook.tabs[self.tab];
        let state = self.tabs.get_mut(&tab.id).expect("every tab has state");
        match step {
            Step::Up => state.row = state.row.saturating_sub(1),
            Step::Down => state.row = state.row.saturating_add(1),
            Step::PageUp => state.row = state.row.saturating_sub(page),
            Step::PageDown => state.row = state.row.saturating_add(page),
            Step::Top => state.row = 0,
            Step::Bottom => state.row = u32::MAX,
            Step::Left => state.col = state.col.saturating_sub(1),
            Step::Right => state.col = state.col.saturating_add(1),
            Step::First => state.col = 0,
            Step::Last => state.col = usize::MAX,
            Step::NextTab => self.tab = (self.tab + 1) % tabs,
            Step::PreviousTab => self.tab = (self.tab + tabs - 1) % tabs,
        }
        self.settle(size)
    }

    /// Clamps the cursor into the tab, scrolls it into view, and fetches the pages on screen.
    fn settle(&mut self, size: Size) -> Vec<Cmd> {
        let tab = &self.workbook.tabs[self.tab];
        let state = self.tabs.get_mut(&tab.id).expect("every tab has state");
        let rows = state.rows(tab);
        state.row = state.row.min(rows.saturating_sub(1));
        state.col = state.col.min(tab.columns.len().saturating_sub(1));
        state.scroll(rows, size);
        state.fetch(&self.sheet, tab, size)
    }

    fn begin_edit(&mut self) -> Result<(), &'static str> {
        let (tab, state) = self.current();
        let Some(column) = tab.columns.get(state.col) else {
            return Err("Row 1 has no headers, so there is no column to edit");
        };
        if state.rows(tab) == 0 {
            return Err("No data rows yet. Press a to append one");
        }
        let at = CellRef {
            row: Row(state.row + 1),
            col: column.col,
        };
        let input = state
            .cell(state.row, state.col)
            .map_or_else(Input::default, Input::prefilled);
        self.modal = Some(Modal::Edit { at, input });
        Ok(())
    }

    fn begin_append(&mut self) -> Result<(), &'static str> {
        let (tab, _) = self.current();
        if tab.columns.is_empty() {
            return Err("Row 1 has no headers, so there are no columns to fill");
        }
        let fields = vec![Input::default(); tab.columns.len()];
        self.modal = Some(Modal::Append { fields, focus: 0 });
        Ok(())
    }

    /// The edit the open modal describes.
    fn edit_from_modal(&self) -> Result<Edit, String> {
        let (tab, _) = self.current();
        let title = tab.title.clone();
        let cell = |cell: Cell| Block::from_rows(vec![vec![cell]]).map_err(|e| e.to_string());
        match &self.modal {
            Some(Modal::Edit { at, input }) => match input.typed().map_err(|e| e.to_string())? {
                Typed::Value(value) => Ok(Edit::Update {
                    tab: title,
                    at: *at,
                    values: cell(value)?,
                }),
                Typed::Formula(formula) => Ok(Edit::Formula {
                    tab: title,
                    at: *at,
                    formula,
                }),
            },
            Some(Modal::Append { fields, .. }) => {
                let width = tab.columns.iter().map(|c| c.col.0 + 1).max().unwrap_or(0);
                let mut row = vec![Cell::Empty; width as usize];
                for (column, input) in tab.columns.iter().zip(fields) {
                    row[column.col.0 as usize] = match input.typed().map_err(|e| e.to_string())? {
                        Typed::Value(value) => value,
                        // Appends are written RAW, so a formula lands as the text typed.
                        Typed::Formula(_) => Cell::Text(input.text.clone()),
                    };
                }
                if row.iter().all(Cell::is_empty) {
                    return Err("Type a value in at least one column".to_owned());
                }
                let rows = Block::from_rows(vec![row]).map_err(|e| e.to_string())?;
                Ok(Edit::Append { tab: title, rows })
            }
            _ => Err("Nothing is being edited".to_owned()),
        }
    }
}

impl TabState {
    fn new(tab: &TabSummary) -> Self {
        let widths = tab
            .columns
            .iter()
            .map(|c| {
                let marker = if matches!(c.access, ColumnAccess::AgentsBlocked { .. }) {
                    2
                } else {
                    0
                };
                let name = SafeText::new(c.name.as_str()).as_str().width() as u16 + marker;
                name.max(c.col.letters().len() as u16)
                    .clamp(MIN_WIDTH, MAX_WIDTH)
            })
            .collect();
        TabState {
            row: 0,
            col: 0,
            top: 0,
            left: 0,
            widths,
            pages: Pages::default(),
        }
    }

    /// Exact once a page has arrived, else what describe counted.
    pub fn rows(&self, tab: &TabSummary) -> u32 {
        self.pages.counted.unwrap_or(match tab.data_rows {
            RowCount::Exact(n) | RowCount::AtLeast(n) => n,
        })
    }

    /// The count to show, with `+` while it is only a lower bound.
    pub fn rows_label(&self, tab: &TabSummary) -> (u32, bool) {
        match (self.pages.counted, tab.data_rows) {
            (Some(n), _) | (None, RowCount::Exact(n)) => (n, false),
            (None, RowCount::AtLeast(n)) => (n, true),
        }
    }

    /// `None` until the page holding `row` arrives.
    pub fn cell(&self, row: u32, col: usize) -> Option<&Cell> {
        let page = self.pages.loaded.get(&(row / PAGE))?;
        page.get((row % PAGE) as usize)?.values.get(col)
    }

    fn scroll(&mut self, rows: u32, size: Size) {
        let visible = grid_rows(size);
        if self.row < self.top {
            self.top = self.row;
        } else if self.row >= self.top + visible {
            self.top = self.row + 1 - visible;
        }
        if self.widths.is_empty() {
            return;
        }
        let width = size.width.saturating_sub(gutter(rows));
        self.left = self.left.min(self.col);
        while self.left < self.col && span(&self.widths[self.left..=self.col]) > width {
            self.left += 1;
        }
    }

    /// Commands for the pages on screen that are neither loaded nor in flight. A later page
    /// waits for page 0, whose cursor reaches it.
    fn fetch(&mut self, sheet: &SpreadsheetRef, tab: &TabSummary, size: Size) -> Vec<Cmd> {
        let rows = self.rows(tab);
        let last = (self.top + grid_rows(size)).min(rows.max(1)) - 1;
        let mut cmds = Vec::new();
        let mut request = |pages: &mut Pages, page: u32, cursor: Option<Cursor>| {
            pages.loading.insert(page);
            cmds.push(Cmd::Page {
                sheet: sheet.clone(),
                tab: tab.title.clone(),
                id: tab.id,
                page,
                cursor,
            });
        };
        for page in self.top / PAGE..=last / PAGE {
            let has = |pages: &Pages, page| {
                pages.loaded.contains_key(&page) || pages.loading.contains(&page)
            };
            if has(&self.pages, page) {
                continue;
            }
            let cursor = self.pages.anchor.as_ref().map(|a| a.at(page * PAGE));
            match (page, cursor) {
                (0, _) => request(&mut self.pages, 0, None),
                (_, Some(cursor)) => request(&mut self.pages, page, Some(cursor)),
                (_, None) if !has(&self.pages, 0) => request(&mut self.pages, 0, None),
                (_, None) => {}
            }
        }
        cmds
    }

    fn widen(&mut self, tab: &TabSummary, rows: &[RowValues]) {
        for row in rows {
            for ((width, value), column) in
                self.widths.iter_mut().zip(&row.values).zip(&tab.columns)
            {
                let shown = shown(value, kind(column.access)).as_str().width() as u16;
                *width = (*width).max(shown.min(MAX_WIDTH));
            }
        }
    }
}

/// Columns and the one-space gaps between them.
pub fn span(widths: &[u16]) -> u16 {
    let gaps = widths.len().saturating_sub(1) as u16;
    widths.iter().sum::<u16>() + gaps
}

pub fn kind(access: ColumnAccess) -> ColumnKind {
    match access {
        ColumnAccess::Open(kind) | ColumnAccess::AgentsBlocked { kind, .. } => kind,
        ColumnAccess::Blocked(_) => ColumnKind::Empty,
    }
}

/// A cell as the grid shows it. Dates are Sheets serial day numbers, shown as dates.
pub fn shown(cell: &Cell, kind: ColumnKind) -> SafeText {
    match cell {
        Cell::Empty => SafeText::default(),
        Cell::Number(n) if kind == ColumnKind::Date => {
            SafeText::new(&date(*n).unwrap_or_else(|| n.to_string()))
        }
        Cell::Text(text) => SafeText::new(text),
        other => SafeText::new(&raw(other)),
    }
}

/// A cell as typed: what an edit field starts with.
fn raw(cell: &Cell) -> String {
    match cell {
        Cell::Empty => String::new(),
        Cell::Bool(true) => "TRUE".to_owned(),
        Cell::Bool(false) => "FALSE".to_owned(),
        Cell::Number(n) => n.to_string(),
        Cell::Text(text) => text.clone(),
    }
}

/// Days counted from 1899-12-30, as Sheets stores dates, with any fraction as the time of day.
fn date(serial: f64) -> Option<String> {
    let epoch = time::Date::from_calendar_date(1899, time::Month::December, 30).ok()?;
    let days = serial.floor();
    let day = epoch.checked_add(time::Duration::days(days as i64))?;
    let date = format!(
        "{}-{:02}-{:02}",
        day.year(),
        u8::from(day.month()),
        day.day()
    );
    let minutes = ((serial - days) * 24.0 * 60.0).round() as u32;
    Some(match minutes {
        0 | 1440 => date,
        m => format!("{date} {:02}:{:02}", m / 60, m % 60),
    })
}

impl Input {
    pub fn with(text: &str) -> Self {
        Input {
            text: text.to_owned(),
            cursor: text.chars().count(),
            text_only: false,
        }
    }

    /// Starts from `cell` as typed. Text that would otherwise read as a number, boolean, or
    /// formula starts in text mode, so saving it unchanged keeps it text.
    fn prefilled(cell: &Cell) -> Self {
        let mut input = Input::with(&raw(cell));
        input.text_only = matches!(cell, Cell::Text(_))
            && !matches!(input.typed(), Ok(Typed::Value(Cell::Text(_))));
        input
    }

    /// Blank clears the cell. A leading `=` is a formula, unless `text_only`.
    pub fn typed(&self) -> Result<Typed, ParseError> {
        let text = self.text.as_str();
        let trimmed = text.trim();
        if self.text_only && !text.is_empty() {
            return Ok(Typed::Value(Cell::Text(text.to_owned())));
        }
        if trimmed.is_empty() {
            return Ok(Typed::Value(Cell::Empty));
        }
        if trimmed.starts_with('=') {
            return Formula::parse(trimmed).map(Typed::Formula);
        }
        let value = match trimmed.parse::<f64>() {
            Ok(n) if n.is_finite() => Cell::Number(n),
            _ if trimmed.eq_ignore_ascii_case("true") => Cell::Bool(true),
            _ if trimmed.eq_ignore_ascii_case("false") => Cell::Bool(false),
            _ => Cell::Text(text.to_owned()),
        };
        Ok(Typed::Value(value))
    }

    fn insert(&mut self, text: &str) {
        let at = self.byte(self.cursor);
        self.text.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    fn key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let len = self.text.chars().count();
        match key.code {
            KeyCode::Char('u') if ctrl => *self = Input::default(),
            KeyCode::Char(c) if !ctrl => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                let at = self.byte(self.cursor);
                self.text.remove(at);
            }
            KeyCode::Delete if self.cursor < len => {
                let at = self.byte(self.cursor);
                self.text.remove(at);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(len),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = len,
            _ => {}
        }
    }

    fn byte(&self, chars: usize) -> usize {
        self.text
            .char_indices()
            .nth(chars)
            .map_or(self.text.len(), |(i, _)| i)
    }
}
