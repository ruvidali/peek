//! One JSON line per agent read or proposal, human write or review, and registry change,
//! appended to `audit.jsonl` in peek's state directory. Lines name sheets, tabs, columns,
//! changes, and counts, never cell values or an agent's note, so the log never becomes a second
//! copy of the data. Each line is one `write(2)` to a file
//! opened with `O_APPEND`, so concurrent peek processes never interleave inside a line.

use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Who {
    Agent,
    Human,
}

#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event<'a> {
    Describe {
        sheet: &'a str,
        tabs: usize,
    },
    /// `rows` is how many rows matched the filters. `returned` is how many this page sent back;
    /// a count returns none.
    Query {
        sheet: &'a str,
        tab: &'a str,
        columns: Vec<&'a str>,
        rows: u32,
        returned: u32,
    },
    /// Written before the write is sent. A write whose line fails to persist is not sent.
    Write {
        sheet: &'a str,
        range: &'a str,
        change: &'a str,
        cells: usize,
        formula: bool,
    },
    /// An agent's proposal, saved for a human to review. Nothing is written to the sheet.
    Propose {
        sheet: &'a str,
        range: &'a str,
        change: &'a str,
        cells: usize,
    },
    /// An agent asked what became of its proposal.
    Track {
        sheet: &'a str,
        change: &'a str,
        status: &'a str,
    },
    /// A human approved or rejected an agent's proposal.
    Decide {
        sheet: &'a str,
        change: &'a str,
        verdict: &'a str,
    },
    /// What applying an approved proposal found.
    Outcome {
        sheet: &'a str,
        change: &'a str,
        status: &'a str,
    },
    Registry {
        action: &'a str,
        alias: &'a str,
        column: Option<&'a str>,
    },
    Grant {
        alias: &'a str,
        agent: &'a str,
    },
}

#[derive(Serialize)]
struct Line<'a> {
    ts: String,
    pid: u32,
    who: Who,
    #[serde(flatten)]
    event: Event<'a>,
}

pub fn record(path: &Path, who: Who, event: Event<'_>) -> Result<(), AuditError> {
    let ts = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();
    let line = Line {
        ts,
        pid: std::process::id(),
        who,
        event,
    };
    let mut bytes = serde_json::to_vec(&line).expect("audit lines serialize");
    bytes.push(b'\n');
    append(path, &bytes).map_err(|source| AuditError {
        path: path.to_owned(),
        source,
    })
}

fn append(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.mode() & 0o077 != 0 || meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the log is open to other users or owned by someone else; run `chmod 600` on it",
        ));
    }
    file.write_all(bytes)
}

#[derive(Debug, thiserror::Error)]
#[error("could not write the audit log at {}: {source}. The call was refused", path.display())]
pub struct AuditError {
    path: PathBuf,
    source: io::Error,
}
