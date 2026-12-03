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

pub use change::{Edit, Proposal};
pub use error::Error;
pub use gate::BlockReason;
pub use principal::{Agent, Human, Principal};
pub use query::{
    Counts, Cursor, Filter, FilterValue, Limit, OpName, Query, QueryResult, RowValues, RowsPage,
    Scalar, Shape,
};

#[cfg(any(test, feature = "demo"))]
pub(crate) use backend::memory::Book;

use crate::audit::{self, Event, Who};
use crate::auth::ServiceAccountEmail;
use crate::auth::{ServiceAccountKey, TokenSource};
use crate::config::{Config, Grant, Home, SheetEntry};
use backend::{Render, Sheets, TabMeta, Values};
use cache::{Cache, Layout, SheetKey, SnapshotKey, Tab};
use change::Check;
use error::Hint;
use gate::ColumnGate;
use model::{
    Alias, Block, Cell, CellRef, Col, ColumnKind, ColumnName, Columns, GridSize, Range, Rect, Row,
    RowCount, SpreadsheetId, SpreadsheetRef, TabId, TabTitle, WriteMode,
};
use principal::PrincipalKind;
use query::{Plan, TabSnapshot};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Data rows `describe` reads per tab. Past this, a tab's count is `AtLeast`.
const SCAN_ROWS: u32 = 5_000;
/// Data rows whose number formats decide whether a numeric column holds dates.
const FORMAT_ROWS: u32 = 5;

pub struct Peek<P: Principal> {
    home: Home,
    sheets: Sheets,
    cache: Cache,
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
    /// Unique in the tab: a repeated header is named with its column letter, as `type (K)`.
    pub name: ColumnName,
    /// The header cell as written, shared by every repeat.
    pub header: ColumnName,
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
    /// What this principal's reads of `id` are cached under.
    fn key(&self, id: &SpreadsheetId) -> SheetKey {
        let entry = match self {
            Access::Agent(entry) => Some(entry),
            Access::Human(entry) => entry.as_ref(),
        };
        SheetKey::new(id, entry)
    }
}

/// One tab's first `SCAN_ROWS` data rows, as far as this principal may read them, the gate
/// agents see the tab through, and the columns formatted as dates.
struct Scan {
    tab: TabMeta,
    gate: ColumnGate,
    columns: Columns,
    dates: Vec<Col>,
}

impl<P: Principal> Peek<P> {
    /// Google Sheets as `key`, with tokens no wider than this principal's ceiling.
    pub fn connect(home: Home, key: ServiceAccountKey, principal: P) -> Result<Self, Error> {
        Ok(Peek {
            home,
            sheets: Sheets::google(TokenSource::new(key, P::CEILING)?)?,
            cache: Cache::default(),
            _principal: principal,
        })
    }

    #[cfg(any(test, feature = "demo"))]
    pub(crate) fn with_memory(
        home: Home,
        book: std::sync::Arc<backend::memory::Book>,
        principal: P,
    ) -> Self {
        Peek {
            home,
            sheets: Sheets::memory(book, P::CEILING),
            cache: Cache::default(),
            _principal: principal,
        }
    }

    /// Against a mock Google at `base`, with a seeded token.
    #[cfg(test)]
    fn with_google_at(home: Home, base: &str, principal: P) -> Self {
        let tokens = TokenSource::seeded(crate::auth::tests::test_key(), P::CEILING, "test-token");
        Peek {
            home,
            sheets: Sheets::google_at(base, tokens),
            cache: Cache::default(),
            _principal: principal,
        }
    }

    pub fn service_account(&self) -> &ServiceAccountEmail {
        self.sheets.service_account()
    }

    #[cfg(test)]
    fn sent(&self) -> Vec<backend::Sent> {
        self.sheets.sent()
    }

    /// Registered spreadsheets this principal may see. Agents see those at `read` or `propose`.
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

    /// Every tab's grid, data row count, and typed headers, with the number formats under each
    /// header read alongside. Each step is one request however many tabs there are, and the
    /// workbook is reused for 30 seconds under the same config rules, its row counts by
    /// queries too.
    pub async fn describe(&self, sheet: &SpreadsheetRef) -> Result<Workbook, Error> {
        let (id, access) = self.resolve(sheet)?;
        let key = access.key(&id);
        let book = match self.cache.workbooks.get(&key) {
            Some(book) => book,
            None => {
                let book = self.read_workbook(&key, &access).await?;
                for tab in &book.tabs {
                    self.cache.extents.put((key.clone(), tab.id), tab.data_rows);
                }
                self.cache.workbooks.put(key, book.clone());
                book
            }
        };
        if P::KIND == PrincipalKind::Agent {
            let sheet = id.to_string();
            let tabs = book.tabs.len();
            audit::record(
                &self.home.audit_path(),
                Who::Agent,
                Event::Describe {
                    sheet: &sheet,
                    tabs,
                },
            )?;
        }
        Ok(book)
    }

