//! Which columns an agent may name. `AllowedColumn` has private fields and only this module
//! builds one, and every query path takes `AllowedColumn`, so a blocked column cannot be
//! selected, filtered on, or grouped by. Filtering and grouping are closed too, because
//! `count(filters: [Email eq x])` would otherwise be an oracle for contact data.

use super::error::{Error, Hint};
use super::model::{Cell, Col, ColumnName, Columns};
use crate::config::SheetEntry;

/// The sniff reads each column's first this many data rows, rows 2 to 201, whatever else was
/// read. So an agent, which reads only these rows, and a human, whose describe scans more,
/// see the same verdict.
pub const SNIFF_ROWS: u32 = 200;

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
    /// Unique in the tab: a repeated header is named with its column letter, as `type (K)`.
    pub name: ColumnName,
    /// The header cell as written, which the contact patterns read.
    pub header: ColumnName,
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
#[derive(Clone)]
pub struct ColumnGate {
    columns: Vec<GatedColumn>,
}

enum Rule {
    Blocked(BlockReason),
    Allowed,
    Sniff,
}

/// An agent's gate with the header and config rules applied and the email sniff still to run.
/// Only `sniff` makes a `ColumnGate` of it, so no column resolves before it has been sniffed.
pub struct Unsniffed {
    columns: Vec<(GatedColumn, Rule)>,
}

impl Unsniffed {
    /// The columns no header pattern or config rule decided. Only these are read for the sniff.
    pub fn to_sniff(&self) -> impl Iterator<Item = Col> + '_ {
        self.columns
            .iter()
            .filter(|(_, rule)| matches!(rule, Rule::Sniff))
            .map(|(column, _)| column.col)
    }

    /// `sample` holds at least the first `SNIFF_ROWS` data rows of the `to_sniff` columns.
    /// Rows past them are ignored.
    pub fn sniff(self, sample: &Columns) -> ColumnGate {
        let columns = self
            .columns
            .into_iter()
            .map(|(column, rule)| {
                let blocked = match rule {
                    Rule::Blocked(reason) => Some(reason),
                    Rule::Allowed => None,
                    Rule::Sniff => sample
                        .get(&column.col)
                        .is_some_and(|cells| has_email_values(cells))
                        .then_some(BlockReason::EmailValues),
                };
                GatedColumn { blocked, ..column }
            })
            .collect();
        ColumnGate { columns }
    }
}

impl ColumnGate {
    /// `sheet` is the registry entry, whose column lists override the built-in rules. A list
    /// may name a column by its header, which covers every repeat, or by its name in the tab.
    /// An unregistered sheet has no lists.
    ///
    /// A repeat's name holds its column letter, so it goes stale when columns move. A block
    /// under a name no column has now, such as `Ref (C)`, blocks every column headed `Ref`.
    /// An unblock under such a name opens nothing.
    pub fn for_agent(header: &[Cell], sheet: Option<&SheetEntry>) -> Unsniffed {
        let lists = |pick: fn(&SheetEntry) -> &[ColumnName]| sheet.map_or(&[][..], pick);
        let (blocked, unblocked) = (
            lists(|s| &s.blocked_columns),
            lists(|s| &s.unblocked_columns),
        );
        let named = named(header);
        let moved: Vec<&str> = blocked
            .iter()
            .filter(|n| !named.iter().any(|c| n.matches(c.name.as_str())))
            .filter_map(|n| repeated_header(n.as_str()))
            .collect();
        let columns = named
            .into_iter()
            .map(|column| {
                let listed = |list: &[ColumnName]| {
                    list.iter().any(|n| {
                        n.matches(column.name.as_str()) || n.matches(column.header.as_str())
                    })
                };
                let rule = if listed(blocked) || moved.iter().any(|h| column.header.matches(h)) {
                    Rule::Blocked(BlockReason::Configured)
                } else if listed(unblocked) {
                    Rule::Allowed
                } else if is_contact_header(column.header.as_str()) {
                    Rule::Blocked(BlockReason::ContactHeader)
                } else {
                    Rule::Sniff
                };
                (column, rule)
            })
            .collect();
        Unsniffed { columns }
    }

    pub fn for_human(header: &[Cell]) -> Self {
        ColumnGate {
            columns: named(header),
        }
    }

