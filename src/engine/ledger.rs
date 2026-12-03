//! The channel between agents and the human who approves their proposals: a directory under
//! peek's state dir that `peek mcp`, `peek review`, and the TUI all read. Each fact is its own
//! file with one writer, written whole under a temporary name and hard-linked into place.
//! `link(2)` fails when the name exists, so every file that exists is complete and the first
//! writer wins.
//!
//! - `<id>.json` is the proposal, from the agent that proposed it. Content-addressed, so the
//!   same change proposed twice is one file.
//! - `<id>.decision.json` is approved or rejected, from the first human surface to decide.
//! - `<id>.outcome.json` is what applying it found, from a process that approved it.
//!
//! Whether a proposal is pending is derived from which files exist, never stored.

use super::change::{ChangeId, Proposal};
use crate::config::Home;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const DAY: i64 = 24 * 60 * 60;
/// An undecided proposal this old can no longer be approved.
pub const EXPIRES_AFTER: i64 = 7 * DAY;
/// Every file of a proposal this old is deleted, decided or not.
pub const KEPT_FOR: i64 = 14 * DAY;

/// Where one proposal is in its life. `Approved` means a human approved it and the write has
/// not been confirmed, as when the network failed mid-write. Approving again retries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Approved,
    Applied { cells: u32 },
    AlreadyApplied,
    Rejected,
    Stale,
    Expired,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Approved => "approved",
            Status::Applied { .. } => "applied",
            Status::AlreadyApplied => "already_applied",
            Status::Rejected => "rejected",
            Status::Stale => "stale",
            Status::Expired => "expired",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approved,
    Rejected,
}

/// What applying an approved proposal found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Applied { cells: u32 },
    AlreadyApplied,
    Stale,
}

/// One proposal and whatever humans have decided about it.
#[derive(Clone, Debug)]
pub struct Entry {
    pub proposal: Proposal,
    /// Unix seconds.
    pub proposed_at: i64,
    /// The `peek mcp` process that proposed it.
    pub pid: u32,
    decision: Option<Verdict>,
    outcome: Option<Outcome>,
}

