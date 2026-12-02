//! Filtering, paging, and counting over a column-major snapshot of one tab. Pure: the facade
//! loads the snapshot, and nothing here does I/O.

use super::digest::{self, Digest};
use super::error::Error;
use super::gate::{AllowedColumn, ColumnGate};
use super::model::{Cell, ColumnName, ParseError, Row, TabTitle};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt;

pub const MAX_GROUPS: usize = 200;

/// What a caller asks of one tab, with columns named as typed.
#[derive(Clone, Debug)]
pub struct Query {
    pub tab: TabTitle,
    pub filters: Vec<Filter>,
    pub shape: Shape,
}

#[derive(Clone, Debug)]
pub struct Filter<C = ColumnName> {
    pub column: C,
    test: Test,
}

#[derive(Clone, Debug)]
pub enum Shape<C = ColumnName> {
    /// An empty `select` reads every column the caller may see.
    Rows {
        select: Vec<C>,
        limit: Limit,
        cursor: Option<Cursor>,
    },
    Count {
        group_by: Vec<C>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpName {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
    In,
    Empty,
    NotEmpty,
}

impl OpName {
    pub fn as_str(self) -> &'static str {
        match self {
            OpName::Eq => "eq",
            OpName::Ne => "ne",
            OpName::Lt => "lt",
            OpName::Le => "le",
            OpName::Gt => "gt",
            OpName::Ge => "ge",
            OpName::Contains => "contains",
            OpName::In => "in",
            OpName::Empty => "empty",
            OpName::NotEmpty => "not_empty",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    Bool(bool),
    Number(f64),
    Text(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum FilterValue {
    One(Scalar),
    Many(Vec<Scalar>),
}

/// A typed comparison. Text is lowercased once here so every row compares case-insensitively.
#[derive(Clone, Debug)]
enum Test {
    Eq(Scalar),
    Ne(Scalar),
    Cmp(OpName, f64),
    Contains(String),
    In(Vec<Scalar>),
    Empty,
    NotEmpty,
}

impl Filter {
    pub fn parse(
        column: ColumnName,
        op: OpName,
        value: Option<FilterValue>,
    ) -> Result<Self, Error> {
        use FilterValue::{Many, One};
        let test = match (op, value) {
            (OpName::Eq, Some(One(s))) => Test::Eq(lowercase(s)),
            (OpName::Ne, Some(One(s))) => Test::Ne(lowercase(s)),
            (OpName::Lt | OpName::Le | OpName::Gt | OpName::Ge, Some(One(Scalar::Number(n)))) => {
                Test::Cmp(op, n)
            }
            (OpName::Contains, Some(One(Scalar::Text(t)))) => Test::Contains(t.to_lowercase()),
            (OpName::In, Some(Many(list))) if !list.is_empty() => {
                Test::In(list.into_iter().map(lowercase).collect())
            }
            (OpName::Empty, None) => Test::Empty,
            (OpName::NotEmpty, None) => Test::NotEmpty,
            (op, got) => {
                let expected = match op {
                    OpName::Eq | OpName::Ne => "a value",
                    OpName::Lt | OpName::Le | OpName::Gt | OpName::Ge => "a number",
                    OpName::Contains => "text",
                    OpName::In => "a non-empty list of values",
                    OpName::Empty | OpName::NotEmpty => "no value",
                };
                return Err(Error::FilterType {
                    column,
                    op,
                    expected,
                    got: describe(got.as_ref()),
                });
            }
        };
        Ok(Filter { column, test })
    }
}

fn lowercase(s: Scalar) -> Scalar {
    match s {
        Scalar::Text(t) => Scalar::Text(t.to_lowercase()),
        other => other,
    }
}

fn describe(value: Option<&FilterValue>) -> String {
    match value {
        None => "nothing".to_owned(),
        Some(FilterValue::Many(_)) => "a list".to_owned(),
        Some(FilterValue::One(Scalar::Text(t))) => crate::text::quoted(t),
        Some(FilterValue::One(Scalar::Number(n))) => n.to_string(),
        Some(FilterValue::One(Scalar::Bool(b))) => b.to_string(),
    }
}

impl Test {
    fn matches(&self, cell: &Cell) -> bool {
        match self {
            Test::Eq(s) => equals(s, cell),
            Test::Ne(s) => !equals(s, cell),
            Test::Cmp(op, n) => matches!(cell, Cell::Number(m) if match op {
                OpName::Lt => m < n,
                OpName::Le => m <= n,
                OpName::Gt => m > n,
                _ => m >= n,
            }),
            Test::Contains(t) => matches!(cell, Cell::Text(s) if s.to_lowercase().contains(t)),
            Test::In(list) => list.iter().any(|s| equals(s, cell)),
            Test::Empty => cell.is_empty(),
            Test::NotEmpty => !cell.is_empty(),
        }
    }
}

/// Typed: a number never equals text, whatever the text spells.
fn equals(lowered: &Scalar, cell: &Cell) -> bool {
    match (lowered, cell) {
        (Scalar::Bool(a), Cell::Bool(b)) => a == b,
        (Scalar::Number(a), Cell::Number(b)) => a == b,
        (Scalar::Text(a), Cell::Text(b)) => *a == b.to_lowercase(),
        _ => false,
    }
}

/// Rows per page: 100 by default, at most 500. Out-of-range requests are clamped, not refused,
/// because the page still answers and `next_cursor` covers the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit(u32);

impl Limit {
    pub const MAX: u32 = 500;

    pub fn new(n: u32) -> Self {
        Limit(n.clamp(1, Self::MAX))
    }
}

impl Default for Limit {
    fn default() -> Self {
        Limit(100)
    }
}

/// Opaque to callers. Binds an offset to the exact snapshot contents and plan it came from, so
/// a tab that changed between pages fails loudly instead of returning shifted rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    fingerprint: [u8; 16],
    offset: u32,
}

impl Cursor {
    /// The same query's page from `offset`. Bound to the same snapshot, so a tab that changed
    /// since this cursor was issued still fails as expired.
    pub fn at(&self, offset: u32) -> Cursor {
        Cursor {
            fingerprint: self.fingerprint,
            offset,
        }
    }

    pub fn parse(s: &str) -> Result<Self, ParseError> {
        let (hex, offset) = s.split_once('.').ok_or(ParseError::Cursor)?;
        let fingerprint = digest::unhex(hex).ok_or(ParseError::Cursor)?;
        let offset = offset.parse().map_err(|_| ParseError::Cursor)?;
        Ok(Cursor {
            fingerprint,
            offset,
        })
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", digest::hex(&self.fingerprint), self.offset)
    }
}

/// A query whose every column reference went through the gate.
#[derive(Debug)]
pub struct Plan {
    filters: Vec<Filter<AllowedColumn>>,
    shape: Shape<AllowedColumn>,
    load: Vec<AllowedColumn>,
}

impl Plan {
    pub fn resolve(filters: Vec<Filter>, shape: Shape, gate: &ColumnGate) -> Result<Self, Error> {
        let names = |names: Vec<ColumnName>| {
            names
                .iter()
                .map(|n| gate.resolve(n))
                .collect::<Result<Vec<_>, _>>()
        };
        let filters: Vec<Filter<AllowedColumn>> = filters
            .into_iter()
            .map(|f| {
                Ok(Filter {
                    column: gate.resolve(&f.column)?,
                    test: f.test,
                })
            })
            .collect::<Result<_, Error>>()?;
        let shape = match shape {
            Shape::Rows {
                select,
                limit,
                cursor,
            } => {
                let select = if select.is_empty() {
                    gate.allowed().collect()
                } else {
                    names(select)?
                };
                Shape::Rows {
                    select,
                    limit,
                    cursor,
                }
            }
            Shape::Count { group_by } => Shape::Count {
                group_by: names(group_by)?,
            },
        };
        let shaped = match &shape {
            Shape::Rows { select, .. } => select,
            Shape::Count { group_by } => group_by,
        };
        let mut load = Vec::new();
        for c in filters.iter().map(|f| &f.column).chain(shaped) {
            if !load.contains(c) {
                load.push(c.clone());
            }
        }
        Ok(Plan {
            filters,
            shape,
            load,
        })
    }

    /// The columns the snapshot must hold: each one the plan reads, in first-use order.
    pub fn columns(&self) -> &[AllowedColumn] {
        &self.load
    }
}

/// The data rows of one tab (sheet row 2 down), column-major, holding only allowed columns.
pub struct TabSnapshot {
    rows: u32,
    columns: Vec<(AllowedColumn, Vec<Cell>)>,
    fingerprint: [u8; 16],
}

impl TabSnapshot {
    /// `rows` is the tab's data extent, the last row any column fills, whichever columns are
    /// loaded. Deriving it from the loaded columns would let `count(group_by: [X])` and a bare
    /// `count()` range over different rows. Each column holds its cells from row 2 down.
    pub fn new(rows: u32, mut columns: Vec<(AllowedColumn, Vec<Cell>)>) -> Self {
        let mut digest = Digest::new("peek snapshot");
        digest.u32(rows);
        for (column, cells) in &mut columns {
            cells.resize(rows as usize, Cell::Empty);
            digest.u32(column.col().0);
            cells.iter().for_each(|c| {
                digest.cell(c);
            });
        }
        TabSnapshot {
            rows,
            columns,
            fingerprint: digest.finish(),
        }
    }

    fn column(&self, column: &AllowedColumn) -> &[Cell] {
        let (_, cells) = self
            .columns
            .iter()
            .find(|(c, _)| c == column)
            .expect("the facade loads every column in Plan::columns");
        cells
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum QueryResult {
    Rows(RowsPage),
    Count(Counts),
}

#[derive(Clone, Debug, PartialEq)]
pub struct RowsPage {
    pub columns: Vec<ColumnName>,
    pub rows: Vec<RowValues>,
    /// Rows matching the filters, across every page.
    pub matched: u32,
    pub next: Option<Cursor>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RowValues {
    pub row: Row,
    pub values: Vec<Cell>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Counts {
    pub total: u32,
    /// Largest first; ties keep sheet order. Text groups case-insensitively, like filters,
    /// and each group shows the first spelling it met.
    pub groups: Vec<Group>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub key: Vec<(ColumnName, Cell)>,
    pub count: u32,
}

pub fn run(snapshot: &TabSnapshot, plan: &Plan) -> Result<QueryResult, Error> {
    let filters: Vec<_> = plan
        .filters
        .iter()
        .map(|f| (snapshot.column(&f.column), &f.test))
        .collect();
    let matched = (0..snapshot.rows as usize)
        .filter(|&r| filters.iter().all(|(cells, test)| test.matches(&cells[r])));
    match &plan.shape {
        Shape::Rows {
            select,
            limit,
            cursor,
        } => rows_page(
            snapshot,
            plan,
            matched.collect(),
            select,
            *limit,
            cursor.as_ref(),
        )
        .map(QueryResult::Rows),
        Shape::Count { group_by } => counts(snapshot, matched, group_by).map(QueryResult::Count),
    }
}

fn rows_page(
    snapshot: &TabSnapshot,
    plan: &Plan,
    matched: Vec<usize>,
    select: &[AllowedColumn],
    limit: Limit,
    cursor: Option<&Cursor>,
) -> Result<RowsPage, Error> {
    // Debug text only has to be stable for the life of a process: a mismatch across versions
    // reads as an expired cursor, which is the right answer. The cursor and limit stay out, so
    // every page of one query shares a fingerprint.
    let fingerprint = {
        let mut d = Digest::new("peek cursor");
        let query = format!("{:?} {select:?}", plan.filters);
        d.bytes(&snapshot.fingerprint).bytes(query.as_bytes());
        d.finish()
    };
    let offset = match cursor {
        Some(c) if c.fingerprint != fingerprint => return Err(Error::CursorExpired),
        Some(c) => c.offset,
        None => 0,
    };
    let columns: Vec<&[Cell]> = select.iter().map(|c| snapshot.column(c)).collect();
    let rows = matched
        .iter()
        .skip(offset as usize)
        .take(limit.0 as usize)
        .map(|&r| RowValues {
            row: Row(r as u32 + 1),
            values: columns.iter().map(|c| c[r].clone()).collect(),
        })
        .collect();
    let end = offset.saturating_add(limit.0);
    let matched = matched.len() as u32;
    Ok(RowsPage {
        columns: select.iter().map(|c| c.name().clone()).collect(),
        rows,
        matched,
        next: (end < matched).then_some(Cursor {
            fingerprint,
            offset: end,
        }),
    })
}

fn counts(
    snapshot: &TabSnapshot,
    matched: impl Iterator<Item = usize>,
    group_by: &[AllowedColumn],
) -> Result<Counts, Error> {
    let columns: Vec<&[Cell]> = group_by.iter().map(|c| snapshot.column(c)).collect();
    let mut index: HashMap<Vec<CellKey>, usize> = HashMap::new();
    let mut groups: Vec<(usize, u32)> = Vec::new();
    let mut total = 0;
    for r in matched {
        total += 1;
        if columns.is_empty() {
            continue;
        }
        let key = columns.iter().map(|c| CellKey::of(&c[r])).collect();
        let i = *index.entry(key).or_insert_with(|| {
            groups.push((r, 0));
            groups.len() - 1
        });
        groups[i].1 += 1;
    }
    if groups.len() > MAX_GROUPS {
        return Err(Error::TooManyGroups {
            groups: groups.len(),
            limit: MAX_GROUPS,
        });
    }
    groups.sort_by_key(|&(_, count)| Reverse(count));
    let groups = groups
        .into_iter()
        .map(|(first_row, count)| Group {
            key: group_by
                .iter()
                .zip(&columns)
                .map(|(c, cells)| (c.name().clone(), cells[first_row].clone()))
                .collect(),
            count,
        })
        .collect();
    Ok(Counts { total, groups })
}

/// `Cell` with numbers compared by bits and text lowercased, so it can key a map.
#[derive(PartialEq, Eq, Hash)]
enum CellKey {
    Empty,
    Bool(bool),
    Number(u64),
    Text(String),
}

impl CellKey {
    fn of(cell: &Cell) -> Self {
        match cell {
            Cell::Empty => CellKey::Empty,
            Cell::Bool(b) => CellKey::Bool(*b),
            Cell::Number(n) => CellKey::Number(if *n == 0.0 { 0 } else { n.to_bits() }),
            Cell::Text(t) => CellKey::Text(t.to_lowercase()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::gate::BlockReason;

    const HEADER: [&str; 4] = ["Type", "Balance", "Status", "Email"];

    /// Sheet rows 2-9 of an Accounts tab. Row 8 is blank, row 9 has no status.
    fn accounts() -> Vec<Vec<Cell>> {
        let row = |t: Cell, b: Cell, s: Cell| vec![t, b, s, Cell::from("x@example.com")];
        vec![
            row("Litigation".into(), (-50.0).into(), "Open".into()),
            row("Litigation".into(), 0.0.into(), "Closed".into()),
            row("Retail".into(), (-10.0).into(), "Open".into()),
            row("Litigation".into(), 120.0.into(), "Open".into()),
            row("litigation".into(), (-1.0).into(), "open".into()),
            row("Litigation".into(), "n/a".into(), "Open".into()),
            vec![Cell::Empty, Cell::Empty, Cell::Empty, Cell::Empty],
            row("Litigation".into(), (-5.0).into(), Cell::Empty),
        ]
    }

    fn header() -> Vec<Cell> {
        HEADER.iter().map(|&h| Cell::from(h)).collect()
    }

    fn human() -> ColumnGate {
        ColumnGate::for_human(&header())
    }

    /// Loads what the facade loads: exactly `plan.columns()`.
    fn snapshot(plan: &Plan, rows: &[Vec<Cell>]) -> TabSnapshot {
        let columns = plan
            .columns()
            .iter()
            .map(|c| {
                let cells = rows.iter().map(|r| r[c.col().0 as usize].clone()).collect();
                (c.clone(), cells)
            })
            .collect();
        TabSnapshot::new(rows.len() as u32, columns)
    }

    fn filter(column: &str, op: OpName, value: Option<FilterValue>) -> Filter {
        Filter::parse(ColumnName::new(column), op, value).unwrap()
    }

    fn one(s: impl Into<Scalar>) -> Option<FilterValue> {
        Some(FilterValue::One(s.into()))
    }

    impl From<&str> for Scalar {
        fn from(s: &str) -> Self {
            Scalar::Text(s.to_owned())
        }
    }

    impl From<f64> for Scalar {
        fn from(n: f64) -> Self {
            Scalar::Number(n)
        }
    }

    fn rows_query(
        filters: Vec<Filter>,
        select: &[&str],
        limit: Limit,
        cursor: Option<Cursor>,
    ) -> (Vec<Filter>, Shape) {
        let select = select.iter().copied().map(ColumnName::new).collect();
        (
            filters,
            Shape::Rows {
                select,
                limit,
                cursor,
            },
        )
    }

    fn run_on(
        gate: &ColumnGate,
        rows: &[Vec<Cell>],
        (filters, shape): (Vec<Filter>, Shape),
    ) -> Result<QueryResult, Error> {
        let plan = Plan::resolve(filters, shape, gate)?;
        run(&snapshot(&plan, rows), &plan)
    }

    fn page(result: Result<QueryResult, Error>) -> RowsPage {
        match result.unwrap() {
            QueryResult::Rows(p) => p,
            other => panic!("expected rows, got {other:?}"),
        }
    }

    fn sheet_rows(p: &RowsPage) -> Vec<u32> {
        p.rows.iter().map(|r| r.row.number()).collect()
    }

    #[test]
    fn each_op_matches_typed_values_case_insensitively() {
        let list =
            |items: &[&str]| Some(FilterValue::Many(items.iter().map(|&s| s.into()).collect()));
        let cases: Vec<(Filter, Vec<u32>)> = vec![
            (
                filter("Type", OpName::Eq, one("LITIGATION")),
                vec![2, 3, 5, 6, 7, 9],
            ),
            (filter("Type", OpName::Ne, one("litigation")), vec![4, 8]),
            (filter("Balance", OpName::Lt, one(0.0)), vec![2, 4, 6, 9]),
            (filter("Balance", OpName::Le, one(0.0)), vec![2, 3, 4, 6, 9]),
            (filter("Balance", OpName::Gt, one(0.0)), vec![5]),
            (filter("Balance", OpName::Ge, one(0.0)), vec![3, 5]),
            (filter("Balance", OpName::Eq, one(0.0)), vec![3]),
            (filter("Balance", OpName::Eq, one("0")), vec![]),
            (
                filter("Status", OpName::Contains, one("PE")),
                vec![2, 4, 5, 6, 7],
            ),
            (
                filter("Status", OpName::In, list(&["closed", "OPEN"])),
                vec![2, 3, 4, 5, 6, 7],
            ),
            (filter("Status", OpName::Empty, None), vec![8, 9]),
            (
                filter("Type", OpName::NotEmpty, None),
                vec![2, 3, 4, 5, 6, 7, 9],
            ),
        ];
        for (f, expected) in cases {
            let label = format!("{f:?}");
            let p = page(run_on(
                &human(),
                &accounts(),
                rows_query(vec![f], &["Type"], Limit::default(), None),
            ));
            assert_eq!(sheet_rows(&p), expected, "{label}");
            assert_eq!(p.matched as usize, expected.len());
        }
    }

    #[test]
    fn bools_equal_bools_only() {
        let rows: Vec<_> = [Cell::Bool(true), Cell::Bool(false), Cell::from("true")]
            .into_iter()
            .map(|t| vec![t, Cell::Empty, Cell::Empty, Cell::Empty])
            .collect();
        let f = filter(
            "Type",
            OpName::Eq,
            Some(FilterValue::One(Scalar::Bool(true))),
        );
        let p = page(run_on(
            &human(),
            &rows,
            rows_query(vec![f], &["Type"], Limit::default(), None),
        ));
        assert_eq!(sheet_rows(&p), [2]);
    }

    #[test]
    fn filters_reject_operands_of_the_wrong_type() {
        let err = |op, value| {
            Filter::parse(ColumnName::new("Balance"), op, value)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            err(OpName::Le, one("zero")),
            "filter on \"Balance\": op \"le\" needs a number, got \"zero\""
        );
        assert_eq!(
            err(OpName::Contains, one(5.0)),
            "filter on \"Balance\": op \"contains\" needs text, got 5"
        );
        assert!(err(OpName::In, one("a")).contains("needs a non-empty list of values, got \"a\""));
        assert!(err(OpName::In, Some(FilterValue::Many(vec![]))).contains("got a list"));
        assert!(err(OpName::Empty, one(1.0)).contains("needs no value, got 1"));
        assert!(err(OpName::Eq, None).contains("needs a value, got nothing"));
    }

    #[test]
    fn count_litigation_accounts_at_or_below_zero_by_status() {
        let filters = vec![
            filter("Type", OpName::Eq, one("Litigation")),
            filter("Balance", OpName::Le, one(0.0)),
        ];
        let shape = Shape::Count {
            group_by: vec![ColumnName::new("Status")],
        };
        let Ok(QueryResult::Count(counts)) = run_on(&human(), &accounts(), (filters, shape)) else {
            panic!()
        };
        let status = |cell: Cell| vec![(ColumnName::new("Status"), cell)];
        assert_eq!(
            counts,
            Counts {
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
            }
        );
    }

    #[test]
    fn count_without_group_by_is_the_total() {
        let Ok(QueryResult::Count(counts)) = run_on(
            &human(),
            &accounts(),
            (vec![], Shape::Count { group_by: vec![] }),
        ) else {
            panic!()
        };
        assert_eq!(
            counts,
            Counts {
                total: 8,
                groups: vec![]
            }
        );
    }

    #[test]
    fn more_than_200_groups_is_an_error_naming_the_count() {
        let rows = |n: usize| {
            (0..n)
                .map(|i| {
                    vec![
                        Cell::from(format!("t{i}").as_str()),
                        Cell::Empty,
                        Cell::Empty,
                        Cell::Empty,
                    ]
                })
                .collect::<Vec<_>>()
        };
        let by_type = || {
            (
                vec![],
                Shape::Count {
                    group_by: vec![ColumnName::new("Type")],
                },
            )
        };
        assert!(run_on(&human(), &rows(200), by_type()).is_ok());
        let err = run_on(&human(), &rows(201), by_type()).unwrap_err();
        assert!(matches!(
            err,
            Error::TooManyGroups {
                groups: 201,
                limit: 200
            }
        ));
        assert_eq!(
            err.to_string(),
            "too many groups: 201 > 200. Group by fewer or coarser columns, or add a filter"
        );
    }

    #[test]
    fn rows_page_through_matches_with_an_opaque_cursor() {
        let query = |cursor| {
            let f = vec![filter("Type", OpName::Eq, one("litigation"))];
            run_on(
                &human(),
                &accounts(),
                rows_query(f, &["Status", "Balance"], Limit::new(2), cursor),
            )
        };
        let first = page(query(None));
        assert_eq!((sheet_rows(&first), first.matched), (vec![2, 3], 6));
        assert_eq!(
            first.columns,
            [ColumnName::new("Status"), ColumnName::new("Balance")]
        );
        assert_eq!(
            first.rows[0].values,
            [Cell::from("Open"), Cell::Number(-50.0)]
        );
        let opaque = first.next.unwrap().to_string();
        let second = page(query(Some(Cursor::parse(&opaque).unwrap())));
        assert_eq!(sheet_rows(&second), [5, 6]);
        let third = page(query(second.next));
        assert_eq!((sheet_rows(&third), third.next), (vec![7, 9], None));
    }

    #[test]
    fn a_cursor_from_other_contents_or_another_query_has_expired() {
        let first = |rows: &[Vec<Cell>], select: &[&str], cursor| {
            run_on(
                &human(),
                rows,
                rows_query(vec![], select, Limit::new(2), cursor),
            )
        };
        let cursor = page(first(&accounts(), &["Type"], None)).next;
        let mut edited = accounts();
        edited[0][0] = Cell::from("Retail");
        assert!(matches!(
            first(&edited, &["Type"], cursor.clone()),
            Err(Error::CursorExpired)
        ));
        assert!(matches!(
            first(&accounts(), &["Status"], cursor.clone()),
            Err(Error::CursorExpired)
        ));
        assert!(first(&accounts(), &["Type"], cursor).is_ok());
        assert_eq!(Cursor::parse("not-a-cursor"), Err(ParseError::Cursor));
        assert_eq!(
            Cursor::parse(&format!("{}.x", "0".repeat(32))),
            Err(ParseError::Cursor)
        );
    }

    #[test]
    fn limit_defaults_to_100_and_clamps_to_1_through_500() {
        assert_eq!(Limit::default(), Limit(100));
        assert_eq!(Limit::new(0), Limit(1));
        assert_eq!(Limit::new(10_000), Limit(500));
        let many: Vec<_> = (0..600)
            .map(|i| {
                vec![
                    Cell::Number(f64::from(i)),
                    Cell::Empty,
                    Cell::Empty,
                    Cell::Empty,
                ]
            })
            .collect();
        let p = page(run_on(
            &human(),
            &many,
            rows_query(vec![], &["Type"], Limit::new(10_000), None),
        ));
        assert_eq!(
            (p.rows.len(), p.matched, p.next.is_some()),
            (500, 600, true)
        );
    }

    #[test]
    fn blocked_columns_cannot_be_selected_filtered_or_grouped() {
        let id = crate::engine::model::SpreadsheetId::parse(crate::config::tests::ID).unwrap();
        let sheet = crate::config::SheetEntry {
            alias: crate::engine::model::Alias::parse("accounts").unwrap(),
            id,
            agent: crate::config::Grant::Read,
            blocked_columns: vec![],
            unblocked_columns: vec![],
        };
        let sample = crate::engine::model::columns(crate::engine::model::Col(0), &accounts());
        let agent = ColumnGate::for_agent(&header(), Some(&sheet)).sniff(&sample);
        let blocked = |result: Result<Plan, Error>| {
            matches!(
                result,
                Err(Error::ColumnBlocked {
                    reason: BlockReason::ContactHeader,
                    ..
                })
            )
        };
        let email = || ColumnName::new("Email");
        let select = |columns: Vec<ColumnName>| Shape::Rows {
            select: columns,
            limit: Limit::default(),
            cursor: None,
        };
        assert!(
            blocked(Plan::resolve(vec![], select(vec![email()]), &agent)),
            "select"
        );
        let on_email = filter("Email", OpName::Eq, one("x@example.com"));
        assert!(
            blocked(Plan::resolve(vec![on_email], select(vec![]), &agent)),
            "filter"
        );
        assert!(
            blocked(Plan::resolve(
                vec![],
                Shape::Count {
                    group_by: vec![email()]
                },
                &agent
            )),
            "group_by"
        );
        let everything = Plan::resolve(vec![], select(vec![]), &agent).unwrap();
        let names: Vec<_> = everything
            .columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect();
        assert_eq!(
            names,
            ["Type", "Balance", "Status"],
            "an empty select reads only allowed columns"
        );
    }
}
