//! An in-memory spreadsheet with Google's observable semantics, for tests and `peek open demo`.
//! Reads trim trailing empty cells and rows, ranges past the grid are errors, and an unknown id
//! is not shared. Every request is recorded so tests can assert what peek asked for.

use super::{Meta, TabMeta, Values};
use crate::auth::ServiceAccountEmail;
use crate::engine::error::{Error, Hint};
#[cfg(test)]
use crate::engine::model::CellRef;
use crate::engine::model::{
    Block, Cell, Col, GridSize, Range, SpreadsheetId, TabId, TabTitle, WriteMode,
};
use std::collections::HashMap;
use std::sync::Mutex;

pub struct Book {
    email: ServiceAccountEmail,
    sheets: Mutex<HashMap<SpreadsheetId, Vec<MemTab>>>,
    calls: Mutex<Vec<String>>,
    reads: Mutex<Vec<Range>>,
}

struct MemTab {
    meta: TabMeta,
    cells: HashMap<(u32, u32), Cell>,
    date_columns: Vec<u32>,
}

impl Book {
    pub fn new() -> Self {
        Book {
            email: ServiceAccountEmail::parse("peek-bot@acme.iam.gserviceaccount.com")
                .expect("a literal service-account address"),
            sheets: Mutex::default(),
            calls: Mutex::default(),
            reads: Mutex::default(),
        }
    }

    /// Adds a tab holding `rows` from A1, with a grid of at least Google's default 1000x26.
    pub fn with_tab(self, id: &SpreadsheetId, title: &str, rows: Vec<Vec<Cell>>) -> Self {
        let width = rows.iter().map(Vec::len).max().unwrap_or(0) as u32;
        let grid = GridSize {
            rows: (rows.len() as u32).max(1000),
            cols: width.max(26),
        };
        self.with_grid(id, title, rows, grid)
    }

    pub fn with_grid(
        self,
        id: &SpreadsheetId,
        title: &str,
        rows: Vec<Vec<Cell>>,
        grid: GridSize,
    ) -> Self {
        let mut cells = HashMap::new();
        for (r, row) in (0..).zip(rows) {
            for (c, cell) in (0..).zip(row) {
                if !cell.is_empty() {
                    cells.insert((r, c), cell);
                }
            }
        }
        let mut sheets = self.sheets.lock().expect("book lock");
        let tabs = sheets.entry(id.clone()).or_default();
        let index = tabs.len() as u32;
        let meta = TabMeta {
            id: TabId(index as i32),
            title: TabTitle::new(title),
            index,
            grid,
        };
        tabs.push(MemTab {
            meta,
            cells,
            date_columns: Vec::new(),
        });
        drop(sheets);
        self
    }

    /// Gives every cell in `cols` a date number format, as typing a date in the UI does.
    pub fn with_date_columns(self, id: &SpreadsheetId, tab: &str, cols: &[u32]) -> Self {
        let mut sheets = self.sheets.lock().expect("book lock");
        find(&mut sheets, id, tab)
            .expect("test tab exists")
            .date_columns = cols.to_vec();
        drop(sheets);
        self
    }

    #[cfg(test)]
    /// A browser edit landing between two peek calls.
    pub fn set(&self, id: &SpreadsheetId, tab: &str, at: CellRef, value: Cell) {
        let mut sheets = self.sheets.lock().expect("book lock");
        let tab = find(&mut sheets, id, tab).expect("test tab exists");
        tab.write(at.row.0, at.col.0, value);
    }

    #[cfg(test)]
    pub fn cell(&self, id: &SpreadsheetId, tab: &str, at: CellRef) -> Cell {
        let mut sheets = self.sheets.lock().expect("book lock");
        let tab = find(&mut sheets, id, tab).expect("test tab exists");
        tab.cells
            .get(&(at.row.0, at.col.0))
            .cloned()
            .unwrap_or(Cell::Empty)
    }

    #[cfg(test)]
    pub fn rename(&self, id: &SpreadsheetId, from: &str, to: &str) {
        let mut sheets = self.sheets.lock().expect("book lock");
        find(&mut sheets, id, from)
            .expect("test tab exists")
            .meta
            .title = TabTitle::new(to);
    }

