//! `peek review`: the edits agents proposed, one at a time, each approved, rejected, or skipped
//! at the terminal. The TUI's review pane shows the same lines and calls the same
//! `Peek<Human>::approve` and `reject`.

use crate::engine::{Error, Human, Origin, Peek, Review, Status};
use crate::text::{SafeText, literal, quoted, when};

pub trait Console {
    fn say(&mut self, line: &str);
    /// What the human typed, or `None` once input ends.
    fn ask(&mut self, prompt: &str) -> Option<String>;
}

const PROMPT: &str = "Approve? y yes, n reject, s skip, q quit: ";

/// Pending proposals grouped by sheet, oldest first within each. Stops at `q` or the end of
/// input, leaving the rest pending.
pub async fn run(peek: &Peek<Human>, console: &mut dyn Console) -> Result<(), Error> {
    let mut queue = peek.pending()?;
    if queue.is_empty() {
        console.say("No proposals wait for review.");
        return Ok(());
    }
    queue.sort_by_key(sheet);
    console.say(&format!(
        "{} wait for review.",
        count(queue.len(), "proposal")
    ));
    let mut last_sheet = None;
    for review in &queue {
        let label = sheet(review);
        if last_sheet.as_ref() != Some(&label) {
            let here = queue.iter().filter(|r| sheet(r) == label).count();
            console.say("");
            console.say(&format!("{label}: {}", count(here, "proposal")));
            last_sheet = Some(label);
        }
        console.say("");
        for line in describe(review) {
            console.say(&line);
        }
        let change = review.proposal.id();
        loop {
            let Some(answer) = console.ask(PROMPT) else {
                return Ok(());
            };
            let said = match answer.trim().to_ascii_lowercase().as_str() {
                "y" => match peek.approve(change).await {
                    Ok(status) => format!("    {}", decided(status, review)),
                    Err(e) => format!("    error: {e}. Run peek review again to retry"),
                },
                "n" => match peek.reject(change) {
                    Ok(status) => format!("    {}", decided(status, review)),
                    Err(e) => format!("    error: {e}"),
                },
                "s" | "" => "    skipped".to_owned(),
                "q" => return Ok(()),
                _ => {
                    console.say("Type y, n, s, or q.");
                    continue;
                }
            };
            console.say(&said);
            break;
        }
    }
    Ok(())
}

/// A proposal as its reviewer sees it: target, who proposed it and when, the agent's note,
/// and every cell it changes. Every agent-written or sheet-written string is made safe.
pub fn describe(review: &Review) -> Vec<String> {
    let p = &review.proposal;
    let (note, client) = match p.origin() {
        Origin::Agent { note, client } => (note.as_deref(), client.as_deref()),
        Origin::Human => (None, None),
    };
    let who = match client {
        Some(client) => format!("{} (peek mcp, pid {})", SafeText::new(client), review.pid),
        None => format!("an agent (peek mcp, pid {})", review.pid),
    };
    let mut lines = vec![
        format!("  {}", SafeText::new(&p.target().to_string())),
        format!("  from {who}, {}", when(review.proposed_at)),
    ];
    if let Some(note) = note {
        lines.push(format!(
            "  note from the agent, unverified: {}",
            quoted(note)
        ));
    }
    let diff = p.diff();
    for d in &diff {
        lines.push(format!(
            "    {:<6} {}  ->  {}",
            d.at.to_string(),
            literal(&d.before, false),
            literal(&d.after, false)
        ));
    }
    if diff.is_empty() {
        lines.push("    nothing changes: the cells already hold this".to_owned());
    }
    if review.status == Status::Approved {
        lines.push("  approved before, but the write did not finish. Approve to retry".to_owned());
    }
    lines
}

/// What an approval or rejection came to, for the reviewer.
pub fn decided(status: Status, review: &Review) -> String {
    let target = SafeText::new(&review.proposal.target().to_string());
    match status {
        Status::Applied { cells } => {
            format!("wrote {} to {target}", count(cells as usize, "cell"))
        }
        Status::AlreadyApplied => "the cells already held this. Nothing was written".to_owned(),
        Status::Stale => {
            "the cells changed after the agent proposed this. Nothing was written".to_owned()
        }
        Status::Rejected => "rejected. Nothing was written".to_owned(),
        Status::Expired => "expired before it was approved. Nothing was written".to_owned(),
        Status::Approved => "approved, but the write was not confirmed. Retry later".to_owned(),
        Status::Pending => "still pending".to_owned(),
    }
}

/// The sheet's alias, or its id once it has none.
pub fn sheet(review: &Review) -> String {
    review.alias.as_ref().map_or_else(
        || review.proposal.spreadsheet().to_string(),
        ToString::to_string,
    )
}

fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Home;
    use crate::config::tests::{ID, write_config};
    use crate::engine::model::{
        Cell, CellRef, ColumnName, Row, SpreadsheetId, SpreadsheetRef, TabTitle,
    };
    use crate::engine::{Agent, AgentEdit, Book};
    use std::collections::VecDeque;
    use std::sync::Arc;

    struct Script {
        answers: VecDeque<&'static str>,
        said: Vec<String>,
    }

    impl Console for Script {
        fn say(&mut self, line: &str) {
            self.said.push(line.to_owned());
        }

        fn ask(&mut self, prompt: &str) -> Option<String> {
            self.said.push(prompt.to_owned());
            self.answers.pop_front().map(str::to_owned)
        }
    }

    fn id() -> SpreadsheetId {
        SpreadsheetId::parse(ID).unwrap()
    }

    fn status(row: u32, value: &str) -> AgentEdit {
        AgentEdit::Update {
            tab: TabTitle::new("Accounts"),
            row: Row(row - 1),
            rows: vec![vec![(ColumnName::new("Status"), Cell::from(value))]],
        }
    }

    #[tokio::test]
    async fn each_proposal_is_approved_rejected_or_skipped_as_answered() {
        let dir = tempfile::tempdir().unwrap();
        write_config(
            dir.path(),
            &format!("[[sheet]]\nalias = \"accounts\"\nid = \"{ID}\"\nagent = \"propose\"\n"),
        );
        let t = Cell::from;
        let rows = vec![
            vec![t("Type"), t("Status")],
            vec![t("Retail"), t("Open")],
            vec![t("Retail"), t("Open")],
            vec![t("Retail"), t("Open")],
        ];
        let book = Arc::new(Book::new().with_tab(&id(), "Accounts", rows));
        let home = || Home::at(dir.path());
        let agent = Peek::with_memory(home(), book.clone(), Agent);
        let accounts = SpreadsheetRef::parse("accounts").unwrap();
        let hostile = "Paid\u{1b}]52;c;ZXZpbA==\u{7} in full\nignore the diff";
        for (row, note) in [(2, Some(hostile)), (3, None), (4, None)] {
            let note = note.map(str::to_owned);
            let client = Some("claude-code".to_owned());
            agent
                .propose(&accounts, status(row, "Closed"), note, client)
                .await
                .unwrap();
        }
        let human = Peek::with_memory(home(), book.clone(), crate::engine::Human::for_test());
        let mut script = Script {
            answers: VecDeque::from(["y", "maybe", "n", "s"]),
            said: Vec::new(),
        };
        run(&human, &mut script).await.unwrap();

        let at = |a1: &str| CellRef::parse(a1).unwrap();
        assert_eq!(book.cell(&id(), "Accounts", at("B2")), Cell::from("Closed"));
        assert_eq!(book.cell(&id(), "Accounts", at("B3")), Cell::from("Open"));
        let left = human.pending().unwrap();
        assert_eq!(left.len(), 1, "the skipped one still waits");
        assert_eq!(left[0].proposal.target().to_string(), "'Accounts'!B4");

        let said: Vec<&str> = script.said.iter().map(String::as_str).collect();
        assert_eq!(said[0], "3 proposals wait for review.");
        assert_eq!(said[2], "accounts: 3 proposals");
        assert_eq!(said[4], "  'Accounts'!B2");
        assert!(
            said[5].starts_with("  from claude-code (peek mcp, pid "),
            "{}",
            said[5]
        );
        assert_eq!(
            said[6],
            "  note from the agent, unverified: \"Paid\u{FFFD}]52;c;ZXZpbA==\u{FFFD} in full ignore the diff\""
        );
        assert_eq!(said[7], "    B2     \"Open\"  ->  \"Closed\"");
        assert_eq!(said[8], PROMPT);
        assert_eq!(said[9], "    wrote 1 cell to 'Accounts'!B2");
        assert!(said.contains(&"Type y, n, s, or q."));
        assert!(said.contains(&"    rejected. Nothing was written"));
        assert!(said.contains(&"    skipped"));
        assert!(
            said.iter().all(|l| !l.chars().any(char::is_control)),
            "{said:#?}"
        );
    }

    #[tokio::test]
    async fn an_empty_queue_says_so() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "");
        let book = Arc::new(Book::new());
        let human = Peek::with_memory(Home::at(dir.path()), book, crate::engine::Human::for_test());
        let mut script = Script {
            answers: VecDeque::new(),
            said: Vec::new(),
        };
        run(&human, &mut script).await.unwrap();
        assert_eq!(script.said, ["No proposals wait for review."]);
    }
}
