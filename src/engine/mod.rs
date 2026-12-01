//! The one way to read a sheet. The TUI and the MCP server each hold a `Peek<P>` and call
//! these methods. Neither touches `backend`, `gate`, or `query`, which are private modules.
//!
//! Every method runs one spine: resolve the ref against a fresh read of `config.toml`, do the
//! backend I/O, then hand what came back to pure functions.

mod a1;
mod backend;
mod cache;
mod change;
mod digest;
mod error;
mod gate;
pub mod model;
mod principal;
mod query;
#[cfg(test)]
mod tests;

#[cfg_attr(
    not(test),
    expect(unused_imports, reason = "the TUI's confirm modal renders these next")
)]
pub use change::CellDiff;
pub use change::{Edit, Proposal};
pub use error::Error;
pub use gate::BlockReason;
#[cfg_attr(
    not(test),
    expect(unused_imports, reason = "the TUI and MCP surfaces import these next")
)]
pub use principal::{Agent, Human, Principal};
#[cfg_attr(
    not(test),
    expect(unused_imports, reason = "the TUI and MCP surfaces import these next")
)]
pub use query::{Cursor, Filter, FilterValue, Limit, OpName, Query, QueryResult, Scalar, Shape};

use crate::audit::{self, Event, Who};
use crate::auth::ServiceAccountEmail;
use crate::auth::{ServiceAccountKey, TokenSource};
use crate::config::{Config, Grant, Home, SheetEntry};
use backend::{Render, Sheets, TabMeta, Values};
use cache::SnapshotCache;
use change::Check;
use error::Hint;
use gate::ColumnGate;
use model::{
    Alias, Block, Cell, CellRef, Col, ColumnKind, ColumnName, GridSize, Range, Rect, Row, RowCount,
    SpreadsheetId, SpreadsheetRef, TabId, TabTitle, WriteMode,
};
use principal::PrincipalKind;
use query::{Plan, TabSnapshot};
use std::sync::Arc;

/// Data rows `describe` reads per tab. Past this, a tab's count is `AtLeast`.
const SCAN_ROWS: u32 = 5_000;
/// Data rows whose number formats decide whether a numeric column holds dates.
const FORMAT_ROWS: u32 = 5;

