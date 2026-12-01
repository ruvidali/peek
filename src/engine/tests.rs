use super::backend::memory::Book;
use super::model::{
    Cell, CellRef, Col, ColumnKind, ColumnName, GridSize, Row, RowCount, SpreadsheetId,
    SpreadsheetRef, TabTitle,
};
use super::query::{Counts, Group, RowsPage};
use super::*;
use crate::config::tests::{ID, write_config};
use std::sync::Arc;
use tempfile::TempDir;

const PRIVATE: &str = "1PrIvAtEsHeEtIdXxXxXxXxXxXxXxXxXxXxXxXxXxXxX";
const UNREGISTERED: &str = "1UnReGiStErEdXxXxXxXxXxXxXxXxXxXxXxXxXxXxXxX";

fn id(s: &str) -> SpreadsheetId {
    SpreadsheetId::parse(s).unwrap()
}

fn sheet(s: &str) -> SpreadsheetRef {
    SpreadsheetRef::parse(s).unwrap()
}

fn rows(rows: &[&[Cell]]) -> Vec<Vec<Cell>> {
    rows.iter().map(|r| r.to_vec()).collect()
}

/// Sheet rows 1-7 of Accounts: Email holds contact data, Name is blocked in config.
fn accounts() -> Vec<Vec<Cell>> {
    let t = |s: &str| Cell::from(s);
    let n = Cell::Number;
    rows(&[
        &[
            t("Type"),
            t("Balance"),
            t("Status"),
            t("Email"),
            t("Name"),
            t("Notes"),
        ],
        &[
            t("Litigation"),
            n(-50.0),
            t("Open"),
            t("ann@example.com"),
            t("Ann"),
        ],
        &[
            t("Litigation"),
            n(0.0),
            t("Closed"),
            t("bo@example.com"),
            t("Bo"),
        ],
        &[
            t("Retail"),
            n(-10.0),
            t("Open"),
            t("cy@example.com"),
            t("Cy"),
        ],
        &[
            t("Litigation"),
            n(120.0),
            t("Open"),
            t("di@example.com"),
            t("Di"),
        ],
        &[
            t("litigation"),
            n(-1.0),
            t("open"),
            t("ed@example.com"),
            t("Ed"),
        ],
        &[
            t("Litigation"),
            n(-5.0),
            Cell::Empty,
            t("fi@example.com"),
            t("Fi"),
        ],
    ])
}

struct Fixture {
    dir: TempDir,
    book: Arc<Book>,
}

impl Fixture {
    fn new() -> Self {
        let book = Book::new()
            .with_tab(&id(ID), "Accounts", accounts())
            .with_tab(&id(ID), "Schedule", rows(&[&[Cell::from("When")]]))
            .with_tab(&id(PRIVATE), "Secrets", rows(&[&[Cell::from("Key")]]))
            .with_tab(&id(UNREGISTERED), "Other", rows(&[&[Cell::from("X")]]));
        let fixture = Fixture {
            dir: tempfile::tempdir().unwrap(),
            book: Arc::new(book),
        };
        fixture.configure("read");
        fixture
    }

    fn configure(&self, accounts_grant: &str) {
        write_config(
            self.dir.path(),
            &format!(
                "[[sheet]]\nalias = \"accounts\"\nid = \"{ID}\"\nagent = \"{accounts_grant}\"\n\
                 blocked_columns = [\"Name\"]\n\n\
                 [[sheet]]\nalias = \"private\"\nid = \"{PRIVATE}\"\nagent = \"none\"\n"
            ),
        );
    }

    fn agent(&self) -> Peek<Agent> {
        Peek::with_memory(Home::at(self.dir.path()), self.book.clone(), Agent)
    }

    fn human(&self) -> Peek<Human> {
        Peek::with_memory(
            Home::at(self.dir.path()),
            self.book.clone(),
            Human::for_test(),
        )
    }
}

fn filter(column: &str, op: OpName, value: Scalar) -> Filter {
    Filter::parse(ColumnName::new(column), op, Some(FilterValue::One(value))).unwrap()
}

fn text(s: &str) -> Scalar {
    Scalar::Text(s.to_owned())
}

fn select(columns: &[&str], limit: Limit, cursor: Option<Cursor>) -> Shape {
    Shape::Rows {
        select: columns.iter().copied().map(ColumnName::new).collect(),
        limit,
        cursor,
    }
}

fn on_accounts(filters: Vec<Filter>, shape: Shape) -> Query {
    Query {
        tab: TabTitle::new("Accounts"),
        filters,
        shape,
    }
}

