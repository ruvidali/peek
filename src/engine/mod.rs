//! The one way to read a sheet. The TUI and the MCP server each hold a `Peek<P>` and call
//! these methods. Neither touches `backend`, `gate`, `query`, or `ledger`, which are private
//! modules.
//!
//! Every method runs one spine: resolve the ref against a fresh read of `config.toml`, do the
//! backend I/O, then hand what came back to pure functions.
//!
//! Only `Peek<Human>` writes to a sheet. `Peek<Agent>` may save a proposal to the ledger, and a
//! human approves it through `Peek<Human>::approve`, which applies it with the human's token.

mod a1;
mod backend;
mod cache;
mod change;
mod digest;
mod error;
mod gate;
mod ledger;
pub mod model;
mod principal;
mod query;
#[cfg(test)]
mod tests;

pub use change::{AgentEdit, ChangeId, Edit, NamedRow, Origin, Proposal};
pub use error::Error;
pub use gate::BlockReason;
pub use ledger::Status;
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
use ledger::{Ledger, Outcome, Verdict};
use model::{
    Alias, Block, Cell, CellRef, Col, ColumnKind, ColumnName, Columns, GridSize, Range, Rect, Row,
    RowCount, SpreadsheetId, SpreadsheetRef, TabId, TabTitle, WriteMode,
};
use principal::PrincipalKind;
use query::{Plan, TabSnapshot};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// Data rows `describe` reads per tab. Past this, a tab's count is `AtLeast`.
const SCAN_ROWS: u32 = 5_000;
/// Data rows whose number formats decide whether a numeric column holds dates.
const FORMAT_ROWS: u32 = 5;
/// Cells one agent proposal may write, counting every cell of its target.
const PROPOSAL_CELLS: u32 = 500;
/// Pending agent proposals one sheet may hold, so a reviewer is never flooded.
const PENDING_PER_SHEET: usize = 50;
const NOTE_CHARS: usize = 500;
/// The MCP client's name is cut to this, since only a reviewer reads it.
const CLIENT_CHARS: usize = 64;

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

/// An agent's proposal as saved, and where it stands. Proposing a change that is already saved
/// finds it, so `status` may be past pending.
#[derive(Clone, Debug)]
pub struct Proposed {
    pub proposal: Proposal,
    pub status: Status,
    /// The name of each column the target spans that the agent may read.
    pub names: HashMap<Col, ColumnName>,
}

/// What became of an agent's proposal.
#[derive(Clone, Debug)]
pub struct Tracked {
    pub proposal: Proposal,
    pub status: Status,
    /// With `Stale` only: the target's cells now, in the columns the agent may read.
    pub current: Option<Vec<CurrentCell>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CurrentCell {
    pub at: CellRef,
    pub column: ColumnName,
    pub value: Cell,
}

/// An agent's proposal that waits for a human.
#[derive(Clone, Debug)]
pub struct Review {
    pub proposal: Proposal,
    /// The sheet's registered alias, if it still has one.
    pub alias: Option<Alias>,
    /// Unix seconds.
    pub proposed_at: i64,
    /// The `peek mcp` process that proposed it.
    pub pid: u32,
    /// `Pending`, or `Approved` when an earlier approval's write did not finish.
    pub status: Status,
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

impl Peek<Agent> {
    /// Whether any registered sheet lets agents propose, which is when the proposal tools are
    /// offered. An unreadable registry offers none.
    pub fn may_propose(&self) -> bool {
        Config::load(&self.home).is_ok_and(|c| c.sheets().iter().any(|s| s.agent == Grant::Propose))
    }

