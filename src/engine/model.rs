//! Domain types. Every string a user or agent types becomes one of these in a `parse`
//! constructor, so nothing downstream re-validates.

use super::a1;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

const ALIAS_MAX_LEN: usize = 32;

/// The charset check is load-bearing: the id goes into a URL path, so it can never carry `/`,
/// `?`, `#`, or `..`. Ids are longer than any alias, so a bare string never parses as both.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct SpreadsheetId(String);

impl SpreadsheetId {
    /// A bare id, or a `https://docs.google.com/spreadsheets/d/<id>/...` URL.
    pub fn parse(s: &str) -> Result<Self, ParseError> {
        let s = s.trim();
        let candidate = if s.starts_with("https://") || s.starts_with("http://") {
            id_in_url(s)
        } else {
            Some(s)
        };
        candidate
            .filter(|id| id.len() > ALIAS_MAX_LEN && id.bytes().all(is_id_byte))
            .map(|id| SpreadsheetId(id.to_owned()))
            .ok_or_else(|| ParseError::SpreadsheetRef(s.to_owned()))
    }
}

impl TryFrom<String> for SpreadsheetId {
    type Error = ParseError;
    fn try_from(s: String) -> Result<Self, ParseError> {
        SpreadsheetId::parse(&s)
    }
}

impl fmt::Display for SpreadsheetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn id_in_url(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let path = rest.strip_prefix("docs.google.com/spreadsheets/")?;
    let mut segments = path.split(['/', '?', '#']);
    let mut segment = segments.next()?;
    // Signed into several Google accounts, the browser shows `/spreadsheets/u/<n>/d/<id>`.
    if segment == "u" {
        segments.next()?;
        segment = segments.next()?;
    }
    if segment == "d" {
        segments.next()
    } else {
        None
    }
}

/// `[a-z0-9_-]{1,32}`, so it can never be mistaken for a spreadsheet id or URL.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct Alias(String);

impl Alias {
    pub fn parse(s: &str) -> Result<Self, ParseError> {
        let ok = (1..=ALIAS_MAX_LEN).contains(&s.len())
            && s.bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'));
        if ok {
            Ok(Alias(s.to_owned()))
        } else {
            Err(ParseError::Alias(s.to_owned()))
        }
    }
}