fn page(result: Result<QueryResult, Error>) -> RowsPage {
    match result.unwrap() {
        QueryResult::Rows(p) => p,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[tokio::test]
async fn agent_counts_litigation_accounts_at_or_below_zero_by_status() {
    let f = Fixture::new();
    let q = on_accounts(
        vec![
            filter("Type", OpName::Eq, text("Litigation")),
            filter("Balance", OpName::Le, Scalar::Number(0.0)),
        ],
        Shape::Count {
            group_by: vec![ColumnName::new("Status")],
        },
    );
    let result = f.agent().query(&sheet("accounts"), q).await.unwrap();
    let status = |cell: Cell| vec![(ColumnName::new("Status"), cell)];
    assert_eq!(
        result,
        QueryResult::Count(Counts {
            total: 4,
            groups: vec![
                Group {
                    key: status("Open".into()),
                    count: 2
                },
                Group {
                    key: status("Closed".into()),
                    count: 1
                },
                Group {
                    key: status(Cell::Empty),
                    count: 1
                },
            ],
        })
    );
}

#[tokio::test]
async fn agents_cannot_select_filter_or_group_by_a_blocked_column() {
    let f = Fixture::new();
    let agent = f.agent();
    let attempts = [
        (
            "select Email",
            on_accounts(vec![], select(&["Type", "Email"], Limit::default(), None)),
        ),
        (
            "filter Email",
            on_accounts(
                vec![filter("Email", OpName::Contains, text("@"))],
                Shape::Count { group_by: vec![] },
            ),
        ),
        (
            "group by Email",
            on_accounts(
                vec![],
                Shape::Count {
                    group_by: vec![ColumnName::new("email")],
                },
            ),
        ),
        (
            "select Name",
            on_accounts(vec![], select(&["Name"], Limit::default(), None)),
        ),
    ];
    for (label, q) in attempts {
        let err = agent.query(&sheet("accounts"), q).await.unwrap_err();
        assert!(matches!(err, Error::ColumnBlocked { .. }), "{label}: {err}");
    }
}

#[tokio::test]
async fn agent_column_loads_never_request_blocked_columns() {
    let f = Fixture::new();
    let all_allowed = on_accounts(vec![], select(&[], Limit::default(), None));
    let p = page(f.agent().query(&sheet("accounts"), all_allowed).await);
    assert_eq!(
        p.columns,
        ["Type", "Balance", "Status", "Notes"].map(ColumnName::new)
    );
    assert_eq!(
        p.rows[0].values,
        [
            Cell::from("Litigation"),
            Cell::Number(-50.0),
            Cell::from("Open"),
            Cell::Empty
        ]
    );
    assert_eq!(
        f.book.calls(),
        [
            "meta",
            "get 'Accounts'!A1:Z201",
            "get 'Accounts'!A2:A1000, 'Accounts'!B2:B1000, 'Accounts'!C2:C1000, 'Accounts'!F2:F1000",
        ]
    );
}

#[tokio::test]
async fn humans_read_every_column() {
    let f = Fixture::new();
    let q = on_accounts(
        vec![filter("Name", OpName::Eq, text("bo"))],
        select(&["Email"], Limit::default(), None),
    );
    let p = page(f.human().query(&sheet("accounts"), q).await);
    assert_eq!(
        p.rows,
        [query::RowValues {
            row: Row(2),
            values: vec![Cell::from("bo@example.com")]
        }]
    );
}

#[tokio::test]
async fn agents_see_only_registered_readable_sheets() {
    let f = Fixture::new();
    let agent = f.agent();
    let aliases = |listed: Vec<Listed>| {
        listed
            .into_iter()
            .map(|l| l.alias.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(aliases(agent.list().unwrap()), ["accounts"]);
    assert_eq!(aliases(f.human().list().unwrap()), ["accounts", "private"]);
    for denied in [PRIVATE, UNREGISTERED] {
        assert!(
            matches!(
                agent.describe(&sheet(denied)).await,
                Err(Error::Unavailable)
            ),
            "{denied}"
        );
    }
    let err = agent.describe(&sheet("private")).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "no spreadsheet registered as \"private\". Registered: accounts"
    );
    assert!(f.book.calls().is_empty(), "denials never reach Google");
    let human = f.human().describe(&sheet(UNREGISTERED)).await.unwrap();
    assert_eq!(human.tabs[0].title, TabTitle::new("Other"));
}

#[tokio::test]
async fn revoking_a_grant_reaches_a_running_agent_on_its_next_call() {
    let f = Fixture::new();
    let agent = f.agent();
    agent.describe(&sheet(ID)).await.unwrap();
    f.configure("none");
    assert!(matches!(
        agent.describe(&sheet(ID)).await,
        Err(Error::Unavailable)
    ));
    assert!(agent.list().unwrap().is_empty());
}

#[tokio::test]
async fn describe_reports_counts_kinds_and_blocks_in_two_requests() {
    let f = Fixture::new();
    let book = f.agent().describe(&sheet("accounts")).await.unwrap();
    assert_eq!(
        f.book.calls(),
        ["meta", "get 'Accounts'!A1:Z1000, 'Schedule'!A1:Z1000"]
    );
    let accounts = &book.tabs[0];
    assert_eq!(
        (accounts.data_rows, accounts.grid),
        (
            RowCount::Exact(6),
            GridSize {
                rows: 1000,
                cols: 26
            }
        )
    );
    let access: Vec<_> = accounts
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.access))
        .collect();
    assert_eq!(
        access,
        [
            ("Type", ColumnAccess::Open(ColumnKind::Text)),
            ("Balance", ColumnAccess::Open(ColumnKind::Number)),
            ("Status", ColumnAccess::Open(ColumnKind::Text)),
            ("Email", ColumnAccess::Blocked(BlockReason::ContactHeader)),
            ("Name", ColumnAccess::Blocked(BlockReason::Configured)),
            ("Notes", ColumnAccess::Open(ColumnKind::Empty)),
        ]
    );
    assert_eq!(book.tabs[1].data_rows, RowCount::Exact(0));
    let human = f.human().describe(&sheet("accounts")).await.unwrap();
    assert!(
        human.tabs[0]
            .columns
            .iter()
            .all(|c| matches!(c.access, ColumnAccess::Open(_)))
    );
}

#[tokio::test]
async fn describe_counts_at_least_when_the_scan_budget_runs_out() {
    let f = Fixture::new();
    let tall = |n: usize| {
        let mut rows = vec![vec![Cell::from("N")]];
        rows.extend((0..n).map(|i| vec![Cell::Number(i as f64)]));
        rows
    };
    let book = Book::new()
        .with_tab(&id(ID), "Exact", tall(5_000))
        .with_tab(&id(ID), "Tall", tall(5_001));
    let human = Peek::with_memory(Home::at(f.dir.path()), Arc::new(book), Human::for_test());
    let counts: Vec<_> = human
        .describe(&sheet(ID))
        .await
        .unwrap()
        .tabs
        .iter()
        .map(|t| t.data_rows)
        .collect();
    assert_eq!(counts, [RowCount::Exact(5_000), RowCount::AtLeast(5_000)]);
}

#[tokio::test]
async fn a_missing_tab_suggests_the_closest_title() {
    let f = Fixture::new();
    let q = Query {
        tab: TabTitle::new("Acounts"),
        filters: vec![],
        shape: Shape::Count { group_by: vec![] },
    };
    let err = f.agent().query(&sheet("accounts"), q).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "tab not found: \"Acounts\". Did you mean \"Accounts\"? Tabs: Accounts, Schedule"
    );
}

