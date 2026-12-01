use super::gate::BlockReason;
use super::model::{Alias, ColumnName, GridSize, TabTitle};
use super::query::OpName;
use crate::auth::ServiceAccountEmail;
use crate::config::ConfigError;

/// Every variant renders to one line that names the fix, because the reader is often an agent
/// that can only act on what the message says.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "spreadsheet not shared with {email} (or it does not exist). Share it from the Sheets UI"
    )]
    NotShared { email: ServiceAccountEmail },
    /// Every agent miss reads the same, so an agent cannot probe which sheets exist.
    #[error(
        "spreadsheet not available: agents read only sheets the user registered with \
         `peek sheet add`, and list_spreadsheets shows them"
    )]
    Unavailable,
    #[error("no spreadsheet registered as \"{alias}\".{}", hint.closest_or_all("Registered", NOTHING_REGISTERED))]
    UnknownAlias { alias: Alias, hint: Hint },
    #[error("tab not found: \"{tab}\".{}", hint.closest_and_all("Tabs"))]
    TabNotFound { tab: TabTitle, hint: Hint },
    #[error("column not found: \"{column}\".{}", hint.closest_or_all("Columns", NO_HEADERS))]
    ColumnNotFound { column: ColumnName, hint: Hint },
    #[error("column blocked: \"{column}\" {}", reason.explain())]
    ColumnBlocked {
        column: ColumnName,
        reason: BlockReason,
    },
    #[error("filter on \"{column}\": op \"{}\" needs {expected}, got {got}", op.as_str())]
    FilterType {
        column: ColumnName,
        op: OpName,
        expected: &'static str,
        got: String,
    },
    #[error(
        "cursor expired: the tab or the query changed since this page was read. Re-run without cursor"
    )]
    CursorExpired,
    #[error(
        "too many groups: {groups} > {limit}. Group by fewer or coarser columns, or add a filter"
    )]
    TooManyGroups { groups: usize, limit: usize },
    #[error(
        "{range} reaches past the tab's grid of {} rows by {} columns. Add rows or columns in Sheets first",
        grid.rows,
        grid.cols
    )]
    OutsideGrid { range: String, grid: GridSize },
    #[error("this process holds a read-only scope and cannot write")]
    ReadOnly,
    #[error(transparent)]
    Config(#[from] ConfigError),
}

const NO_HEADERS: &str = "Row 1 of this tab has no headers.";
const NOTHING_REGISTERED: &str = "Nothing is registered yet; run `peek sheet add <url>`.";

/// The candidate closest to what was typed, plus every candidate.
#[derive(Clone, Debug, PartialEq)]
pub struct Hint {
    pub closest: Option<String>,
    pub all: Vec<String>,
}

impl Hint {
    pub fn new<'a>(typed: &str, candidates: impl IntoIterator<Item = &'a str>) -> Self {
        let typed = typed.trim().to_lowercase();
        let all: Vec<String> = candidates.into_iter().map(str::to_owned).collect();
        let budget = (typed.chars().count() + 2) / 4;
        let closest = all
            .iter()
            .map(|c| (strsim::damerau_levenshtein(&typed, &c.to_lowercase()), c))
            .min_by_key(|(distance, _)| *distance)
            .filter(|(distance, _)| *distance <= budget.max(1))
            .map(|(_, c)| c.clone());
        Hint { closest, all }
    }

    fn closest_or_all(&self, label: &str, when_empty: &str) -> String {
        match &self.closest {
            Some(c) => format!(" Did you mean \"{c}\"?"),
            None if self.all.is_empty() => format!(" {when_empty}"),
            None => format!(" {label}: {}", self.all.join(", ")),
        }
    }

    fn closest_and_all(&self, label: &str) -> String {
        let closest = self
            .closest
            .as_ref()
            .map(|c| format!(" Did you mean \"{c}\"?"));
        format!(
            "{} {label}: {}",
            closest.unwrap_or_default(),
            self.all.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_suggests_only_close_candidates() {
        let headers = ["Type", "Balance", "Status"];
        assert_eq!(
            Hint::new("balanse", headers).closest.as_deref(),
            Some("Balance")
        );
        assert_eq!(
            Hint::new("Stauts", headers).closest.as_deref(),
            Some("Status")
        );
        assert_eq!(Hint::new("Tel", headers).closest, None);
        assert_eq!(Hint::new("Region", headers).closest, None);
    }

    #[test]
    fn column_errors_read_as_one_actionable_line() {
        let not_found = |typed: &str| Error::ColumnNotFound {
            column: ColumnName::new(typed),
            hint: Hint::new(typed, ["Type", "Balance"]),
        };
        assert_eq!(
            not_found("balanse").to_string(),
            "column not found: \"balanse\". Did you mean \"Balance\"?"
        );
        assert_eq!(
            not_found("Region").to_string(),
            "column not found: \"Region\". Columns: Type, Balance"
        );
        let blocked = Error::ColumnBlocked {
            column: ColumnName::new("Email"),
            reason: BlockReason::ContactHeader,
        };
        assert_eq!(
            blocked.to_string(),
            "column blocked: \"Email\" holds contact data and is not available to agents"
        );
    }
}