impl Alias {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Alias {
    type Error = ParseError;
    fn try_from(s: String) -> Result<Self, ParseError> {
        Alias::parse(&s)
    }
}

impl fmt::Display for Alias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a user or agent typed to name a spreadsheet. Resolved against the registry by `Peek`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpreadsheetRef {
    Id(SpreadsheetId),
    Alias(Alias),
}

impl SpreadsheetRef {
    pub fn parse(s: &str) -> Result<Self, ParseError> {
        SpreadsheetId::parse(s)
            .map(SpreadsheetRef::Id)
            .or_else(|e| {
                Alias::parse(s.trim())
                    .map(SpreadsheetRef::Alias)
                    .map_err(|_| e)
            })
    }
}

/// Google's numeric `sheetId`. Stable across renames, unlike the title.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TabId(pub i32);

/// Tab title as Google stores it: may hold spaces, quotes, `!`. Only `a1::format` quotes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TabTitle(String);

impl TabTitle {
    pub fn new(s: impl Into<String>) -> Self {
        TabTitle(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TabTitle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A header as a caller names it. Matched against headers case-insensitively.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ColumnName(String);

impl ColumnName {
    pub fn new(s: impl Into<String>) -> Self {
        ColumnName(s.into())
    }

    /// Row-1 cell to header name. Blank headers name nothing.
    pub fn from_header(cell: &Cell) -> Option<Self> {
        let text = match cell {
            Cell::Empty => return None,
            Cell::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
            Cell::Number(n) => n.to_string(),
            Cell::Text(t) => t.trim().to_owned(),
        };
        (!text.is_empty()).then_some(ColumnName(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn matches(&self, other: &str) -> bool {
        self.0.trim().to_lowercase() == other.trim().to_lowercase()
    }
}

impl fmt::Display for ColumnName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 0-based. A1 row 1 is `Row(0)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Row(pub u32);

impl Row {
    /// The 1-based number the Sheets UI shows.
    pub fn number(self) -> u32 {
        self.0 + 1
    }
}

/// 0-based. Column A is `Col(0)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Col(pub u32);

impl Col {
    pub fn letters(self) -> String {
        a1::col_letters(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellRef {
    pub row: Row,
    pub col: Col,
}

impl fmt::Display for CellRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&a1::cell(*self))
    }
}

#[cfg(test)]
impl CellRef {
    /// `B2` is `CellRef { row: Row(1), col: Col(1) }`. No tab part.
    pub fn parse(s: &str) -> Result<Self, ParseError> {
        a1::parse_cell(s)
    }
}

/// Half-open `[top, bottom) x [left, right)`, never empty. Every range peek sends is bounded:
/// open-ended A1 only ever came from agent-typed ranges, which no tool accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    top: u32,
    left: u32,
    bottom: u32,
    right: u32,
}

impl Rect {
    /// `None` when `height` or `width` is zero, or the far edge overflows.
    pub fn new(at: CellRef, height: u32, width: u32) -> Option<Self> {
        if height == 0 || width == 0 {
            return None;
        }
        Some(Rect {
            top: at.row.0,
            left: at.col.0,
            bottom: at.row.0.checked_add(height)?,
            right: at.col.0.checked_add(width)?,
        })
    }

    pub fn top_left(&self) -> CellRef {
        CellRef {
            row: Row(self.top),
            col: Col(self.left),
        }
    }

    /// The last cell inside the rect.
    pub fn bottom_right(&self) -> CellRef {
        CellRef {
            row: Row(self.bottom - 1),
            col: Col(self.right - 1),
        }
    }

    pub fn height(&self) -> u32 {
        self.bottom - self.top
    }

    pub fn width(&self) -> u32 {
        self.right - self.left
    }
}

/// A rectangle on a named tab. The unit every backend read and write targets.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Range {
    pub tab: TabTitle,
    pub rect: Rect,
}

#[cfg(test)]
impl Range {
    /// `'My Tab'!A1:C10` or `Sheet1!B2`. The tab part is required.
    pub fn parse(s: &str) -> Result<Self, ParseError> {
        a1::parse(s)
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&a1::format(self))
    }
}

/// Some columns of one tab over the same rows, keyed by column, each cut after its last filled
/// cell. A column absent from the map holds nothing in those rows.
pub type Columns = BTreeMap<Col, Vec<Cell>>;

/// `rows` as Google returns a read whose leftmost column is `left`, turned column-major.
pub fn columns(left: Col, rows: &[Vec<Cell>]) -> Columns {
    let mut columns = Columns::new();
    for (r, row) in rows.iter().enumerate() {
        for (cell, c) in row.iter().zip(left.0..) {
            if !cell.is_empty() {
                let cells = columns.entry(Col(c)).or_default();
                cells.resize(r, Cell::Empty);
                cells.push(cell.clone());
            }
        }
    }
    columns
}

/// One cell's content. The same type for reads and writes, so before and after compare directly.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Empty,
    Bool(bool),
    Number(f64),
    Text(String),
}

impl Cell {
    pub fn is_empty(&self) -> bool {
        matches!(self, Cell::Empty)
    }
}

impl From<&str> for Cell {
    fn from(s: &str) -> Self {
        Cell::Text(s.to_owned())
    }
}

impl From<f64> for Cell {
    fn from(n: f64) -> Self {
        Cell::Number(n)
    }
}

impl From<bool> for Cell {
    fn from(b: bool) -> Self {
        Cell::Bool(b)
    }
}

/// Row-major and rectangular by construction, never zero-sized. Ragged caller input is
/// rejected here; Google's trimmed rows are padded at the backend boundary.
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    height: u32,
    width: u32,
    cells: Vec<Cell>,
}

impl Block {
    pub fn from_rows(rows: Vec<Vec<Cell>>) -> Result<Self, ParseError> {
        let width = rows.first().map_or(0, Vec::len);
        if width == 0 {
            return Err(ParseError::EmptyBlock);
        }
        if rows.iter().any(|r| r.len() != width) {
            return Err(ParseError::Ragged);
        }
        // JSON has no NaN or infinity: serialized, they become `null`, which Sheets reads as
        // "leave this cell unchanged".
        let finite = |c: &Cell| !matches!(c, Cell::Number(n) if !n.is_finite());
        if !rows.iter().flatten().all(finite) {
            return Err(ParseError::NotFinite);
        }
        let (Ok(height), Ok(width)) = (u32::try_from(rows.len()), u32::try_from(width)) else {
            return Err(ParseError::BlockTooLarge);
        };
        Ok(Block {
            height,
            width,
            cells: rows.into_iter().flatten().collect(),
        })
    }