pub struct Peek<P: Principal> {
    home: Home,
    sheets: Sheets,
    snapshots: SnapshotCache,
    _principal: P,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub alias: Alias,
    pub id: SpreadsheetId,
    pub agent: Grant,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Workbook {
    pub id: SpreadsheetId,
    pub title: String,
    pub tabs: Vec<TabSummary>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TabSummary {
    pub id: TabId,
    pub title: TabTitle,
    pub index: u32,
    pub grid: GridSize,
    pub data_rows: RowCount,
    pub columns: Vec<ColumnInfo>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnInfo {
    pub name: ColumnName,
    pub col: Col,
    pub access: ColumnAccess,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnAccess {
    Open(ColumnKind),
    /// An agent asked: it sees the name and nothing else.
    Blocked(BlockReason),
    /// A human asked: the column is readable here, and agents would see only its name.
    AgentsBlocked {
        kind: ColumnKind,
        reason: BlockReason,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ApplyOutcome {
    Applied {
        cells: u32,
    },
    /// The target already held the proposal's `after`, so nothing was written.
    AlreadyApplied,
    /// The target changed after the proposal, so nothing was written. `current` is what is
    /// there now, to propose against.
    Stale {
        current: Block,
    },
}

/// What this principal may do with one resolved spreadsheet. An agent's access carries its
/// registry entry, because agents reach only registered sheets. A human may also open sheets
/// that were never registered.
enum Access {
    Agent(SheetEntry),
    Human(Option<SheetEntry>),
}

impl Access {
    /// The gate this principal's queries pass through.
    fn gate(&self, header: &[Cell], sample: &[Vec<Cell>]) -> ColumnGate {
        match self {
            Access::Agent(_) => self.agent_view(header, sample),
            Access::Human(_) => ColumnGate::for_human(header),
        }
    }

    /// The columns as an agent would see them, whoever is asking.
    fn agent_view(&self, header: &[Cell], sample: &[Vec<Cell>]) -> ColumnGate {
        let entry = match self {
            Access::Agent(entry) => Some(entry),
            Access::Human(entry) => entry.as_ref(),
        };
        ColumnGate::for_agent(header, sample, entry)
    }
}

impl<P: Principal> Peek<P> {
    /// Google Sheets as `key`, with tokens no wider than this principal's ceiling.
    pub fn connect(home: Home, key: ServiceAccountKey, principal: P) -> Result<Self, Error> {
        Ok(Peek {
            home,
            sheets: Sheets::google(TokenSource::new(key, P::CEILING)?)?,
            snapshots: SnapshotCache::default(),
            _principal: principal,
        })
    }

    #[cfg(test)]
    fn with_memory(home: Home, book: std::sync::Arc<backend::memory::Book>, principal: P) -> Self {
        Peek {
            home,
            sheets: Sheets::memory(book, P::CEILING),
            snapshots: SnapshotCache::default(),
            _principal: principal,
        }
    }

    pub fn service_account(&self) -> &ServiceAccountEmail {
        self.sheets.service_account()
    }

    /// Registered spreadsheets this principal may see. Agents see only `agent = "read"`.
    pub fn list(&self) -> Result<Vec<Listed>, Error> {
        let config = Config::load(&self.home)?;
        let listed = config.sheets().iter().filter(|s| visible::<P>(s));
        Ok(listed
            .map(|s| Listed {
                alias: s.alias.clone(),
                id: s.id.clone(),
                agent: s.agent,
            })
            .collect())
    }

    /// Every tab's grid, data row count, and typed headers. Three requests however many tabs
    /// there are: the metadata, then together one batch read of each tab's first `SCAN_ROWS`
    /// data rows and one read of the number formats under each header.
    pub async fn describe(&self, sheet: &SpreadsheetRef) -> Result<Workbook, Error> {
        let (id, access) = self.resolve(sheet)?;
        let meta = self.sheets.meta(&id).await?;
        let windows: Vec<Option<Range>> = meta
            .tabs
            .iter()
            .map(|t| top_rows(t, SCAN_ROWS + 1))
            .collect();
        let formats: Vec<Option<Range>> = meta.tabs.iter().map(first_data_rows).collect();
        let ranges: Vec<Range> = windows.iter().flatten().cloned().collect();
        let format_ranges: Vec<Range> = formats.iter().flatten().cloned().collect();
        let (values, dates) = tokio::try_join!(
            self.sheets.get(&id, &ranges, Render::Values),
            self.sheets.date_columns(&id, &format_ranges),
        )?;
        let (mut values, mut dates) = (values.into_iter(), dates.into_iter());
        let tabs = meta
            .tabs
            .into_iter()
            .zip(windows)
            .zip(formats)
            .map(|((tab, window), format)| {
                let rows = window
                    .as_ref()
                    .and_then(|_| values.next())
                    .unwrap_or_default();
                let dates = format.and_then(|_| dates.next()).unwrap_or_default();
                let height = window.map_or(0, |w| w.rect.height());
                summarize(tab, &rows, height, &dates, &access)
            })
            .collect::<Vec<_>>();
        if P::KIND == PrincipalKind::Agent {
            let sheet = id.to_string();
            let tabs = tabs.len();
            audit::record(
                &self.home.audit_path(),
                Who::Agent,
                Event::Describe {
                    sheet: &sheet,
                    tabs,
                },
            )?;
        }
        Ok(Workbook {
            id,
            title: meta.title,
            tabs,
        })
    }

    /// Rows or counts from one tab. Columns pass through the contact-column gate, and only the
    /// columns the query touches are loaded. For agents, blocked column values are read in
    /// exactly one request: the header plus a sniff sample of the first 200 data rows. Every
    /// query ranges over the tab's full data extent, so grouped and bare counts agree. The
    /// loaded snapshot is reused for 30 seconds by any query touching the same columns.
    pub async fn query(&self, sheet: &SpreadsheetRef, query: Query) -> Result<QueryResult, Error> {
        let (id, access) = self.resolve(sheet)?;
        let tab = find_tab(self.sheets.meta(&id).await?.tabs, &query.tab)?;
        let head = match top_rows(&tab, gate::SNIFF_CELLS as u32 + 1) {
            Some(window) => self
                .sheets
                .get(&id, &[window], Render::Values)
                .await?
                .pop()
                .unwrap_or_default(),
            None => Values::new(),
        };
        let (header, sample) = split_header(&head);
        let plan = Plan::resolve(query.filters, query.shape, &access.gate(header, sample))?;
        let snapshot = match self.snapshots.get(&id, tab.id, plan.columns()) {
            Some(snapshot) => snapshot,
            None => {
                let snapshot = Arc::new(self.load(&id, &tab, &plan, sample.len()).await?);
                self.snapshots
                    .put(&id, tab.id, plan.columns(), snapshot.clone());
                snapshot
            }
        };
        let result = query::run(&snapshot, &plan)?;
        if P::KIND == PrincipalKind::Agent {
            let (rows, returned) = match &result {
                QueryResult::Rows(page) => (page.matched, page.rows.len() as u32),
                QueryResult::Count(counts) => (counts.total, 0),
            };
            let sheet = id.to_string();
            let event = Event::Query {
                sheet: &sheet,
                tab: tab.title.as_str(),
                columns: plan.columns().iter().map(|c| c.name().as_str()).collect(),
                rows,
                returned,
            };
            audit::record(&self.home.audit_path(), Who::Agent, event)?;
        }
        Ok(result)
    }

    /// The plan's columns from row 2 down, over the tab's full data extent. `sampled` data rows
    /// were already read with the header.
    async fn load(
        &self,
        id: &SpreadsheetId,
        tab: &TabMeta,
        plan: &Plan,
        sampled: usize,
    ) -> Result<TabSnapshot, Error> {
        let ranges: Option<Vec<Range>> = plan
            .columns()
            .iter()
            .map(|c| column_below_header(tab, c.col()))
            .collect();
        let loaded = match ranges {
            Some(ranges) if !ranges.is_empty() => {
                self.sheets.get(id, &ranges, Render::Values).await?
            }
            _ => vec![Values::new(); plan.columns().len()],
        };
        let columns: Vec<_> = plan
            .columns()
            .iter()
            .cloned()
            .zip(loaded.into_iter().map(first_cells))
            .collect();
        let seen = columns
            .iter()
            .map(|(_, cells)| filled_len(cells))
            .chain([sampled])
            .max()
            .unwrap_or(0) as u32;
        let rows = self.data_rows(id, tab, seen).await?;
        Ok(TabSnapshot::new(rows, columns))
    }

    /// Data rows below the header, through the last row any column fills, as `describe` counts
    /// them. The first `seen` are known to be data, so only the rows below them are probed.
    async fn data_rows(&self, id: &SpreadsheetId, tab: &TabMeta, seen: u32) -> Result<u32, Error> {
        let below = Rect::new(
            CellRef {
                row: Row(1 + seen),
                col: Col(0),
            },
            tab.grid.rows.saturating_sub(1 + seen),
            tab.grid.cols,
        );
        let Some(rect) = below else {
            return Ok(seen);
        };
        let range = Range {
            tab: tab.title.clone(),
            rect,
        };
        Ok(seen + self.sheets.extent(id, &range).await?)
    }

    fn resolve(&self, sheet: &SpreadsheetRef) -> Result<(SpreadsheetId, Access), Error> {
        let config = Config::load(&self.home)?;
        let visible: Vec<&SheetEntry> =
            config.sheets().iter().filter(|s| visible::<P>(s)).collect();
        let id = match sheet {
            SpreadsheetRef::Id(id) => id.clone(),
            SpreadsheetRef::Alias(alias) => match visible.iter().find(|s| &s.alias == alias) {
                Some(entry) => entry.id.clone(),
                None => {
                    let hint = Hint::new(alias.as_str(), visible.iter().map(|s| s.alias.as_str()));
                    return Err(Error::UnknownAlias {
                        alias: alias.clone(),
                        hint,
                    });
                }
            },
        };
        match P::KIND {
            PrincipalKind::Human => {
                let entry = config.by_id(&id).cloned();
                Ok((id, Access::Human(entry)))
            }
            PrincipalKind::Agent => {
                let entry = visible
                    .into_iter()
                    .find(|s| s.id == id)
                    .ok_or(Error::Unavailable)?;
                Ok((id, Access::Agent(entry.clone())))
            }
        }
    }
}

impl Peek<Human> {
    /// Reads the target and returns the exact before and after of every cell. Writes nothing.
    pub async fn propose(&self, sheet: &SpreadsheetRef, edit: Edit) -> Result<Proposal, Error> {
        let (id, _) = self.resolve(sheet)?;
        let tab = find_tab(self.sheets.meta(&id).await?.tabs, edit.tab())?;
        let (at, after, mode) = match edit {
            Edit::Update { at, values, .. } => (at, values, WriteMode::Raw),
            Edit::Formula { at, formula, .. } => (at, formula.into_block(), WriteMode::UserEntered),
            // A positional write below the data, so a retry finds its own rows already there
            // instead of appending them twice. Past the grid it is refused rather than grown
            // with `appendDimension`, which a retry would repeat.
            Edit::Append { rows, .. } => {
                let filled = match top_rows(&tab, tab.grid.rows) {
                    Some(all) => self.sheets.extent(&id, &all).await?,
                    None => 0,
                };
                let at = CellRef {
                    row: Row(filled),
                    col: Col(0),
                };
                (at, rows, WriteMode::Raw)
            }
        };
        let target = Rect::new(at, after.height(), after.width())
            .filter(|rect| tab.grid.contains(rect))
            .map(|rect| Range {
                tab: tab.title.clone(),
                rect,
            })
            .ok_or_else(|| Error::OutsideGrid {
                range: format!(
                    "{}x{} cells at {at} on \"{}\"",
                    after.height(),
                    after.width(),
                    tab.title
                ),
                grid: tab.grid,
            })?;
        let current = self
            .sheets
            .get(&id, std::slice::from_ref(&target), Render::Formulas)
            .await?
            .pop()
            .unwrap_or_default();
        Ok(Proposal::new(id, tab.id, target, &current, after, mode))
    }

    /// Writes only while the target still holds the proposal's `before`. Safe to repeat: a
    /// second call finds `after` in place and writes nothing. Sheets has no conditional write,
    /// so an edit landing between this re-read and the write is still overwritten.
    pub async fn apply(&self, proposal: &Proposal) -> Result<ApplyOutcome, Error> {
        let id = proposal.spreadsheet();
        let tabs = self.sheets.meta(id).await?.tabs;
        let wanted = &proposal.target().tab;
        let hint = Hint::new(wanted.as_str(), tabs.iter().map(|t| t.title.as_str()));
        // By id, not title, so a tab renamed since the proposal still gets the write.
        let tab = tabs
            .into_iter()
            .find(|t| t.id == proposal.tab_id())
            .ok_or_else(|| Error::TabNotFound {
                tab: wanted.clone(),
                hint,
            })?;
        let target = Range {
            tab: tab.title,
            rect: proposal.target().rect,
        };
        let rows = self
            .sheets
            .get(id, std::slice::from_ref(&target), Render::Formulas)
            .await?
            .pop()
            .unwrap_or_default();
        let current = Block::padded(&rows, &target.rect);
        let outcome = match proposal.check(&current) {
            Check::AlreadyApplied => ApplyOutcome::AlreadyApplied,
            Check::Stale => ApplyOutcome::Stale { current },
            Check::Write => {
                let (sheet, range, change) = (
                    id.to_string(),
                    target.to_string(),
                    proposal.id().to_string(),
                );
                let event = Event::Write {
                    sheet: &sheet,
                    range: &range,
                    change: &change,
                    cells: proposal.after().cell_count(),
                    formula: proposal.mode() == WriteMode::UserEntered,
                };
                audit::record(&self.home.audit_path(), Who::Human, event)?;
                let cells = self
                    .sheets
                    .put(id, &target, proposal.after(), proposal.mode())
                    .await?;
                ApplyOutcome::Applied { cells }
            }
        };
        // Stale means the tab changed too, so every outcome drops what was cached for it.
        self.snapshots.drop_tab(id, tab.id);
        Ok(outcome)
    }
}

fn visible<P: Principal>(sheet: &SheetEntry) -> bool {
    P::KIND == PrincipalKind::Human || sheet.agent == Grant::Read
}

fn find_tab(tabs: Vec<TabMeta>, title: &TabTitle) -> Result<TabMeta, Error> {
    let wanted = title.as_str().to_lowercase();
    let hint = Hint::new(title.as_str(), tabs.iter().map(|t| t.title.as_str()));
    tabs.into_iter()
        .find(|t| t.title.as_str().to_lowercase() == wanted)
        .ok_or_else(|| Error::TabNotFound {
            tab: title.clone(),
            hint,
        })
}

/// The first `n` rows across the full width, clipped to the grid. `None` for an empty grid.
fn top_rows(tab: &TabMeta, n: u32) -> Option<Range> {
    let rect = Rect::new(
        CellRef {
            row: Row(0),
            col: Col(0),
        },
        n.min(tab.grid.rows),
        tab.grid.cols,
    )?;
    Some(Range {
        tab: tab.title.clone(),
        rect,
    })
}

/// The first `FORMAT_ROWS` rows below the header across the full width. `None` when the grid
/// has no data rows.
fn first_data_rows(tab: &TabMeta) -> Option<Range> {
    let rect = Rect::new(
        CellRef {
            row: Row(1),
            col: Col(0),
        },
        FORMAT_ROWS.min(tab.grid.rows.saturating_sub(1)),
        tab.grid.cols,
    )?;
    Some(Range {
        tab: tab.title.clone(),
        rect,
    })
}

/// One column from row 2 to the bottom of the grid.
fn column_below_header(tab: &TabMeta, col: Col) -> Option<Range> {
    let rect = Rect::new(
        CellRef { row: Row(1), col },
        tab.grid.rows.saturating_sub(1),
        1,
    )?;
    Some(Range {
        tab: tab.title.clone(),
        rect,
    })
}

/// Row 1, and the data rows below it.
fn split_header(rows: &[Vec<Cell>]) -> (&[Cell], &[Vec<Cell>]) {
    rows.split_first()
        .map_or((&[], &[]), |(header, data)| (header.as_slice(), data))
}

fn filled_len(cells: &[Cell]) -> usize {
    cells
        .iter()
        .rposition(|c| !c.is_empty())
        .map_or(0, |i| i + 1)
}

fn first_cells(column: Values) -> Vec<Cell> {
    column
        .into_iter()
        .map(|row| row.into_iter().next().unwrap_or(Cell::Empty))
        .collect()
}

fn summarize(
    tab: TabMeta,
    rows: &[Vec<Cell>],
    window_rows: u32,
    dates: &[Col],
    access: &Access,
) -> TabSummary {
    let (header, data) = split_header(rows);
    let kind = |col: Col| match ColumnKind::of(data.iter().filter_map(|r| r.get(col.0 as usize))) {
        ColumnKind::Number if dates.contains(&col) => ColumnKind::Date,
        kind => kind,
    };
    let columns = access
        .agent_view(header, data)
        .columns()
        .iter()
        .map(|c| ColumnInfo {
            name: c.name.clone(),
            col: c.col,
            access: match (c.blocked, access) {
                (None, _) => ColumnAccess::Open(kind(c.col)),
                (Some(reason), Access::Agent(_)) => ColumnAccess::Blocked(reason),
                (Some(reason), Access::Human(_)) => ColumnAccess::AgentsBlocked {
                    kind: kind(c.col),
                    reason,
                },
            },
        })
        .collect();
    let counted = data.len() as u32;
    let filled_window = rows.len() as u32 == window_rows && tab.grid.rows > window_rows;
    let data_rows = if filled_window {
        RowCount::AtLeast(counted)
    } else {
        RowCount::Exact(counted)
    };
    TabSummary {
        id: tab.id,
        title: tab.title,
        index: tab.index,
        grid: tab.grid,
        data_rows,
        columns,
    }
}