    #[cfg(test)]
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls lock").clone()
    }

    #[cfg(test)]
    /// Every range whose cells a request asked Google to send, by `get` or `extent`.
    pub fn value_reads(&self) -> Vec<Range> {
        self.reads.lock().expect("reads lock").clone()
    }

    pub fn email(&self) -> &ServiceAccountEmail {
        &self.email
    }

    pub fn meta(&self, id: &SpreadsheetId) -> Result<Meta, Error> {
        self.record("meta".to_owned());
        let sheets = self.sheets.lock().expect("book lock");
        let tabs = sheets.get(id).ok_or_else(|| self.not_shared())?;
        Ok(Meta {
            title: "Memory book".to_owned(),
            tabs: tabs.iter().map(|t| t.meta.clone()).collect(),
        })
    }

    pub fn get(&self, id: &SpreadsheetId, ranges: &[Range]) -> Result<Vec<Values>, Error> {
        let a1: Vec<String> = ranges.iter().map(Range::to_string).collect();
        self.record(format!("get {}", a1.join(", ")));
        self.read(ranges);
        let mut sheets = self.sheets.lock().expect("book lock");
        ranges
            .iter()
            .map(|range| {
                let tab = self.tab_for(&mut sheets, id, range)?;
                let (from, to) = (range.rect.top_left(), range.rect.bottom_right());
                let mut rows: Values = (from.row.0..=to.row.0)
                    .map(|r| {
                        let mut row: Vec<Cell> = (from.col.0..=to.col.0)
                            .map(|c| tab.cells.get(&(r, c)).cloned().unwrap_or(Cell::Empty))
                            .collect();
                        while row.last().is_some_and(Cell::is_empty) {
                            row.pop();
                        }
                        row
                    })
                    .collect();
                while rows.last().is_some_and(Vec::is_empty) {
                    rows.pop();
                }
                Ok(rows)
            })
            .collect()
    }

    pub fn date_columns(
        &self,
        id: &SpreadsheetId,
        ranges: &[Range],
    ) -> Result<Vec<Vec<Col>>, Error> {
        let a1: Vec<String> = ranges.iter().map(Range::to_string).collect();
        self.record(format!("formats {}", a1.join(", ")));
        let mut sheets = self.sheets.lock().expect("book lock");
        ranges
            .iter()
            .map(|range| {
                let tab = self.tab_for(&mut sheets, id, range)?;
                let (from, to) = (range.rect.top_left(), range.rect.bottom_right());
                Ok(tab
                    .date_columns
                    .iter()
                    .filter(|&&c| (from.col.0..=to.col.0).contains(&c))
                    .map(|&c| Col(c))
                    .collect())
            })
            .collect()
    }

    pub fn extent(&self, id: &SpreadsheetId, ranges: &[Range]) -> Result<u32, Error> {
        let a1: Vec<String> = ranges.iter().map(Range::to_string).collect();
        self.record(format!("extent {}", a1.join(", ")));
        self.read(ranges);
        let mut sheets = self.sheets.lock().expect("book lock");
        let mut last = 0;
        for range in ranges {
            let tab = self.tab_for(&mut sheets, id, range)?;
            let (from, to) = (range.rect.top_left(), range.rect.bottom_right());
            let filled = tab
                .cells
                .keys()
                .filter(|&&(r, c)| {
                    (from.row.0..=to.row.0).contains(&r) && (from.col.0..=to.col.0).contains(&c)
                })
                .map(|&(r, _)| r - from.row.0 + 1);
            last = filled.fold(last, u32::max);
        }
        Ok(last)
    }

    /// Stores what was sent as is. A formula is kept as its text, which is what a
    /// formula-rendered read of the cell returns.
    pub fn put(
        &self,
        id: &SpreadsheetId,
        range: &Range,
        block: &Block,
        mode: WriteMode,
    ) -> Result<u32, Error> {
        self.record(match mode {
            WriteMode::Raw => format!("put {range}"),
            WriteMode::UserEntered => format!("put user-entered {range}"),
        });
        let mut sheets = self.sheets.lock().expect("book lock");
        let tab = self.tab_for(&mut sheets, id, range)?;
        let at = range.rect.top_left();
        for (r, row) in (at.row.0..).zip(block.rows()) {
            for (c, cell) in (at.col.0..).zip(row) {
                tab.write(r, c, cell.clone());
            }
        }
        Ok(block.cell_count() as u32)
    }

    fn tab_for<'a>(
        &self,
        sheets: &'a mut HashMap<SpreadsheetId, Vec<MemTab>>,
        id: &SpreadsheetId,
        range: &Range,
    ) -> Result<&'a mut MemTab, Error> {
        let tabs = sheets.get_mut(id).ok_or_else(|| self.not_shared())?;
        let Some(i) = tabs.iter().position(|t| t.meta.title == range.tab) else {
            let hint = Hint::new(
                range.tab.as_str(),
                tabs.iter().map(|t| t.meta.title.as_str()),
            );
            return Err(Error::TabNotFound {
                tab: range.tab.clone(),
                hint,
            });
        };
        let tab = &mut tabs[i];
        if !tab.meta.grid.contains(&range.rect) {
            return Err(Error::OutsideGrid {
                range: range.to_string(),
                grid: tab.meta.grid,
            });
        }
        Ok(tab)
    }

    fn not_shared(&self) -> Error {
        Error::NotShared {
            email: self.email.clone(),
        }
    }

    fn read(&self, ranges: &[Range]) {
        self.reads
            .lock()
            .expect("reads lock")
            .extend_from_slice(ranges);
    }

    fn record(&self, call: String) {
        self.calls.lock().expect("calls lock").push(call);
    }
}

impl MemTab {
    fn write(&mut self, row: u32, col: u32, value: Cell) {
        if value.is_empty() {
            self.cells.remove(&(row, col));
        } else {
            self.cells.insert((row, col), value);
        }
    }
}

fn find<'a>(
    sheets: &'a mut HashMap<SpreadsheetId, Vec<MemTab>>,
    id: &SpreadsheetId,
    title: &str,
) -> Option<&'a mut MemTab> {
    sheets
        .get_mut(id)?
        .iter_mut()
        .find(|t| t.meta.title.as_str() == title)
}
