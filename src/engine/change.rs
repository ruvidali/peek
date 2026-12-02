//! Human writes as data. An `Edit` becomes a `Proposal` holding the exact before and after of
//! every target cell, and apply writes only while the target still holds `before`. Pure: the
//! facade does the reads and the write.

use super::digest::{self, Digest};
use super::model::{
    Block, Cell, CellRef, Col, Formula, Range, Row, SpreadsheetId, TabId, TabTitle, WriteMode,
};
use std::fmt;

#[derive(Clone, Debug)]
pub enum Edit {
    /// Write `values` with its top-left at `at`. Written RAW, so "=SUM(A1)" lands as text.
    Update {
        tab: TabTitle,
        at: CellRef,
        values: Block,
    },
    /// Write `rows` from column A of the first row below the data.
    Append { tab: TabTitle, rows: Block },
    /// One formula, written USER_ENTERED so Sheets evaluates it. Its own single-cell variant,
    /// so a raw value and a formula never share a write.
    Formula {
        tab: TabTitle,
        at: CellRef,
        formula: Formula,
    },
}

impl Edit {
    pub fn tab(&self) -> &TabTitle {
        match self {
            Edit::Update { tab, .. } | Edit::Append { tab, .. } | Edit::Formula { tab, .. } => tab,
        }
    }
}

/// Content-addressed: the same edit against the same cells always gets the same id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChangeId([u8; 16]);

impl fmt::Display for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&digest::hex(&self.0))
    }
}

/// A reviewable write. Fields are private and only `Proposal::new` builds one, so the id
/// always names exactly this target and these contents.
#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    id: ChangeId,
    spreadsheet: SpreadsheetId,
    tab_id: TabId,
    target: Range,
    before: Block,
    after: Block,
    mode: WriteMode,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellDiff {
    pub at: CellRef,
    pub before: Cell,
    pub after: Cell,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    /// The target still holds `before`.
    Write,
    /// The target already holds `after`, from an earlier apply or from someone else.
    AlreadyApplied,
    /// The target holds something else. Writing would clobber that change.
    Stale,
}

impl Proposal {
    /// `target` has `after`'s shape. `current` is what a formula-rendered read returned for it.
    pub fn new(
        spreadsheet: SpreadsheetId,
        tab_id: TabId,
        target: Range,
        current: &[Vec<Cell>],
        after: Block,
        mode: WriteMode,
    ) -> Self {
        let before = Block::padded(current, &target.rect);
        let mut d = Digest::new("peek change");
        let at = target.rect.top_left();
        d.bytes(spreadsheet.to_string().as_bytes())
            .u32(u32::from(mode == WriteMode::UserEntered))
            .u32(tab_id.0 as u32)
            .u32(at.row.0)
            .u32(at.col.0)
            .u32(target.rect.height())
            .u32(target.rect.width());
        for cell in before.rows().chain(after.rows()).flatten() {
            d.cell(cell);
        }
        Proposal {
            id: ChangeId(d.finish()),
            spreadsheet,
            tab_id,
            target,
            before,
            after,
            mode,
        }
    }

    pub fn id(&self) -> ChangeId {
        self.id
    }

    pub fn spreadsheet(&self) -> &SpreadsheetId {
        &self.spreadsheet
    }

    pub fn tab_id(&self) -> TabId {
        self.tab_id
    }

    pub fn target(&self) -> &Range {
        &self.target
    }

    pub fn after(&self) -> &Block {
        &self.after
    }

    pub fn mode(&self) -> WriteMode {
        self.mode
    }

    /// The cells whose value changes. Unchanged cells in the target are left out.
    pub fn diff(&self) -> Vec<CellDiff> {
        let origin = self.target.rect.top_left();
        let mut diff = Vec::new();
        for ((before, after), r) in self.before.rows().zip(self.after.rows()).zip(0..) {
            for ((b, a), c) in before.iter().zip(after).zip(0..) {
                if b != a {
                    let at = CellRef {
                        row: Row(origin.row.0 + r),
                        col: Col(origin.col.0 + c),
                    };
                    diff.push(CellDiff {
                        at,
                        before: b.clone(),
                        after: a.clone(),
                    });
                }
            }
        }
        diff
    }

    /// `after` is checked first, so an edit that changes nothing never writes.
    pub fn check(&self, current: &Block) -> Check {
        if *current == self.after {
            Check::AlreadyApplied
        } else if *current == self.before {
            Check::Write
        } else {
            Check::Stale
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::model::Rect;

    fn block(rows: &[&[f64]]) -> Block {
        Block::from_rows(
            rows.iter()
                .map(|r| r.iter().map(|&n| Cell::Number(n)).collect())
                .collect(),
        )
        .unwrap()
    }

    fn proposal(at: (u32, u32), current: &[&[f64]], after: &[&[f64]]) -> Proposal {
        let after = block(after);
        let at = CellRef {
            row: Row(at.0),
            col: Col(at.1),
        };
        let rect = Rect::new(at, after.height(), after.width()).unwrap();
        let current: Vec<Vec<Cell>> = current
            .iter()
            .map(|r| r.iter().map(|&n| Cell::Number(n)).collect())
            .collect();
        let id = SpreadsheetId::parse(crate::config::tests::ID).unwrap();
        Proposal::new(
            id,
            TabId(0),
            Range {
                tab: TabTitle::new("Orders"),
                rect,
            },
            &current,
            after,
            WriteMode::Raw,
        )
    }

    #[test]
    fn check_writes_only_over_the_cells_it_saw() {
        let p = proposal((1, 1), &[&[1.0, 2.0]], &[&[1.0, 5.0]]);
        assert_eq!(p.check(&block(&[&[1.0, 2.0]])), Check::Write);
        assert_eq!(p.check(&block(&[&[1.0, 5.0]])), Check::AlreadyApplied);
        assert_eq!(p.check(&block(&[&[1.0, 6.0]])), Check::Stale);
        let no_op = proposal((1, 1), &[&[3.0]], &[&[3.0]]);
        assert_eq!(no_op.check(&block(&[&[3.0]])), Check::AlreadyApplied);
    }

    #[test]
    fn change_ids_address_target_and_contents() {
        let base = proposal((1, 1), &[&[2.0]], &[&[5.0]]);
        assert_eq!(base.id(), proposal((1, 1), &[&[2.0]], &[&[5.0]]).id());
        for other in [
            proposal((1, 2), &[&[2.0]], &[&[5.0]]),
            proposal((1, 1), &[&[3.0]], &[&[5.0]]),
            proposal((1, 1), &[&[2.0]], &[&[6.0]]),
        ] {
            assert_ne!(base.id(), other.id());
        }
        let hex = base.id().to_string();
        assert!(
            hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "{hex}"
        );
    }

    #[test]
    fn diff_lists_changed_cells_at_sheet_positions() {
        let p = proposal((2, 1), &[&[1.0, 2.0], &[3.0]], &[&[1.0, 9.0], &[3.0, 4.0]]);
        let diff: Vec<_> = p
            .diff()
            .into_iter()
            .map(|d| (d.at.to_string(), d.before, d.after))
            .collect();
        assert_eq!(
            diff,
            [
                ("C3".to_owned(), Cell::Number(2.0), Cell::Number(9.0)),
                ("C4".to_owned(), Cell::Empty, Cell::Number(4.0))
            ]
        );
    }
}
