//! Loaded tab snapshots, kept for 30 seconds so paging and repeated counts reuse one load.
//! Keyed by the exact columns loaded, and dropped for a tab whenever peek writes to it, so
//! only edits made elsewhere, such as in the browser, can be up to 30 seconds stale.

use super::gate::AllowedColumn;
use super::model::{SpreadsheetId, TabId};
use super::query::TabSnapshot;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct SnapshotCache {
    entries: Mutex<HashMap<Key, (Instant, Arc<TabSnapshot>)>>,
}

#[derive(PartialEq, Eq, Hash)]
struct Key {
    sheet: SpreadsheetId,
    tab: TabId,
    columns: Vec<AllowedColumn>,
}

impl Key {
    /// Column order is the plan's first-use order, which does not change what is loaded.
    fn new(sheet: &SpreadsheetId, tab: TabId, columns: &[AllowedColumn]) -> Self {
        let mut columns = columns.to_vec();
        columns.sort_by_key(|c| c.col());
        Key {
            sheet: sheet.clone(),
            tab,
            columns,
        }
    }
}

impl SnapshotCache {
    pub fn get(
        &self,
        sheet: &SpreadsheetId,
        tab: TabId,
        columns: &[AllowedColumn],
    ) -> Option<Arc<TabSnapshot>> {
        let entries = self.entries.lock().expect("snapshot cache lock");
        let (loaded, snapshot) = entries.get(&Key::new(sheet, tab, columns))?;
        (loaded.elapsed() < TTL).then(|| snapshot.clone())
    }

    pub fn put(
        &self,
        sheet: &SpreadsheetId,
        tab: TabId,
        columns: &[AllowedColumn],
        snapshot: Arc<TabSnapshot>,
    ) {
        let mut entries = self.entries.lock().expect("snapshot cache lock");
        entries.retain(|_, (loaded, _)| loaded.elapsed() < TTL);
        entries.insert(Key::new(sheet, tab, columns), (Instant::now(), snapshot));
    }

    pub fn drop_tab(&self, sheet: &SpreadsheetId, tab: TabId) {
        let mut entries = self.entries.lock().expect("snapshot cache lock");
        entries.retain(|key, _| !(key.sheet == *sheet && key.tab == tab));
    }
}
