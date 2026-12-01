//! Which columns an agent may name. `AllowedColumn` has private fields and only this module
//! builds one, and every query path takes `AllowedColumn`, so a blocked column cannot be
//! selected, filtered on, or grouped by. Filtering and grouping are closed too, because
//! `count(filters: [Email eq x])` would otherwise be an oracle for contact data.

use super::error::{Error, Hint};
use super::model::{Cell, Col, ColumnName};
use crate::config::SheetEntry;

/// The sniff reads at most this many non-empty cells per column.
pub const SNIFF_CELLS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockReason {
    ContactHeader,
    EmailValues,
    Configured,
}

impl BlockReason {
    pub fn explain(self) -> &'static str {
        match self {
            BlockReason::ContactHeader | BlockReason::EmailValues => {
                "holds contact data and is not available to agents"
            }
            BlockReason::Configured => "is blocked for agents in this sheet's config",
        }
    }
}

#[derive(Clone, Debug)]
pub struct GatedColumn {
    pub name: ColumnName,
    pub col: Col,
    pub blocked: Option<BlockReason>,
}

/// A column the gate cleared for this principal.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AllowedColumn {
    name: ColumnName,
    col: Col,
}

impl AllowedColumn {
    pub fn name(&self) -> &ColumnName {
        &self.name
    }

    pub fn col(&self) -> Col {
        self.col
    }
}

/// One tab's named columns, each either allowed or blocked. Blank headers name nothing, so
/// their columns cannot be reached at all.
pub struct ColumnGate {
    columns: Vec<GatedColumn>,
}

impl ColumnGate {
    /// `sample` is the data rows below the header, in sheet order, for the email sniff.
    /// `sheet` is the registry entry, whose column lists override the built-in rules. An
    /// unregistered sheet has none.
    pub fn for_agent(header: &[Cell], sample: &[Vec<Cell>], sheet: Option<&SheetEntry>) -> Self {
        let lists = |pick: fn(&SheetEntry) -> &[ColumnName]| sheet.map_or(&[][..], pick);
        let (blocked, unblocked) = (
            lists(|s| &s.blocked_columns),
            lists(|s| &s.unblocked_columns),
        );
        Self::build(header, |name, col| {
            let listed = |list: &[ColumnName]| list.iter().any(|n| n.matches(name.as_str()));
            if listed(blocked) {
                Some(BlockReason::Configured)
            } else if listed(unblocked) {
                None
            } else if is_contact_header(name.as_str()) {
                Some(BlockReason::ContactHeader)
            } else if has_email_values(sample, col) {
                Some(BlockReason::EmailValues)
            } else {
                None
            }
        })
    }

    pub fn for_human(header: &[Cell]) -> Self {
        Self::build(header, |_, _| None)
    }

    fn build(header: &[Cell], block: impl Fn(&ColumnName, Col) -> Option<BlockReason>) -> Self {
        let columns = header
            .iter()
            .zip(0..)
            .filter_map(|(cell, i)| {
                let name = ColumnName::from_header(cell)?;
                let col = Col(i);
                Some(GatedColumn {
                    blocked: block(&name, col),
                    name,
                    col,
                })
            })
            .collect();
        ColumnGate { columns }
    }

    /// The leftmost column with this header, compared case-insensitively.
    pub fn resolve(&self, name: &ColumnName) -> Result<AllowedColumn, Error> {
        let Some(column) = self.columns.iter().find(|c| c.name.matches(name.as_str())) else {
            let hint = Hint::new(name.as_str(), self.columns.iter().map(|c| c.name.as_str()));
            return Err(Error::ColumnNotFound {
                column: name.clone(),
                hint,
            });
        };
        match column.blocked {
            Some(reason) => Err(Error::ColumnBlocked {
                column: column.name.clone(),
                reason,
            }),
            None => Ok(AllowedColumn {
                name: column.name.clone(),
                col: column.col,
            }),
        }
    }

    pub fn allowed(&self) -> impl Iterator<Item = AllowedColumn> + '_ {
        self.columns
            .iter()
            .filter(|c| c.blocked.is_none())
            .map(|c| AllowedColumn {
                name: c.name.clone(),
                col: c.col,
            })
    }

    pub fn columns(&self) -> &[GatedColumn] {
        &self.columns
    }
}