    /// Reads the cells `edit` would change and saves the proposal for a human to review.
    /// Writes nothing to the sheet: only `Peek<Human>::approve` can. Columns resolve through
    /// the contact-column gate, so a blocked column cannot be named, and no blocked value is
    /// ever requested. Proposing a change already saved finds it and returns its status.
    pub async fn propose(
        &self,
        sheet: &SpreadsheetRef,
        edit: AgentEdit,
        note: Option<String>,
        client: Option<String>,
    ) -> Result<Proposed, Error> {
        if let Some(chars) = note.as_ref().map(|n| n.chars().count())
            && chars > NOTE_CHARS
        {
            return Err(Error::NoteTooLong {
                chars,
                limit: NOTE_CHARS,
            });
        }
        let (id, access) = self.resolve(sheet)?;
        let Access::Agent(entry) = &access else {
            unreachable!("an agent resolves to agent access")
        };
        if entry.agent < Grant::Propose {
            return Err(Error::ProposeNotGranted {
                alias: entry.alias.clone(),
            });
        }
        let ledger = Ledger::open(&self.home)?;
        let now = now();
        ledger.prune(now)?;
        let waiting = ledger
            .entries()?
            .iter()
            .filter(|e| *e.proposal.spreadsheet() == id && e.status(now) == Status::Pending)
            .count();
        if waiting >= PENDING_PER_SHEET {
            return Err(Error::TooManyPending {
                alias: entry.alias.clone(),
                limit: PENDING_PER_SHEET,
            });
        }
        let key = access.key(&id);
        let layout = self.layout(&key, &access).await?;
        let i = tab_index(layout.tabs.iter().map(|t| &t.meta.title), edit.tab())?;
        let Tab { meta: tab, gate } = &layout.tabs[i];
        let origin = Origin::Agent {
            note,
            client: client.map(|c| c.chars().take(CLIENT_CHARS).collect()),
        };
        let proposal = match edit {
            AgentEdit::Update { row, rows, .. } => {
                self.plan_update(&id, tab, gate, row, rows, origin).await?
            }
            AgentEdit::Append { rows, .. } => {
                self.plan_append(&id, tab, gate, rows, origin).await?
            }
        };
        if proposal.diff().is_empty() {
            return Err(Error::NoChange);
        }
        let (sheet, range, change) = (
            id.to_string(),
            proposal.target().to_string(),
            proposal.id().to_string(),
        );
        let event = Event::Propose {
            sheet: &sheet,
            range: &range,
            change: &change,
            cells: proposal.after().cell_count(),
        };
        audit::record(&self.home.audit_path(), Who::Agent, event)?;
        let filed = ledger.file(&proposal, now)?;
        let names = gate
            .allowed()
            .map(|c| (c.col(), c.name().clone()))
            .collect();
        Ok(Proposed {
            status: filed.status(now),
            proposal: filed.proposal,
            names,
        })
    }

    /// Rows from `row` down, spanning the leftmost to the rightmost named column. Every column
    /// in the span must be one the agent may read, so the before it reads is complete.
    async fn plan_update(
        &self,
        id: &SpreadsheetId,
        tab: &TabMeta,
        gate: &ColumnGate,
        row: Row,
        rows: Vec<NamedRow>,
        origin: Origin,
    ) -> Result<Proposal, Error> {
        let rows = resolve_rows(gate, rows)?;
        if row.0 == 0 {
            return Err(Error::HeaderRow);
        }
        let cols = rows.iter().flatten().map(|(c, _)| c.col());
        let (Some(left), Some(right)) = (cols.clone().min(), cols.max()) else {
            return Err(Error::EmptyEdit);
        };
        let name = |col: Col| gate.columns().iter().find(|c| c.col == col);
        for col in (left.0..=right.0).map(Col) {
            if gate.allowed().any(|a| a.col() == col) {
                continue;
            }
            let (column, why) = match name(col) {
                Some(c) => (
                    crate::text::quoted(c.name.as_str()),
                    c.blocked
                        .map_or("is not open to agents", BlockReason::explain),
                ),
                None => (format!("column {}", col.letters()), "has no header"),
            };
            let named = |col| name(col).map(|c| c.name.clone()).expect("a named column");
            return Err(Error::SpansUnwritable {
                column,
                why,
                first: named(left),
                last: named(right),
            });
        }
        let (height, width) = (rows.len() as u64, u64::from(right.0 - left.0 + 1));
        within_cap(height * width)?;
        let at = CellRef { row, col: left };
        let target = target(tab, at, height as u32, width as u32)?;
        let current = self
            .sheets
            .get(id, std::slice::from_ref(&target), Render::Formulas)
            .await?
            .pop()
            .unwrap_or_default();
        let mut after: Vec<Vec<Cell>> = Block::padded(&current, &target.rect)
            .rows()
            .map(<[Cell]>::to_vec)
            .collect();
        for (cells, named) in after.iter_mut().zip(rows) {
            for (column, value) in named {
                cells[(column.col().0 - left.0) as usize] = value;
            }
        }
        let after = Block::from_rows(after)?;
        Ok(Proposal::new(
            id.clone(),
            tab.id,
            target,
            &current,
            after,
            WriteMode::Raw,
            origin,
        ))
    }

