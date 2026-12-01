//! What peek read from each spreadsheet in the last 30 seconds. Google allows about 60 read
//! requests a minute, and an agent asks many small questions of one sheet, so a call reuses
//! what earlier calls read: the described workbook, each tab's gate and data extent, and the
//! loaded columns. Everything cached for a sheet is dropped whenever peek writes to it, so
//! only edits made elsewhere, such as in the browser, can be up to 30 seconds stale.

use super::gate::{AllowedColumn, ColumnGate};
use super::model::{RowCount, SpreadsheetId, TabId};
use super::query::TabSnapshot;
use super::{TabMeta, Workbook};
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Cache {
    pub workbooks: Ttl<SpreadsheetId, Workbook>,
    pub layouts: Ttl<SpreadsheetId, Arc<Layout>>,
    /// Data rows through the last one any column this principal may read fills: exact once a
    /// query has probed, at least `SCAN_ROWS` when describe's scan ran out first.
    pub extents: Ttl<(SpreadsheetId, TabId), RowCount>,
    pub snapshots: Ttl<SnapshotKey, Arc<TabSnapshot>>,
}

/// A spreadsheet's tabs, each with the gate this principal resolves its column names through.
pub struct Layout {
    pub title: String,
    pub tabs: Vec<Tab>,
}

pub struct Tab {
    pub meta: TabMeta,
    pub gate: ColumnGate,
}

/// The exact columns loaded. Their order is the plan's first-use order, which does not change
/// what is loaded, so they are sorted.
#[derive(PartialEq, Eq, Hash)]
pub struct SnapshotKey {
    sheet: SpreadsheetId,
    tab: TabId,
    columns: Vec<AllowedColumn>,
}

impl SnapshotKey {
    pub fn new(sheet: &SpreadsheetId, tab: TabId, columns: &[AllowedColumn]) -> Self {
        let mut columns = columns.to_vec();
        columns.sort_by_key(|c| c.col());
        SnapshotKey {
            sheet: sheet.clone(),
            tab,
            columns,
        }
    }
}

impl Cache {
    pub fn drop_sheet(&self, sheet: &SpreadsheetId) {
        self.workbooks.retain(|id| id != sheet);
        self.layouts.retain(|id| id != sheet);
        self.extents.retain(|(id, _)| id != sheet);
        self.snapshots.retain(|key| key.sheet != *sheet);
    }
}

/// Values kept for 30 seconds from when they were put.
pub struct Ttl<K, V> {
    entries: Mutex<HashMap<K, (Instant, V)>>,
}

impl<K, V> Default for Ttl<K, V> {
    fn default() -> Self {
        Ttl {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash, V: Clone> Ttl<K, V> {
    pub fn get(&self, key: &K) -> Option<V> {
        let entries = self.entries.lock().expect("cache lock");
        let (put, value) = entries.get(key)?;
        (put.elapsed() < TTL).then(|| value.clone())
    }

    pub fn put(&self, key: K, value: V) {
        let mut entries = self.entries.lock().expect("cache lock");
        entries.retain(|_, (put, _)| put.elapsed() < TTL);
        entries.insert(key, (Instant::now(), value));
    }

    fn retain(&self, keep: impl Fn(&K) -> bool) {
        let mut entries = self.entries.lock().expect("cache lock");
        entries.retain(|key, _| keep(key));
    }
}