    /// A block the shape of `rect`, with `rows` laid over its top-left and `Cell::Empty`
    /// elsewhere. Cells past the shape are dropped.
    pub(crate) fn padded(rows: &[Vec<Cell>], rect: &Rect) -> Self {
        let (height, width) = (rect.height(), rect.width());
        let cells = (0..height as usize)
            .flat_map(|r| {
                (0..width as usize).map(move |c| {
                    rows.get(r)
                        .and_then(|row| row.get(c))
                        .cloned()
                        .unwrap_or(Cell::Empty)
                })
            })
            .collect();
        Block {
            height,
            width,
            cells,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn rows(&self) -> impl Iterator<Item = &[Cell]> {
        self.cells.chunks(self.width as usize)
    }

    pub fn cell_count(&self) -> usize {
        self.cells.len()
    }
}

/// How Sheets reads a written value. `Raw` stores it as typed, so "=SUM(A1)" lands as text.
/// `UserEntered` parses it as if typed into the UI, which evaluates formulas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteMode {
    Raw,
    UserEntered,
}

/// A formula a human typed: text that starts with `=`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formula(String);

impl Formula {
    pub fn parse(s: &str) -> Result<Self, ParseError> {
        let s = s.trim();
        if s.len() > 1 && s.starts_with('=') {
            Ok(Formula(s.to_owned()))
        } else {
            Err(ParseError::Formula(s.to_owned()))
        }
    }

    /// The one cell a formula edit writes, as a `FORMULA` read returns it once in place.
    pub fn into_block(self) -> Block {
        Block {
            height: 1,
            width: 1,
            cells: vec![Cell::Text(self.0)],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub rows: u32,
    pub cols: u32,
}

impl GridSize {
    pub fn contains(&self, rect: &Rect) -> bool {
        rect.bottom <= self.rows && rect.right <= self.cols
    }
}

/// Rows holding data below the header. `GridSize` is reported separately and never used as a
/// data count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowCount {
    Exact(u32),
    /// The scan budget ran out before the data did.
    AtLeast(u32),
}

/// What a column's non-empty cells hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnKind {
    Number,
    /// Numbers formatted as a date, time, or both. Values are serial day numbers counted from
    /// 1899-12-30, as Sheets stores them.
    Date,
    Text,
    Bool,
    Mixed,
    Empty,
}

impl ColumnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnKind::Number => "number",
            ColumnKind::Date => "date",
            ColumnKind::Text => "text",
            ColumnKind::Bool => "bool",
            ColumnKind::Mixed => "mixed",
            ColumnKind::Empty => "empty",
        }
    }

