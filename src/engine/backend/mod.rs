//! The network seam: three operations, domain types in and out. `Sheets` is a concrete type
//! over a private enum, so no caller names a backend type parameter. It authorizes nothing
//! except the scope ceiling, which it checks before every write.

pub mod memory;

use super::error::Error;
use super::model::{Block, Cell, GridSize, Range, SpreadsheetId, TabId, TabTitle};
use crate::auth::{Scope, ServiceAccountEmail};
use std::sync::Arc;

pub struct Meta {
    pub title: String,
    pub tabs: Vec<TabMeta>,
}

#[derive(Clone, Debug)]
pub struct TabMeta {
    pub id: TabId,
    pub title: TabTitle,
    pub index: u32,
    pub grid: GridSize,
}

/// One range's values as Google returns them: rows from the range's top-left, with trailing
/// empty rows and each row's trailing empty cells left out.
pub type Values = Vec<Vec<Cell>>;

pub struct Sheets {
    inner: Inner,
    ceiling: Scope,
}

enum Inner {
    Memory(Arc<memory::Book>),
}

impl Sheets {
    pub fn memory(book: Arc<memory::Book>, ceiling: Scope) -> Self {
        Sheets {
            inner: Inner::Memory(book),
            ceiling,
        }
    }

    pub fn service_account(&self) -> &ServiceAccountEmail {
        match &self.inner {
            Inner::Memory(book) => book.email(),
        }
    }

    pub async fn meta(&self, id: &SpreadsheetId) -> Result<Meta, Error> {
        match &self.inner {
            Inner::Memory(book) => book.meta(id),
        }
    }

    /// One `values:batchGet`, so one quota unit however many ranges. Results are in request
    /// order. Every range must lie inside its tab's grid.
    pub async fn get(&self, id: &SpreadsheetId, ranges: &[Range]) -> Result<Vec<Values>, Error> {
        match &self.inner {
            Inner::Memory(book) => book.get(id, ranges),
        }
    }

    /// Rows from the top of `range` through the last row any of its cells fills. Only the
    /// count crosses this seam, so the cells it covers are never decoded into values.
    pub async fn extent(&self, id: &SpreadsheetId, range: &Range) -> Result<u32, Error> {
        match &self.inner {
            Inner::Memory(book) => book.extent(id, range),
        }
    }

    /// `values.update` with `valueInputOption=RAW` on exactly `range`, which has `block`'s
    /// shape. Idempotent, which is why appends are expressed through it.
    pub async fn put(
        &self,
        id: &SpreadsheetId,
        range: &Range,
        block: &Block,
    ) -> Result<u32, Error> {
        if self.ceiling != Scope::ReadWrite {
            return Err(Error::ReadOnly);
        }
        match &self.inner {
            Inner::Memory(book) => book.put(id, range, block),
        }
    }
}