    /// An agent's tabs are scanned through its layout, so no request ever names a blocked
    /// column below its header. A human's are read whole in one request, which also yields the
    /// layout its queries use.
    async fn read_workbook(&self, key: &SheetKey, access: &Access) -> Result<Workbook, Error> {
        let id = &key.id;
        let (title, scans) = match access {
            Access::Agent(_) => {
                let layout = self.layout(key, access).await?;
                let tabs: Vec<TabMeta> = layout.tabs.iter().map(|t| t.meta.clone()).collect();
                let allowed: Vec<Vec<Range>> = layout
                    .tabs
                    .iter()
                    .map(|t| runs(&t.meta, t.gate.allowed().map(|c| c.col()), 1..1 + SCAN_ROWS))
                    .collect();
                let (columns, dates) =
                    tokio::try_join!(self.read_columns(id, &allowed), self.dates(id, &tabs))?;
                let scans = layout
                    .tabs
                    .iter()
                    .zip(columns)
                    .zip(dates)
                    .map(|((t, columns), dates)| Scan {
                        tab: t.meta.clone(),
                        gate: t.gate.clone(),
                        columns,
                        dates,
                    })
                    .collect();
                (layout.title.clone(), scans)
            }
            Access::Human(entry) => {
                let meta = self.sheets.meta(id).await?;
                let windows: Vec<Vec<Range>> = meta
                    .tabs
                    .iter()
                    .map(|t| runs(t, every(t), 0..1 + SCAN_ROWS))
                    .collect();
                let (reads, dates) =
                    tokio::try_join!(self.get_grouped(id, &windows), self.dates(id, &meta.tabs))?;
                let mut tabs = Vec::new();
                let mut scans = Vec::new();
                for ((tab, read), dates) in meta.tabs.into_iter().zip(reads).zip(dates) {
                    let rows = read.into_iter().next().unwrap_or_default();
                    let (header, data) = match rows.split_first() {
                        Some((header, data)) => (header.as_slice(), data),
                        None => (&[][..], &[][..]),
                    };
                    let columns = model::columns(Col(0), data);
                    let gate = ColumnGate::for_agent(header, entry.as_ref()).sniff(&columns);
                    tabs.push(Tab {
                        meta: tab.clone(),
                        gate: ColumnGate::for_human(header),
                    });
                    scans.push(Scan {
                        tab,
                        gate,
                        columns,
                        dates,
                    });
                }
                let layout = Layout {
                    title: meta.title.clone(),
                    tabs,
                };
                self.cache.layouts.put(key.clone(), Arc::new(layout));
                (meta.title, scans)
            }
        };
        Ok(Workbook {
            id: id.clone(),
            title,
            tabs: scans.into_iter().map(|s| summarize(s, access)).collect(),
        })
    }

    /// Per tab, the columns whose first data rows carry a date, time, or date-time format.
    async fn dates(&self, id: &SpreadsheetId, tabs: &[TabMeta]) -> Result<Vec<Vec<Col>>, Error> {
        let formats: Vec<Vec<Range>> = tabs
            .iter()
            .map(|t| runs(t, every(t), 1..1 + FORMAT_ROWS))
            .collect();
        let mut dates = self
            .sheets
            .date_columns(id, &formats.concat())
            .await?
            .into_iter();
        Ok(formats
            .iter()
            .map(|f| dates.by_ref().take(f.len()).flatten().collect())
            .collect())
    }

    /// The sheet's tabs and the gate each one's columns resolve through, reused for 30
    /// seconds under the same config rules. Reading them takes meta and row 1, and for an agent
    /// the sniff rows of the columns no header or config rule decided.
    async fn layout(&self, key: &SheetKey, access: &Access) -> Result<Arc<Layout>, Error> {
        if let Some(layout) = self.cache.layouts.get(key) {
            return Ok(layout);
        }
        let id = &key.id;
        let meta = self.sheets.meta(id).await?;
        let gates = match access {
            Access::Agent(entry) => self.agent_gates(id, &meta.tabs, entry).await?,
            Access::Human(_) => self
                .headers(id, &meta.tabs)
                .await?
                .iter()
                .map(|header| ColumnGate::for_human(header))
                .collect(),
        };
        let tabs = meta
            .tabs
            .into_iter()
            .zip(gates)
            .map(|(meta, gate)| Tab { meta, gate })
            .collect();
        let layout = Arc::new(Layout {
            title: meta.title,
            tabs,
        });
        self.cache.layouts.put(key.clone(), layout.clone());
        Ok(layout)
    }