    /// Rows below the last one any column the agent may read fills, from column A through the
    /// last named column. The agent never reads a blocked column: the proposal's before says
    /// the whole target is empty, and the human's apply checks that with its own read.
    async fn plan_append(
        &self,
        id: &SpreadsheetId,
        tab: &TabMeta,
        gate: &ColumnGate,
        rows: Vec<NamedRow>,
        origin: Origin,
    ) -> Result<Proposal, Error> {
        let rows = resolve_rows(gate, rows)?;
        let width = gate.columns().last().map_or(0, |c| c.col.0 + 1);
        within_cap(rows.len() as u64 * u64::from(width))?;
        let allowed = gate.allowed().map(|c| c.col());
        let filled = self
            .sheets
            .extent(id, &runs(tab, allowed, 0..tab.grid.rows))
            .await?;
        let at = CellRef {
            row: Row(filled.max(1)),
            col: Col(0),
        };
        let target = target(tab, at, rows.len() as u32, width)?;
        let after = rows
            .into_iter()
            .map(|named| {
                let mut cells = vec![Cell::Empty; width as usize];
                for (column, value) in named {
                    cells[column.col().0 as usize] = value;
                }
                cells
            })
            .collect();
        let after = Block::from_rows(after)?;
        Ok(Proposal::new(
            id.clone(),
            tab.id,
            target,
            &[],
            after,
            WriteMode::Raw,
            origin,
        ))
    }

    /// The status of an agent's proposal on a sheet agents may still read. A stale one comes
    /// with the target's cells now, read through the gate as of now.
    pub async fn proposal(&self, change: ChangeId) -> Result<Tracked, Error> {
        let entry = Ledger::open(&self.home)?
            .get(change)?
            .filter(|e| matches!(e.proposal.origin(), Origin::Agent { .. }))
            .ok_or(Error::UnknownProposal)?;
        let sheet = SpreadsheetRef::Id(entry.proposal.spreadsheet().clone());
        let (id, access) = self.resolve(&sheet)?;
        let status = entry.status(now());
        let current = match status {
            Status::Stale => Some(self.current(&id, &access, &entry.proposal).await?),
            _ => None,
        };
        let (sheet, change) = (id.to_string(), change.to_string());
        let event = Event::Track {
            sheet: &sheet,
            change: &change,
            status: status.as_str(),
        };
        audit::record(&self.home.audit_path(), Who::Agent, event)?;
        Ok(Tracked {
            proposal: entry.proposal,
            status,
            current,
        })
    }

    /// The proposal's target as it is now, in the columns the agent may read today.
    async fn current(
        &self,
        id: &SpreadsheetId,
        access: &Access,
        proposal: &Proposal,
    ) -> Result<Vec<CurrentCell>, Error> {
        let layout = self.layout(&access.key(id), access).await?;
        let Some(Tab { meta: tab, gate }) =
            layout.tabs.iter().find(|t| t.meta.id == proposal.tab_id())
        else {
            return Ok(Vec::new());
        };
        let rect = proposal.target().rect;
        let (top, left) = (rect.top_left(), rect.top_left().col.0);
        let columns: Vec<_> = gate
            .allowed()
            .filter(|c| (left..left + rect.width()).contains(&c.col().0))
            .collect();
        let rows = top.row.0..top.row.0 + rect.height();
        let ranges = runs(tab, columns.iter().map(|c| c.col()), rows.clone());
        let read = self.read_columns(id, &[ranges]).await?.remove(0);
        Ok(rows
            .flat_map(|r| columns.iter().map(move |c| (r, c)))
            .map(|(r, c)| CurrentCell {
                at: CellRef {
                    row: Row(r),
                    col: c.col(),
                },
                column: c.name().clone(),
                value: read
                    .get(&c.col())
                    .and_then(|cells| cells.get((r - top.row.0) as usize))
                    .cloned()
                    .unwrap_or(Cell::Empty),
            })
            .collect())
    }
}

impl Peek<Human> {
    /// Agents' proposals that wait for a human, oldest first: pending ones, and approved ones
    /// whose write did not finish. Deletes what is past keeping first.
    pub fn pending(&self) -> Result<Vec<Review>, Error> {
        let ledger = Ledger::open(&self.home)?;
        let now = now();
        ledger.prune(now)?;
        let config = Config::load(&self.home)?;
        Ok(ledger
            .entries()?
            .into_iter()
            .filter(|e| matches!(e.proposal.origin(), Origin::Agent { .. }))
            .filter_map(|e| {
                let status = e.status(now);
                matches!(status, Status::Pending | Status::Approved).then(|| Review {
                    alias: config
                        .by_id(e.proposal.spreadsheet())
                        .map(|s| s.alias.clone()),
                    proposed_at: e.proposed_at,
                    pid: e.pid,
                    status,
                    proposal: e.proposal,
                })
            })
            .collect())
    }