    pub fn of<'a>(cells: impl IntoIterator<Item = &'a Cell>) -> Self {
        cells.into_iter().fold(ColumnKind::Empty, |kind, cell| {
            let this = match cell {
                Cell::Empty => return kind,
                Cell::Bool(_) => ColumnKind::Bool,
                Cell::Number(_) => ColumnKind::Number,
                Cell::Text(_) => ColumnKind::Text,
            };
            match kind {
                ColumnKind::Empty => this,
                k if k == this => k,
                _ => ColumnKind::Mixed,
            }
        })
    }
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum ParseError {
    #[error("not a spreadsheet URL, id, or alias: {0:?}")]
    SpreadsheetRef(String),
    #[error("invalid alias {0:?}: use 1-32 of a-z 0-9 _ -")]
    Alias(String),
    #[cfg(test)]
    #[error("bad A1 range {input:?}: {reason}")]
    A1 { input: String, reason: &'static str },
    #[error("rows must all have the same length")]
    Ragged,
    #[error("a block needs at least one row and one column")]
    EmptyBlock,
    #[error("block is larger than a sheet can hold")]
    BlockTooLarge,
    #[error("numbers must be finite")]
    NotFinite,
    #[error("not a formula: {0:?}. A formula starts with =")]
    Formula(String),
    #[error("malformed cursor; pass next_cursor back unchanged, or re-run without one")]
    Cursor,
    #[error("not a change id: {0:?}. Pass the change_id that propose_edit returned")]
    ChangeId(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcd";

    #[test]
    fn spreadsheet_ref_accepts_urls_ids_and_aliases() {
        let id = SpreadsheetRef::Id(SpreadsheetId::parse(ID).unwrap());
        for input in [
            ID.to_owned(),
            format!(" {ID} "),
            format!("https://docs.google.com/spreadsheets/d/{ID}"),
            format!("https://docs.google.com/spreadsheets/d/{ID}/edit#gid=0"),
            format!("https://docs.google.com/spreadsheets/d/{ID}/edit?usp=sharing"),
            format!("https://docs.google.com/spreadsheets/u/1/d/{ID}/edit"),
        ] {
            assert_eq!(SpreadsheetRef::parse(&input).unwrap(), id, "{input}");
        }
        assert_eq!(
            SpreadsheetRef::parse("budget").unwrap(),
            SpreadsheetRef::Alias(Alias::parse("budget").unwrap())
        );
    }

    #[test]
    fn spreadsheet_ref_rejects_what_could_change_the_request_path() {
        for input in [
            "",
            "Budget",
            "my sheet",
            &format!("{ID}/../x"),
            &format!("{ID}?alt=media"),
            &format!("https://evil.example/spreadsheets/d/{ID}"),
            &format!("https://docs.google.com/document/d/{ID}"),
            "https://docs.google.com/spreadsheets/d/short",
        ] {
            assert!(
                SpreadsheetRef::parse(input).is_err(),
                "{input:?} should be rejected"
            );
        }
    }

    #[test]
    fn block_is_rectangular_and_non_empty() {
        assert_eq!(Block::from_rows(vec![]), Err(ParseError::EmptyBlock));
        assert_eq!(Block::from_rows(vec![vec![]]), Err(ParseError::EmptyBlock));
        assert_eq!(
            Block::from_rows(vec![vec![1.0.into(), 2.0.into()], vec![3.0.into()]]),
            Err(ParseError::Ragged)
        );
        assert_eq!(
            Block::from_rows(vec![vec![f64::NAN.into()]]),
            Err(ParseError::NotFinite)
        );
        assert_eq!(
            Block::from_rows(vec![vec![f64::INFINITY.into()]]),
            Err(ParseError::NotFinite)
        );
        let b = Block::from_rows(vec![
            vec!["a".into(), Cell::Empty],
            vec![true.into(), 4.0.into()],
        ])
        .unwrap();
        assert_eq!((b.height(), b.width(), b.cell_count()), (2, 2, 4));
        assert_eq!(
            b.rows().nth(1).unwrap(),
            &[Cell::Bool(true), Cell::Number(4.0)]
        );
    }

    #[test]
    fn a_formula_starts_with_equals() {
        assert!(Formula::parse(" =SUM(A1:A3) ").is_ok());
        for bad in ["SUM(A1)", "=", "", "'=x"] {
            assert!(Formula::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn padded_fills_trimmed_rows_to_shape() {
        let shape = Rect::new(
            CellRef {
                row: Row(5),
                col: Col(5),
            },
            3,
            2,
        )
        .unwrap();
        let b = Block::padded(&[vec!["a".into()], vec![]], &shape);
        let rows: Vec<_> = b.rows().collect();
        assert_eq!(rows[0], &[Cell::from("a"), Cell::Empty]);
        assert_eq!(rows[2], &[Cell::Empty, Cell::Empty]);
    }

    #[test]
    fn rect_is_never_empty_and_never_overflows() {
        let a = CellRef {
            row: Row(0),
            col: Col(0),
        };
        assert_eq!(Rect::new(a, 0, 1), None);
        assert_eq!(Rect::new(a, 1, 0), None);
        assert_eq!(
            Rect::new(
                CellRef {
                    row: Row(u32::MAX),
                    col: Col(0)
                },
                1,
                1
            ),
            None
        );
        let r = Rect::new(
            CellRef {
                row: Row(1),
                col: Col(2),
            },
            3,
            4,
        )
        .unwrap();
        assert_eq!(
            r.bottom_right(),
            CellRef {
                row: Row(3),
                col: Col(5)
            }
        );
        assert!(GridSize { rows: 4, cols: 6 }.contains(&r));
        assert!(!GridSize { rows: 3, cols: 6 }.contains(&r));
    }

    #[test]
    fn column_kind_ignores_empties_and_reports_mixtures() {
        let kind = |cells: &[Cell]| ColumnKind::of(cells);
        assert_eq!(kind(&[]), ColumnKind::Empty);
        assert_eq!(
            kind(&[Cell::Empty, 1.0.into(), 2.0.into()]),
            ColumnKind::Number
        );
        assert_eq!(kind(&["a".into(), Cell::Empty]), ColumnKind::Text);
        assert_eq!(kind(&[true.into()]), ColumnKind::Bool);
        assert_eq!(kind(&["a".into(), 1.0.into()]), ColumnKind::Mixed);
    }

    #[test]
    fn header_cells_become_trimmed_names() {
        assert_eq!(
            ColumnName::from_header(&" Balance ".into()),
            Some(ColumnName::new("Balance"))
        );
        assert_eq!(
            ColumnName::from_header(&2024.0.into()),
            Some(ColumnName::new("2024"))
        );
        assert_eq!(ColumnName::from_header(&"  ".into()), None);
        assert_eq!(ColumnName::from_header(&Cell::Empty), None);
        assert!(ColumnName::new("balance ").matches("BALANCE"));
    }
}