    /// Rows or counts from one tab. Columns pass through the contact-column gate, and only the
    /// columns the query touches are loaded. An agent's gate is read so that no request names a
    /// blocked column below its header, past the sniff. Every query ranges over the tab's data
    /// extent, the last row any column this principal may read fills, so grouped and bare
    /// counts agree. The sheet's layout and the loaded snapshot are reused for 30 seconds, the
    /// snapshot by any query touching the same columns.
    pub async fn query(&self, sheet: &SpreadsheetRef, query: Query) -> Result<QueryResult, Error> {
        let (id, access) = self.resolve(sheet)?;
        let key = access.key(&id);
        let layout = self.layout(&key, &access).await?;
        let i = tab_index(layout.tabs.iter().map(|t| &t.meta.title), &query.tab)?;
        let Tab { meta: tab, gate } = &layout.tabs[i];
        let readable: Vec<Col> = match &access {
            Access::Agent(_) => gate.allowed().map(|c| c.col()).collect(),
            Access::Human(_) => every(tab).collect(),
        };
        let plan = Plan::resolve(query.filters, query.shape, gate)?;
        let loaded = SnapshotKey::new(&key, tab.id, plan.columns());
        let snapshot = match self.cache.snapshots.get(&loaded) {
            Some(snapshot) => snapshot,
            None => {
                let snapshot = Arc::new(self.load(&key, tab, &plan, &readable).await?);
                self.cache.snapshots.put(loaded, snapshot.clone());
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

    /// The plan's columns from row 2 down, and the data extent over the `readable` columns,
    /// which is known for 30 seconds once a describe or a query has found it. Otherwise the
    /// loaded columns end where they fill, so only the other readable columns are probed, below
    /// the rows already known to hold data.
    async fn load(
        &self,
        key: &SheetKey,
        tab: &TabMeta,
        plan: &Plan,
        readable: &[Col],
    ) -> Result<TabSnapshot, Error> {
        let id = &key.id;
        let planned: Vec<Col> = plan.columns().iter().map(|c| c.col()).collect();
        let wanted = runs(tab, planned.iter().copied(), 1..tab.grid.rows);
        let loaded = self.read_columns(id, &[wanted]).await?.remove(0);
        let columns: Vec<_> = plan
            .columns()
            .iter()
            .map(|c| (c.clone(), loaded.get(&c.col()).cloned().unwrap_or_default()))
            .collect();
        let seen = columns
            .iter()
            .map(|(_, cells)| cells.len())
            .max()
            .unwrap_or(0) as u32;
        let extent = (key.clone(), tab.id);
        let rows = match self.cache.extents.get(&extent) {
            Some(RowCount::Exact(rows)) => rows.max(seen),
            known => {
                let filled = match known {
                    Some(RowCount::AtLeast(rows)) => rows.max(seen),
                    _ => seen,
                };
                let others = readable.iter().copied().filter(|c| !planned.contains(c));
                let below = runs(tab, others, 1 + filled..tab.grid.rows);
                let rows = filled + self.sheets.extent(id, &below).await?;
                self.cache.extents.put(extent, RowCount::Exact(rows));
                rows
            }
        };
        Ok(TabSnapshot::new(rows, columns))
    }

    /// How agents see each tab's columns, read so that no blocked value is requested: row 1,
    /// then the sniff rows of only the columns no header pattern or config rule blocks.
    async fn agent_gates(
        &self,
        id: &SpreadsheetId,
        tabs: &[TabMeta],
        entry: &SheetEntry,
    ) -> Result<Vec<ColumnGate>, Error> {
        let unsniffed: Vec<_> = self
            .headers(id, tabs)
            .await?
            .iter()
            .map(|header| ColumnGate::for_agent(header, Some(entry)))
            .collect();
        let sniff: Vec<Vec<Range>> = tabs
            .iter()
            .zip(&unsniffed)
            .map(|(t, u)| runs(t, u.to_sniff(), 1..1 + gate::SNIFF_ROWS))
            .collect();
        let samples = self.read_columns(id, &sniff).await?;
        Ok(unsniffed
            .into_iter()
            .zip(samples)
            .map(|(u, sample)| u.sniff(&sample))
            .collect())
    }

    /// Row 1 of each tab, in one request.
    async fn headers(&self, id: &SpreadsheetId, tabs: &[TabMeta]) -> Result<Vec<Vec<Cell>>, Error> {
        let rows: Vec<Vec<Range>> = tabs.iter().map(|t| runs(t, every(t), 0..1)).collect();
        let reads = self.get_grouped(id, &rows).await?;
        Ok(reads
            .into_iter()
            .map(|read| read.into_iter().flatten().next().unwrap_or_default())
            .collect())
    }

    /// One request for every group's ranges, each group's columns merged. The ranges of a group
    /// share their rows.
    async fn read_columns(
        &self,
        id: &SpreadsheetId,
        groups: &[Vec<Range>],
    ) -> Result<Vec<Columns>, Error> {
        let reads = self.get_grouped(id, groups).await?;
        Ok(groups
            .iter()
            .zip(reads)
            .map(|(group, reads)| {
                group
                    .iter()
                    .zip(reads)
                    .flat_map(|(range, rows)| model::columns(range.rect.top_left().col, &rows))
                    .collect()
            })
            .collect())
    }

    /// One request for every group's ranges, split back into the groups.
    async fn get_grouped(
        &self,
        id: &SpreadsheetId,
        groups: &[Vec<Range>],
    ) -> Result<Vec<Vec<Values>>, Error> {
        let mut reads = self
            .sheets
            .get(id, &groups.concat(), Render::Values)
            .await?
            .into_iter();
        Ok(groups
            .iter()
            .map(|group| reads.by_ref().take(group.len()).collect())
            .collect())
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
                let all = runs(&tab, every(&tab), 0..tab.grid.rows);
                let filled = self.sheets.extent(&id, &all).await?;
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
                    "{}x{} cells at {at} on {}",
                    after.height(),
                    after.width(),
                    crate::text::quoted(tab.title.as_str())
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
        let outcome = self.compare_and_set(proposal).await;
        // Stale means the tab changed too, and a write that failed may still have landed, so
        // every outcome, an error included, drops what was cached for the sheet.
        self.cache.drop_sheet(proposal.spreadsheet());
        outcome
    }

    async fn compare_and_set(&self, proposal: &Proposal) -> Result<ApplyOutcome, Error> {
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
        Ok(outcome)
    }
}

fn visible<P: Principal>(sheet: &SheetEntry) -> bool {
    P::KIND == PrincipalKind::Human || sheet.agent >= Grant::Read
}

impl Workbook {
    /// The tab `title` names, matched as `query` matches it.
    pub fn tab(&self, title: &TabTitle) -> Result<&TabSummary, Error> {
        let i = tab_index(self.tabs.iter().map(|t| &t.title), title)?;
        Ok(&self.tabs[i])
    }
}

fn find_tab(mut tabs: Vec<TabMeta>, title: &TabTitle) -> Result<TabMeta, Error> {
    let i = tab_index(tabs.iter().map(|t| &t.title), title)?;
    Ok(tabs.swap_remove(i))
}

/// Titles compare case-insensitively. A miss suggests the closest title and lists them all.
fn tab_index<'a>(
    titles: impl Iterator<Item = &'a TabTitle> + Clone,
    title: &TabTitle,
) -> Result<usize, Error> {
    let wanted = title.as_str().to_lowercase();
    titles
        .clone()
        .position(|t| t.as_str().to_lowercase() == wanted)
        .ok_or_else(|| Error::TabNotFound {
            tab: title.clone(),
            hint: Hint::new(title.as_str(), titles.map(TabTitle::as_str)),
        })
}

fn every(tab: &TabMeta) -> impl Iterator<Item = Col> + use<> {
    (0..tab.grid.cols).map(Col)
}

/// `cols` over `rows`, as one range per run of adjacent columns, clipped to the grid. Empty
/// when nothing is left.
fn runs(
    tab: &TabMeta,
    cols: impl IntoIterator<Item = Col>,
    rows: std::ops::Range<u32>,
) -> Vec<Range> {
    let cols: BTreeSet<u32> = cols.into_iter().map(|c| c.0).collect();
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for c in cols.into_iter().filter(|&c| c < tab.grid.cols) {
        match spans.last_mut() {
            Some((first, width)) if *first + *width == c => *width += 1,
            _ => spans.push((c, 1)),
        }
    }
    let height = rows.end.min(tab.grid.rows).saturating_sub(rows.start);
    spans
        .into_iter()
        .filter_map(|(first, width)| {
            let at = CellRef {
                row: Row(rows.start),
                col: Col(first),
            };
            Some(Range {
                tab: tab.title.clone(),
                rect: Rect::new(at, height, width)?,
            })
        })
        .collect()
}

fn summarize(scan: Scan, access: &Access) -> TabSummary {
    let Scan {
        tab,
        gate,
        columns: scanned,
        dates,
    } = scan;
    let kind = |col: Col| match ColumnKind::of(scanned.get(&col).into_iter().flatten()) {
        ColumnKind::Number if dates.contains(&col) => ColumnKind::Date,
        kind => kind,
    };
    let columns = gate
        .columns()
        .iter()
        .map(|c| ColumnInfo {
            name: c.name.clone(),
            header: c.header.clone(),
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
    let counted = scanned.values().map(Vec::len).max().unwrap_or(0) as u32;
    let data_rows = if counted == SCAN_ROWS && tab.grid.rows > 1 + SCAN_ROWS {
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