    /// Approves an agent's proposal and applies it with this human's token, through the same
    /// compare-and-set as a TUI edit. The approval is recorded before the write, so a rejection
    /// from another surface can never land after the write went out. Approving one whose
    /// earlier write did not finish retries it, which converges. Returns where it now stands.
    pub async fn approve(&self, change: ChangeId) -> Result<Status, Error> {
        let ledger = Ledger::open(&self.home)?;
        let entry = ledger.get(change)?.ok_or(Error::UnknownProposal)?;
        let proposal = &entry.proposal;
        match entry.status(now()) {
            Status::Pending => {
                self.record_decision(proposal, Verdict::Approved)?;
                if ledger.decide(change, Verdict::Approved, now())? == Verdict::Rejected {
                    return Ok(Status::Rejected);
                }
            }
            Status::Approved => {}
            decided => return Ok(decided),
        }
        let outcome = match self.apply(proposal).await? {
            ApplyOutcome::Applied { cells } => Outcome::Applied { cells },
            ApplyOutcome::AlreadyApplied => Outcome::AlreadyApplied,
            ApplyOutcome::Stale { .. } => Outcome::Stale,
        };
        ledger.record(change, outcome, now())?;
        let status = ledger
            .get(change)?
            .map_or(Status::Approved, |e| e.status(now()));
        let (sheet, change) = (proposal.spreadsheet().to_string(), change.to_string());
        let event = Event::Outcome {
            sheet: &sheet,
            change: &change,
            status: status.as_str(),
        };
        audit::record(&self.home.audit_path(), Who::Human, event)?;
        Ok(status)
    }

    /// Rejects a pending proposal. Nothing is written. Returns where it now stands, which is
    /// the other surface's decision if one decided first.
    pub fn reject(&self, change: ChangeId) -> Result<Status, Error> {
        let ledger = Ledger::open(&self.home)?;
        let entry = ledger.get(change)?.ok_or(Error::UnknownProposal)?;
        if entry.status(now()) != Status::Pending {
            return Ok(entry.status(now()));
        }
        self.record_decision(&entry.proposal, Verdict::Rejected)?;
        ledger.decide(change, Verdict::Rejected, now())?;
        Ok(ledger
            .get(change)?
            .map_or(Status::Rejected, |e| e.status(now())))
    }

    fn record_decision(&self, proposal: &Proposal, verdict: Verdict) -> Result<(), Error> {
        let (sheet, change) = (
            proposal.spreadsheet().to_string(),
            proposal.id().to_string(),
        );
        let event = Event::Decide {
            sheet: &sheet,
            change: &change,
            verdict: match verdict {
                Verdict::Approved => "approve",
                Verdict::Rejected => "reject",
            },
        };
        Ok(audit::record(&self.home.audit_path(), Who::Human, event)?)
    }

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
        let target = target(&tab, at, after.height(), after.width())?;
        let current = self
            .sheets
            .get(&id, std::slice::from_ref(&target), Render::Formulas)
            .await?
            .pop()
            .unwrap_or_default();
        Ok(Proposal::new(
            id,
            tab.id,
            target,
            &current,
            after,
            mode,
            Origin::Human,
        ))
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

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// `height` by `width` cells from `at`, refused when it reaches past the tab's grid.
fn target(tab: &TabMeta, at: CellRef, height: u32, width: u32) -> Result<Range, Error> {
    Rect::new(at, height, width)
        .filter(|rect| tab.grid.contains(rect))
        .map(|rect| Range {
            tab: tab.title.clone(),
            rect,
        })
        .ok_or_else(|| Error::OutsideGrid {
            range: format!(
                "{height}x{width} cells at {at} on {}",
                crate::text::quoted(tab.title.as_str())
            ),
            grid: tab.grid,
        })
}

fn within_cap(cells: u64) -> Result<(), Error> {
    if cells > u64::from(PROPOSAL_CELLS) {
        return Err(Error::TooManyCells {
            cells,
            limit: PROPOSAL_CELLS,
        });
    }
    Ok(())
}

/// Each row's cells by the column `gate` resolves its name to. A blocked column is refused
/// here, as every agent path refuses it, and so is a column named twice in one row.
fn resolve_rows(
    gate: &ColumnGate,
    rows: Vec<NamedRow>,
) -> Result<Vec<Vec<(gate::AllowedColumn, Cell)>>, Error> {
    if rows.is_empty() || rows.iter().any(Vec::is_empty) {
        return Err(Error::EmptyEdit);
    }
    rows.into_iter()
        .map(|row| {
            let mut resolved: Vec<(gate::AllowedColumn, Cell)> = Vec::new();
            for (name, value) in row {
                let column = gate.resolve(&name)?;
                if resolved.iter().any(|(c, _)| c.col() == column.col()) {
                    return Err(Error::DuplicateColumn {
                        column: column.name().clone(),
                    });
                }
                resolved.push((column, value));
            }
            Ok(resolved)
        })
        .collect()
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
