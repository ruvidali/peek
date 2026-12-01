//! The network seam: four operations, domain types in and out. `Sheets` is a concrete type
//! over a private enum, so no caller names a backend type parameter. It authorizes nothing
//! except the scope ceiling, which it checks before every write.

mod google;
#[cfg(test)]
pub use google::Sent;
#[cfg(any(test, feature = "demo"))]
pub mod memory;

use super::error::Error;
use super::model::{Block, Cell, Col, GridSize, Range, SpreadsheetId, TabId, TabTitle, WriteMode};
use crate::auth::{Scope, ServiceAccountEmail, TokenSource};
#[cfg(any(test, feature = "demo"))]
use std::sync::Arc;

#[derive(Debug)]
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

/// What a read returns for a formula cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Render {
    /// The computed value, unformatted: what queries filter and count.
    Values,
    /// The formula text itself, so an edit's before and after compare what a human typed.
    Formulas,
}

pub struct Sheets {
    inner: Inner,
    ceiling: Scope,
}

enum Inner {
    Google(Box<google::Google>),
    #[cfg(any(test, feature = "demo"))]
    Memory(Arc<memory::Book>),
}

impl Sheets {
    /// The ceiling is the token source's, so the scope check here and the mint refusal there
    /// can never disagree.
    pub fn google(tokens: TokenSource) -> Result<Self, Error> {
        let ceiling = tokens.ceiling();
        Ok(Sheets {
            inner: Inner::Google(Box::new(google::Google::new(tokens)?)),
            ceiling,
        })
    }

    #[cfg(test)]
    pub fn google_at(base: &str, tokens: TokenSource) -> Self {
        let ceiling = tokens.ceiling();
        Sheets {
            inner: Inner::Google(Box::new(google::Google::at(base, tokens))),
            ceiling,
        }
    }

    #[cfg(any(test, feature = "demo"))]
    pub fn memory(book: Arc<memory::Book>, ceiling: Scope) -> Self {
        Sheets {
            inner: Inner::Memory(book),
            ceiling,
        }
    }

    /// Every HTTP attempt sent to Google so far. Empty for a memory book, whose `calls` log
    /// stands in.
    #[cfg(test)]
    pub fn sent(&self) -> Vec<google::Sent> {
        match &self.inner {
            Inner::Google(google) => google.sent(),
            Inner::Memory(_) => Vec::new(),
        }
    }

    pub fn service_account(&self) -> &ServiceAccountEmail {
        match &self.inner {
            Inner::Google(google) => google.email(),
            #[cfg(any(test, feature = "demo"))]
            Inner::Memory(book) => book.email(),
        }
    }

    pub async fn meta(&self, id: &SpreadsheetId) -> Result<Meta, Error> {
        match &self.inner {
            Inner::Google(google) => google.meta(id).await,
            #[cfg(any(test, feature = "demo"))]
            Inner::Memory(book) => book.meta(id),
        }
    }

    /// One `values:batchGet`, so one quota unit however many ranges. Results are in request
    /// order. Every range must lie inside its tab's grid. No request when `ranges` is empty.
    pub async fn get(
        &self,
        id: &SpreadsheetId,
        ranges: &[Range],
        render: Render,
    ) -> Result<Vec<Values>, Error> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        match &self.inner {
            Inner::Google(google) => google.get(id, ranges, render).await,
            #[cfg(any(test, feature = "demo"))]
            Inner::Memory(book) => book.get(id, ranges),
        }
    }

    /// Per range, the columns where some cell carries a date, time, or date-time number
    /// format. Formats only, never values. No request when `ranges` is empty.
    pub async fn date_columns(
        &self,
        id: &SpreadsheetId,
        ranges: &[Range],
    ) -> Result<Vec<Vec<Col>>, Error> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        match &self.inner {
            Inner::Google(google) => google.date_columns(id, ranges).await,
            #[cfg(any(test, feature = "demo"))]
            Inner::Memory(book) => book.date_columns(id, ranges),
        }
    }

    /// Rows from the top of the ranges through the last row any of their cells fills. The
    /// ranges share a top row. Only the count crosses this seam, so the cells are never decoded
    /// into values, but Google still sends them: pass only ranges this principal may read. No
    /// request when `ranges` is empty.
    pub async fn extent(&self, id: &SpreadsheetId, ranges: &[Range]) -> Result<u32, Error> {
        if ranges.is_empty() {
            return Ok(0);
        }
        match &self.inner {
            Inner::Google(google) => google.extent(id, ranges).await,
            #[cfg(any(test, feature = "demo"))]
            Inner::Memory(book) => book.extent(id, ranges),
        }
    }

    /// `values.update` on exactly `range`, which has `block`'s shape. Idempotent, which is why
    /// appends are expressed through it.
    pub async fn put(
        &self,
        id: &SpreadsheetId,
        range: &Range,
        block: &Block,
        mode: WriteMode,
    ) -> Result<u32, Error> {
        if self.ceiling != Scope::ReadWrite {
            return Err(Error::ReadOnly);
        }
        match &self.inner {
            Inner::Google(google) => google.put(id, range, block, mode).await,
            #[cfg(any(test, feature = "demo"))]
            Inner::Memory(book) => book.put(id, range, block, mode),
        }
    }
}