    /// The column with this name, compared case-insensitively. A miss suggests the closest
    /// name, and with it every other column under the same header.
    pub fn resolve(&self, name: &ColumnName) -> Result<AllowedColumn, Error> {
        let Some(column) = self.columns.iter().find(|c| c.name.matches(name.as_str())) else {
            let mut hint = Hint::new(name.as_str(), self.columns.iter().map(|c| c.name.as_str()));
            let closest = self
                .columns
                .iter()
                .find(|c| hint.closest.as_deref() == Some(c.name.as_str()));
            if let Some(closest) = closest {
                hint.also = self
                    .columns
                    .iter()
                    .filter(|c| c.col != closest.col && c.header.matches(closest.header.as_str()))
                    .map(|c| c.name.to_string())
                    .collect();
            }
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

/// Blank headers name nothing, so their columns are left out. A header that repeats an earlier
/// one, compared case-insensitively, is named with its column letter, so every column is
/// reachable by a name of its own. The letter is added again while the name is taken by any
/// header in the row or any earlier name, so a rule can never name two columns at once.
fn named(header: &[Cell]) -> Vec<GatedColumn> {
    let headers: Vec<ColumnName> = header.iter().filter_map(ColumnName::from_header).collect();
    let mut columns: Vec<GatedColumn> = Vec::new();
    for (cell, i) in header.iter().zip(0..) {
        let Some(header) = ColumnName::from_header(cell) else {
            continue;
        };
        let col = Col(i);
        let name = if columns.iter().any(|c| c.header.matches(header.as_str())) {
            let names = headers.iter().chain(columns.iter().map(|c| &c.name));
            let taken = |name: &str| names.clone().any(|n| n.matches(name));
            let mut name = format!("{header} ({})", col.letters());
            while taken(&name) {
                name = format!("{name} ({})", col.letters());
            }
            ColumnName::new(name)
        } else {
            header.clone()
        };
        columns.push(GatedColumn {
            name,
            header,
            col,
            blocked: None,
        });
    }
    columns
}

/// The header in a repeat's name, `Ref` in `Ref (C)`.
fn repeated_header(name: &str) -> Option<&str> {
    let (header, letters) = name.trim().strip_suffix(')')?.rsplit_once(" (")?;
    let letters = !letters.is_empty() && letters.chars().all(|c| c.is_ascii_alphabetic());
    letters.then_some(header.trim())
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

fn has_email_values(cells: &[Cell]) -> bool {
    cells
        .iter()
        .take(SNIFF_ROWS as usize)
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
    use crate::engine::model::{Alias, SpreadsheetId, columns};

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

    /// `sample` is data rows, as they sit below the header.
    fn agent_gate(names: &[&str], sample: &[Vec<Cell>], rules: &SheetEntry) -> ColumnGate {
        ColumnGate::for_agent(&header(names), Some(rules)).sniff(&columns(Col(0), sample))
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

    /// Rows, not filled cells, so a sparse column is judged on the rows an agent reads.
    #[test]
    fn sniff_reads_the_first_200_data_rows() {
        let column = |email_at: usize| {
            let mut cells: Vec<Vec<Cell>> = (0..300).map(|_| vec![Cell::Empty]).collect();
            cells[email_at] = vec![Cell::from("ann@example.com")];
            agent_gate(&["Col F"], &cells, &sheet(&[], &[])).columns()[0].blocked
        };
        assert_eq!(
            column(199),
            Some(BlockReason::EmailValues),
            "row 201 is sniffed"
        );
        assert_eq!(column(200), None, "row 202 is past the sniff");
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

    /// Each repeat of a header is named with its column letter, config rules may name either
    /// form, and a miss suggests every column the closest header names.
    #[test]
    fn a_repeated_header_is_named_with_its_column_letter() {
        let rules = sheet(&["type (C)"], &[]);
        let gate = agent_gate(&["Type", "Status", "type", "Type"], &[], &rules);
        let names: Vec<_> = gate.columns().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Type", "Status", "type (C)", "Type (D)"]);
        let col = |typed: &str| gate.resolve(&ColumnName::new(typed)).map(|c| c.col());
        assert_eq!(col("type").unwrap(), Col(0));
        assert_eq!(col(" TYPE (d) ").unwrap(), Col(3));
        assert!(matches!(
            col("type (C)"),
            Err(Error::ColumnBlocked {
                reason: BlockReason::Configured,
                ..
            })
        ));
        assert_eq!(
            col("type.1").unwrap_err().to_string(),
            "column not found: \"type.1\". Did you mean \"Type\" or \"type (C)\" or \"Type (D)\"?"
        );
        let both = agent_gate(&["Type", "type"], &[], &sheet(&["TYPE"], &[]));
        assert!(
            both.columns().iter().all(|c| c.blocked.is_some()),
            "a rule naming the header covers every repeat"
        );
    }

    /// Rules saved under a repeat's name before a column was inserted at A. The block falls
    /// back to every column under the header. The unblock opens nothing.
    #[test]
    fn a_rule_under_a_moved_repeats_name_fails_closed() {
        let blocked = |names: &[&str], rules: &SheetEntry| -> Vec<bool> {
            let gate = agent_gate(names, &[], rules);
            gate.columns().iter().map(|c| c.blocked.is_some()).collect()
        };
        let block = sheet(&["Ref (C)"], &[]);
        assert_eq!(
            blocked(&["Ref", "Amount", "Ref"], &block),
            [false, false, true]
        );
        assert_eq!(
            blocked(&["Region", "Ref", "Amount", "Ref"], &block),
            [false, true, false, true]
        );
        let unblock = sheet(&[], &["Email (C)"]);
        assert_eq!(
            blocked(&["Email", "Notes", "Email"], &unblock),
            [true, false, false]
        );
        assert_eq!(
            blocked(&["Region", "Email", "Notes", "Email"], &unblock),
            [false, true, false, true]
        );
        assert_eq!(repeated_header(" Ref (AB) "), Some("Ref"));
        for plain in ["Ref", "Ref (C", "Ref ()", "Ref (C2)", "(C)"] {
            assert_eq!(repeated_header(plain), None, "{plain:?}");
        }
    }

    /// A literal header may look like a repeat's name. Generated names step around it, so an
    /// unblock that names it opens that one column.
    #[test]
    fn a_repeats_name_never_takes_a_literal_header() {
        let names = |headers: &[&str]| -> Vec<String> {
            let gate = agent_gate(headers, &[], &sheet(&[], &[]));
            gate.columns().iter().map(|c| c.name.to_string()).collect()
        };
        assert_eq!(
            names(&["Phone", "Phone (C)", "phone"]),
            ["Phone", "Phone (C)", "phone (C) (C)"]
        );
        assert_eq!(
            names(&["Ref", "ref", "Ref (B)"]),
            ["Ref", "ref (B) (B)", "Ref (B)"]
        );
        let gate = agent_gate(
            &["Phone", "Phone (C)", "phone"],
            &[],
            &sheet(&[], &["Phone (C)"]),
        );
        let allowed: Vec<_> = gate.allowed().map(|c| c.col()).collect();
        assert_eq!(allowed, [Col(1)]);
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