#[derive(Clone, Copy)]
enum Pattern {
    Word(&'static str),
    Prefix(&'static str),
    Suffix(&'static str),
}

/// Matched against each word of a header and each adjacent pair joined, so "E-mail",
/// "Post Code" and "WhatsApp" match while "Cellar" and "Hotel" do not.
const CONTACT_PATTERNS: &[Pattern] = &[
    Pattern::Prefix("email"),
    Pattern::Suffix("phone"),
    Pattern::Prefix("mobile"),
    Pattern::Word("cell"),
    Pattern::Word("tel"),
    Pattern::Word("fax"),
    Pattern::Prefix("whatsapp"),
    Pattern::Prefix("address"),
    Pattern::Prefix("street"),
    Pattern::Word("postcode"),
    Pattern::Word("postalcode"),
    Pattern::Word("zip"),
    Pattern::Word("zipcode"),
    Pattern::Word("contact"),
];

impl Pattern {
    fn matches(self, word: &str) -> bool {
        let mut singulars = [word.strip_suffix("es"), word.strip_suffix('s'), Some(word)]
            .into_iter()
            .flatten();
        match self {
            Pattern::Word(p) => singulars.any(|w| w == p),
            Pattern::Prefix(p) => word.starts_with(p),
            Pattern::Suffix(p) => singulars.any(|w| w.ends_with(p)),
        }
    }
}

fn is_contact_header(header: &str) -> bool {
    let words = words(header);
    let pairs = words.windows(2).map(|pair| pair.concat());
    words
        .iter()
        .cloned()
        .chain(pairs)
        .any(|w| CONTACT_PATTERNS.iter().any(|p| p.matches(&w)))
}

/// Lowercase words, split at non-alphanumerics, camelCase humps, and letter-digit edges.
fn words(header: &str) -> Vec<String> {
    let chars: Vec<char> = header.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            words.extend((!word.is_empty()).then(|| std::mem::take(&mut word)));
            continue;
        }
        let prev = i
            .checked_sub(1)
            .map(|j| chars[j])
            .filter(|p| p.is_alphanumeric());
        let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
        let boundary = prev.is_some_and(|p| {
            (p.is_lowercase() && c.is_uppercase())
                || (p.is_uppercase() && c.is_uppercase() && next_lower)
                || p.is_alphabetic() != c.is_alphabetic()
        });
        if boundary {
            words.push(std::mem::take(&mut word));
        }
        word.extend(c.to_lowercase());
    }
    words.extend((!word.is_empty()).then_some(word));
    words
}

fn has_email_values(sample: &[Vec<Cell>], col: Col) -> bool {
    sample
        .iter()
        .filter_map(|row| row.get(col.0 as usize))
        .filter(|cell| !cell.is_empty())
        .take(SNIFF_CELLS)
        .any(|cell| matches!(cell, Cell::Text(t) if is_email(t)))
}

fn is_email(s: &str) -> bool {
    let s = s.trim();
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    let Some((host, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    !local.is_empty()
        && !host.is_empty()
        && !domain.contains('@')
        && tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic())
        && !s.chars().any(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Grant;
    use crate::engine::model::{Alias, SpreadsheetId};

    fn sheet(blocked: &[&str], unblocked: &[&str]) -> SheetEntry {
        SheetEntry {
            alias: Alias::parse("accounts").unwrap(),
            id: SpreadsheetId::parse(crate::config::tests::ID).unwrap(),
            agent: Grant::Read,
            blocked_columns: blocked.iter().copied().map(ColumnName::new).collect(),
            unblocked_columns: unblocked.iter().copied().map(ColumnName::new).collect(),
        }
    }

    fn header(names: &[&str]) -> Vec<Cell> {
        names.iter().map(|&n| Cell::from(n)).collect()
    }

    fn agent_gate(names: &[&str], sample: &[Vec<Cell>], rules: &SheetEntry) -> ColumnGate {
        ColumnGate::for_agent(&header(names), sample, Some(rules))
    }

    fn blocked(name: &str) -> Option<BlockReason> {
        agent_gate(&[name], &[], &sheet(&[], &[])).columns()[0].blocked
    }

    #[test]
    fn contact_headers_are_blocked_by_word_not_by_substring() {
        for name in [
            "Email",
            "E-mail",
            "e_mail",
            "EmailAddress",
            "Email Address",
            "eMail",
            "HTMLEmail",
            "Emails",
            "Phone",
            "Telephone",
            "Phone 2",
            "Phone2",
            "PhoneNumber",
            "Phones",
            "Mobile",
            "Mobile No",
            "MobileNo",
            "MOBILE NO",
            "MOBILENO",
            "Cell",
            "Cell phone",
            "Cellphone",
            "Tel",
            "Tel.",
            "Tel No",
            "Fax",
            "WhatsApp",
            "Whatsapp",
            "Address",
            "Home address",
            "Addresses",
            "IP Address",
            "Street",
            "Street Name",
            "Postcode",
            "Post Code",
            "Postal code",
            "ZIP",
            "Zip code",
            "Zipcode",
            "Contact",
            "Contact Status",
            "Contacts",
        ] {
            assert_eq!(
                blocked(name),
                Some(BlockReason::ContactHeader),
                "{name:?} should be blocked"
            );
        }
        for name in [
            "Cellar",
            "Hotel",
            "Telegram",
            "Telemetry",
            "Balance",
            "Status",
            "Type",
            "Name",
            "First name",
            "Customer",
            "Account",
            "Notes",
            "Mail",
            "Zipper",
            "Contacted",
            "Faxed",
            "Col F",
        ] {
            assert_eq!(blocked(name), None, "{name:?} should be allowed");
        }
    }

    #[test]
    fn email_values_block_a_column_with_a_bland_header() {
        let rows = |cells: &[&str]| {
            cells
                .iter()
                .map(|&c| vec![Cell::from("x"), Cell::from(c)])
                .collect::<Vec<_>>()
        };
        let gate = |sample: &[Vec<Cell>]| agent_gate(&["Notes", "Col F"], sample, &sheet(&[], &[]));
        let emails = gate(&rows(&["ann@example.com", "", "bo@example.co.uk"]));
        assert_eq!(emails.columns()[1].blocked, Some(BlockReason::EmailValues));
        assert_eq!(emails.columns()[0].blocked, None);
        let prose = gate(&rows(&[
            "call bob@example.com later",
            "a@b",
            "@example.com",
            "x@y.c",
            "a b@c.de",
        ]));
        assert_eq!(prose.columns()[1].blocked, None);
    }

    #[test]
    fn sniff_reads_the_first_200_non_empty_cells() {
        let column = |email_at: usize| {
            let mut cells: Vec<Vec<Cell>> = (0..300).map(|_| vec![Cell::from("plain")]).collect();
            cells.insert(5, vec![Cell::Empty]);
            cells[email_at] = vec![Cell::from("ann@example.com")];
            agent_gate(&["Col F"], &cells, &sheet(&[], &[])).columns()[0].blocked
        };
        assert_eq!(
            column(200),
            Some(BlockReason::EmailValues),
            "200th non-empty cell is sniffed"
        );
        assert_eq!(column(201), None, "201st non-empty cell is past the sniff");
    }

    #[test]
    fn config_lists_block_and_unblock_by_name() {
        let names = ["Name", "Contact Status", "Col F", "Email"];
        let sample = vec![vec![
            Cell::from("Ann"),
            Cell::from("open"),
            Cell::from("ann@example.com"),
            Cell::Empty,
        ]];
        let rules = sheet(&["name", "Email"], &["contact status", "COL F", "Email"]);
        let gate = agent_gate(&names, &sample, &rules);
        let reasons: Vec<_> = gate.columns().iter().map(|c| c.blocked).collect();
        assert_eq!(
            reasons,
            [
                Some(BlockReason::Configured),
                None,
                None,
                Some(BlockReason::Configured)
            ]
        );
    }

    #[test]
    fn resolve_issues_allowed_columns_only() {
        let gate = agent_gate(
            &["Type", "Email", "", "Balance", "balance"],
            &[],
            &sheet(&[], &[]),
        );
        let balance = gate.resolve(&ColumnName::new(" BALANCE ")).unwrap();
        assert_eq!(
            (balance.name().as_str(), balance.col()),
            ("Balance", Col(3))
        );
        assert!(matches!(
            gate.resolve(&ColumnName::new("email")),
            Err(Error::ColumnBlocked {
                reason: BlockReason::ContactHeader,
                ..
            })
        ));
        assert!(matches!(
            gate.resolve(&ColumnName::new("balanse")),
            Err(Error::ColumnNotFound { hint: Hint { closest: Some(c), .. }, .. }) if c == "Balance"
        ));
        let allowed: Vec<_> = gate.allowed().map(|c| c.col()).collect();
        assert_eq!(allowed, [Col(0), Col(3), Col(4)]);
    }

    #[test]
    fn humans_are_not_gated() {
        let gate = ColumnGate::for_human(&header(&["Email", "Phone"]));
        assert_eq!(
            gate.resolve(&ColumnName::new("Email")).unwrap().col(),
            Col(0)
        );
        assert_eq!(gate.allowed().count(), 2);
    }
}