#[tokio::test]
async fn an_unshared_sheet_names_the_service_account() {
    let f = Fixture::new();
    let missing = "1NoSuChShEeTxXxXxXxXxXxXxXxXxXxXxXxXxXxXxXxXx";
    let err = f.human().describe(&sheet(missing)).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "spreadsheet not shared with peek-bot@acme.iam.gserviceaccount.com (or it does not exist). \
         Share it from the Sheets UI"
    );
    assert_eq!(
        f.human().service_account().to_string(),
        "peek-bot@acme.iam.gserviceaccount.com"
    );
}

#[tokio::test]
async fn a_cursor_expires_when_the_tab_changes_between_pages() {
    let f = Fixture::new();
    let agent = f.agent();
    let q = |cursor| on_accounts(vec![], select(&["Type"], Limit::new(2), cursor));
    let first = page(agent.query(&sheet("accounts"), q(None)).await);
    let second = page(agent.query(&sheet("accounts"), q(first.next.clone())).await);
    assert_eq!(second.rows[0].row, Row(3));
    f.book.set(
        &id(ID),
        "Accounts",
        CellRef {
            row: Row(1),
            col: Col(0),
        },
        Cell::from("Retail"),
    );
    assert!(matches!(
        agent.query(&sheet("accounts"), q(first.next)).await,
        Err(Error::CursorExpired)
    ));
}

#[tokio::test]
async fn an_agent_process_cannot_write_even_through_the_backend() {
    let f = Fixture::new();
    let target = Range {
        tab: TabTitle::new("Accounts"),
        rect: model::Rect::new(
            CellRef {
                row: Row(1),
                col: Col(0),
            },
            1,
            1,
        )
        .unwrap(),
    };
    let block = model::Block::from_rows(vec![vec![Cell::from("x")]]).unwrap();
    let agent = f.agent();
    assert!(matches!(
        agent.sheets.put(&id(ID), &target, &block).await,
        Err(Error::ReadOnly)
    ));
    assert!(f.book.calls().is_empty());
    assert_eq!(
        f.human()
            .sheets
            .put(&id(ID), &target, &block)
            .await
            .unwrap(),
        1
    );
    assert_eq!(f.book.calls(), ["put 'Accounts'!A2"]);
}