impl Entry {
    /// `now` is Unix seconds.
    pub fn status(&self, now: i64) -> Status {
        match (self.decision, self.outcome) {
            (None, _) if now - self.proposed_at >= EXPIRES_AFTER => Status::Expired,
            (None, _) => Status::Pending,
            (Some(Verdict::Rejected), _) => Status::Rejected,
            (Some(Verdict::Approved), None) => Status::Approved,
            (Some(Verdict::Approved), Some(Outcome::Applied { cells })) => {
                Status::Applied { cells }
            }
            (Some(Verdict::Approved), Some(Outcome::AlreadyApplied)) => Status::AlreadyApplied,
            (Some(Verdict::Approved), Some(Outcome::Stale)) => Status::Stale,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Filed {
    proposed_at: i64,
    pid: u32,
    proposal: Proposal,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Decided {
    verdict: Verdict,
    at: i64,
    pid: u32,
}

#[derive(Serialize, Deserialize)]
struct Recorded {
    #[serde(flatten)]
    outcome: Outcome,
    at: i64,
}

pub struct Ledger {
    dir: PathBuf,
}

impl Ledger {
    /// Creates the directory at 0700 if it is missing. A directory other users can reach, or
    /// one another user owns, is refused: whoever writes it decides what a reviewer is shown.
    pub fn open(home: &Home) -> Result<Self, LedgerError> {
        let dir = home.proposals_dir();
        let io_err = |source| LedgerError::Io {
            path: dir.clone(),
            source,
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(io_err)?;
        let meta = fs::metadata(&dir).map_err(io_err)?;
        if meta.mode() & 0o077 != 0 || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(LedgerError::Insecure { path: dir });
        }
        Ok(Ledger { dir })
    }

    /// Saves `proposal` unless it is already saved, and returns it as saved. An identical
    /// proposal that expired undecided is replaced, so proposing it again starts it afresh.
    pub fn file(&self, proposal: &Proposal, now: i64) -> Result<Entry, LedgerError> {
        let id = proposal.id();
        let filed = Filed {
            proposed_at: now,
            pid: std::process::id(),
            proposal: proposal.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&filed).expect("proposals serialize");
        let path = self.path(id, "json");
        if !self.create(&path, &bytes)? {
            let existing = self.read(id)?.ok_or_else(|| LedgerError::Io {
                path: path.clone(),
                source: io::Error::from(io::ErrorKind::NotFound),
            })?;
            if existing.status(now) != Status::Expired {
                return Ok(existing);
            }
            remove(&path)?;
            self.create(&path, &bytes)?;
        }
        self.read(id)?.ok_or_else(|| LedgerError::Io {
            path,
            source: io::Error::from(io::ErrorKind::NotFound),
        })
    }

    pub fn get(&self, id: ChangeId) -> Result<Option<Entry>, LedgerError> {
        self.read(id)
    }

    /// Every saved proposal, oldest first, and those proposed in the same second in sheet
    /// order. A file that does not read back as the proposal its name says is an error naming
    /// it, so a changed file is never silently dropped from review.
    pub fn entries(&self) -> Result<Vec<Entry>, LedgerError> {
        let mut entries = Vec::new();
        for id in self.ids()? {
            if let Some(entry) = self.read(id)? {
                entries.push(entry);
            }
        }
        entries.sort_by_key(|e| {
            let at = e.proposal.target().rect.top_left();
            (e.proposed_at, e.proposal.tab_id().0, at.row, at.col)
        });
        Ok(entries)
    }

    /// Records `verdict` unless a human already decided, and returns the decision that stands.
    pub fn decide(&self, id: ChangeId, verdict: Verdict, now: i64) -> Result<Verdict, LedgerError> {
        let decided = Decided {
            verdict,
            at: now,
            pid: std::process::id(),
        };
        let path = self.path(id, "decision.json");
        if self.create(
            &path,
            &serde_json::to_vec(&decided).expect("decisions serialize"),
        )? {
            return Ok(verdict);
        }
        Ok(parse::<Decided>(&path)?.map_or(verdict, |d| d.verdict))
    }

    /// Records `outcome` unless one is recorded, and returns the outcome that stands.
    pub fn record(&self, id: ChangeId, outcome: Outcome, now: i64) -> Result<Outcome, LedgerError> {
        let recorded = Recorded { outcome, at: now };
        let path = self.path(id, "outcome.json");
        if self.create(
            &path,
            &serde_json::to_vec(&recorded).expect("outcomes serialize"),
        )? {
            return Ok(outcome);
        }
        Ok(parse::<Recorded>(&path)?.map_or(outcome, |r| r.outcome))
    }

    /// Deletes every file of the proposals older than `KEPT_FOR`, and temporary files a crash
    /// left behind. The proposal goes last, so a crash part-way never leaves a decision that
    /// a later proposal with the same id would inherit. A file that does not read back is left
    /// for review to name.
    pub fn prune(&self, now: i64) -> Result<(), LedgerError> {
        for id in self.ids()? {
            let old = matches!(self.read(id), Ok(Some(e)) if now - e.proposed_at >= KEPT_FOR);
            if old {
                for ext in ["outcome.json", "decision.json", "json"] {
                    remove(&self.path(id, ext))?;
                }
            }
        }
        for name in self.names()? {
            let path = self.dir.join(&name);
            let modified = fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if name.starts_with('.') && modified.is_some_and(|age| age.as_secs() >= DAY as u64) {
                remove(&path)?;
            }
        }
        Ok(())
    }

    fn read(&self, id: ChangeId) -> Result<Option<Entry>, LedgerError> {
        let Some(filed) = parse::<Filed>(&self.path(id, "json"))? else {
            return Ok(None);
        };
        if filed.proposal.id() != id {
            return Err(LedgerError::Misnamed {
                path: self.path(id, "json"),
            });
        }
        let decision = parse::<Decided>(&self.path(id, "decision.json"))?.map(|d| d.verdict);
        let outcome = parse::<Recorded>(&self.path(id, "outcome.json"))?.map(|r| r.outcome);
        Ok(Some(Entry {
            proposal: filed.proposal,
            proposed_at: filed.proposed_at,
            pid: filed.pid,
            decision,
            outcome,
        }))
    }

    fn ids(&self) -> Result<Vec<ChangeId>, LedgerError> {
        Ok(self
            .names()?
            .iter()
            .filter_map(|name| name.strip_suffix(".json"))
            .filter_map(|stem| ChangeId::parse(stem).ok())
            .collect())
    }

    fn names(&self) -> Result<Vec<String>, LedgerError> {
        let io_err = |source| LedgerError::Io {
            path: self.dir.clone(),
            source,
        };
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(io_err)? {
            if let Ok(name) = entry.map_err(io_err)?.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn path(&self, id: ChangeId, ext: &str) -> PathBuf {
        self.dir.join(format!("{id}.{ext}"))
    }

    /// False when `path` already exists, in which case it is left as it was.
    fn create(&self, path: &Path, bytes: &[u8]) -> Result<bool, LedgerError> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let tmp = self.dir.join(format!(
            ".{name}.{}.{:08x}.tmp",
            std::process::id(),
            fastrand::u32(..)
        ));
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(bytes)?;
                f.sync_all()
            })
            .and_then(|()| match fs::hard_link(&tmp, path) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e),
            });
        let _ = fs::remove_file(&tmp);
        written.map_err(|source| LedgerError::Io {
            path: path.to_owned(),
            source,
        })
    }
}

/// `None` when the file does not exist.
fn parse<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, LedgerError> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(LedgerError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    serde_json::from_slice(&text)
        .map(Some)
        .map_err(|e| LedgerError::Unreadable {
            path: path.to_owned(),
            message: e.to_string(),
        })
}

fn remove(path: &Path) -> Result<(), LedgerError> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(LedgerError::Io {
            path: path.to_owned(),
            source: e,
        }),
        _ => Ok(()),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error(
        "{} is open to other users or owned by someone else; run `chmod 700` on it",
        path.display()
    )]
    Insecure { path: PathBuf },
    #[error("{}: {message}. Delete the file to drop the proposal", path.display())]
    Unreadable { path: PathBuf, message: String },
    #[error("{} holds another proposal than its name says. Delete the file", path.display())]
    Misnamed { path: PathBuf },
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::change::Origin;
    use crate::engine::model::{
        Block, Cell, CellRef, Col, Range, Rect, Row, SpreadsheetId, TabId, TabTitle, WriteMode,
    };
    use std::os::unix::fs::PermissionsExt;

    const NOW: i64 = 1_800_000_000;

    fn proposal(value: f64) -> Proposal {
        let at = CellRef {
            row: Row(1),
            col: Col(1),
        };
        let target = Range {
            tab: TabTitle::new("Accounts"),
            rect: Rect::new(at, 1, 1).unwrap(),
        };
        let after = Block::from_rows(vec![vec![Cell::Number(value)]]).unwrap();
        let origin = Origin::Agent {
            note: Some("why".to_owned()),
            client: None,
        };
        let id = SpreadsheetId::parse(crate::config::tests::ID).unwrap();
        Proposal::new(id, TabId(0), target, &[], after, WriteMode::Raw, origin)
    }

    fn ledger() -> (tempfile::TempDir, Ledger) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&Home::at(dir.path())).unwrap();
        (dir, ledger)
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_filed_proposal_is_pending_until_decided_and_private_to_its_owner() {
        let (dir, ledger) = ledger();
        let p = proposal(5.0);
        let entry = ledger.file(&p, NOW).unwrap();
        assert_eq!(entry.proposal, p);
        assert_eq!(entry.status(NOW), Status::Pending);
        let proposals = dir.path().join("proposals");
        assert_eq!(mode(&proposals), 0o700);
        assert_eq!(mode(&proposals.join(format!("{}.json", p.id()))), 0o600);
        let names: Vec<String> = ledger.names().unwrap();
        assert_eq!(
            names,
            [format!("{}.json", p.id())],
            "no temporary file is left"
        );
    }

    #[test]
    fn filing_the_same_change_twice_keeps_the_first() {
        let (_dir, ledger) = ledger();
        let p = proposal(5.0);
        ledger.file(&p, NOW).unwrap();
        let again = ledger.file(&p, NOW + 60).unwrap();
        assert_eq!(again.proposed_at, NOW, "the first filing stands");
        assert_eq!(ledger.entries().unwrap().len(), 1);
    }

    #[test]
    fn the_first_decision_wins_and_later_ones_read_it() {
        let (_dir, ledger) = ledger();
        let p = proposal(5.0);
        ledger.file(&p, NOW).unwrap();
        assert_eq!(
            ledger.decide(p.id(), Verdict::Rejected, NOW).unwrap(),
            Verdict::Rejected
        );
        assert_eq!(
            ledger.decide(p.id(), Verdict::Approved, NOW).unwrap(),
            Verdict::Rejected,
            "a second surface's approval loses to the first rejection"
        );
        let entry = ledger.get(p.id()).unwrap().unwrap();
        assert_eq!(entry.status(NOW), Status::Rejected);
    }

    #[test]
    fn an_approval_waits_for_its_outcome_and_the_first_outcome_stands() {
        let (_dir, ledger) = ledger();
        let p = proposal(5.0);
        ledger.file(&p, NOW).unwrap();
        ledger.decide(p.id(), Verdict::Approved, NOW).unwrap();
        let status = |l: &Ledger| l.get(p.id()).unwrap().unwrap().status(NOW);
        assert_eq!(status(&ledger), Status::Approved);
        let applied = Outcome::Applied { cells: 1 };
        assert_eq!(ledger.record(p.id(), applied, NOW).unwrap(), applied);
        assert_eq!(
            ledger.record(p.id(), Outcome::AlreadyApplied, NOW).unwrap(),
            applied
        );
        assert_eq!(status(&ledger), Status::Applied { cells: 1 });
    }

    #[test]
    fn undecided_proposals_expire_and_old_files_are_deleted() {
        let (_dir, ledger) = ledger();
        let (waiting, decided) = (proposal(5.0), proposal(6.0));
        ledger.file(&waiting, NOW).unwrap();
        ledger.file(&decided, NOW).unwrap();
        ledger.decide(decided.id(), Verdict::Rejected, NOW).unwrap();
        let status = |p: &Proposal, now| ledger.get(p.id()).unwrap().unwrap().status(now);
        assert_eq!(status(&waiting, NOW + EXPIRES_AFTER - 1), Status::Pending);
        assert_eq!(status(&waiting, NOW + EXPIRES_AFTER), Status::Expired);
        assert_eq!(status(&decided, NOW + EXPIRES_AFTER), Status::Rejected);

        let refiled = ledger.file(&waiting, NOW + EXPIRES_AFTER).unwrap();
        assert_eq!(
            refiled.status(NOW + EXPIRES_AFTER),
            Status::Pending,
            "proposing an expired change again starts it afresh"
        );
        ledger.prune(NOW + KEPT_FOR - 1).unwrap();
        assert_eq!(ledger.entries().unwrap().len(), 2);
        ledger.prune(NOW + KEPT_FOR).unwrap();
        assert!(ledger.get(decided.id()).unwrap().is_none());
        assert!(ledger.get(waiting.id()).unwrap().is_some(), "refiled later");
        assert_eq!(
            ledger.names().unwrap(),
            [format!("{}.json", waiting.id())],
            "the decision went with its proposal"
        );
    }

    #[test]
    fn a_changed_or_misnamed_file_is_an_error_naming_it() {
        let (_dir, ledger) = ledger();
        let p = proposal(5.0);
        ledger.file(&p, NOW).unwrap();
        let path = ledger.path(p.id(), "json");
        let text = fs::read_to_string(&path).unwrap().replace("5.0", "500.0");
        fs::write(&path, text).unwrap();
        let err = ledger.entries().unwrap_err().to_string();
        assert!(
            err.contains(&p.id().to_string()) && err.contains("do not match"),
            "{err}"
        );

        let other = proposal(7.0);
        let filed = serde_json::to_vec(&Filed {
            proposed_at: NOW,
            pid: 1,
            proposal: other,
        })
        .unwrap();
        fs::write(&path, filed).unwrap();
        assert!(matches!(
            ledger.get(p.id()),
            Err(LedgerError::Misnamed { .. })
        ));
    }

    #[test]
    fn a_ledger_other_users_can_reach_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path());
        Ledger::open(&home).unwrap();
        let proposals = dir.path().join("proposals");
        fs::set_permissions(&proposals, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            Ledger::open(&home),
            Err(LedgerError::Insecure { .. })
        ));
    }
}
