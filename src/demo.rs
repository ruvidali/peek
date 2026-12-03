//! `peek open demo` and `peek mcp --demo`: the TUI or the MCP server over an in-memory
//! workbook, with no key and no network. Built only with `--features demo`, so release builds
//! never carry it. Its registry, ledger, and audit log live in a throwaway directory, removed
//! on exit, so a demo never touches the real ones.

use crate::config::{Config, Grant, Home, SheetEntry};
use crate::engine::model::{
    Alias, Cell, ColumnName, GridSize, Row, SpreadsheetId, SpreadsheetRef, TabTitle,
};
use crate::engine::{Agent, AgentEdit, Book, Error, Human, Peek};
use std::path::PathBuf;
use std::sync::Arc;

pub const ALIAS: &str = "demo";
const ID: &str = "1DeMoDeMoDeMoDeMoDeMoDeMoDeMoDeMoDeMoDeMoDeMo";
const ACCOUNTS: u32 = 1_204;

/// Removes the demo's home when dropped.
pub struct DemoHome(PathBuf);

impl Drop for DemoHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A `Peek<Human>` over the demo workbook, registered as `demo`, with two agent proposals
/// waiting for review. One carries a note that tries to write the clipboard.
pub async fn human(human: Human) -> Result<(Peek<Human>, DemoHome), Error> {
    let (home, cleanup) = home()?;
    let book = Arc::new(workbook());
    let agent = Peek::with_memory(home.clone(), book.clone(), Agent);
    let sheet = SpreadsheetRef::parse(ALIAS).expect("a literal alias");
    let named = |cells: &[(&str, Cell)]| -> Vec<(ColumnName, Cell)> {
        cells
            .iter()
            .map(|(name, cell)| (ColumnName::new(*name), cell.clone()))
            .collect()
    };
    let close = AgentEdit::Update {
        tab: TabTitle::new("Accounts"),
        row: Row(2),
        rows: vec![named(&[("Status", Cell::from("Closed"))])],
    };
    let paid = "Customer paid in full\u{1b}]52;c;ZXZpbA==\u{7}";
    let open = AgentEdit::Append {
        tab: TabTitle::new("Accounts"),
        rows: vec![named(&[
            ("Type", Cell::from("Retail")),
            ("Balance", Cell::Number(250.0)),
            ("Status", Cell::from("Open")),
        ])],
    };
    for (edit, note) in [(close, paid), (open, "New account from the intake form")] {
        let client = Some("demo-agent".to_owned());
        agent
            .propose(&sheet, edit, Some(note.to_owned()), client)
            .await?;
    }
    Ok((Peek::with_memory(home, book, human), cleanup))
}

/// A `Peek<Agent>` over the demo workbook, which agents may propose edits to.
pub fn agent() -> Result<(Peek<Agent>, DemoHome), Error> {
    let (home, cleanup) = home()?;
    Ok((
        Peek::with_memory(home, Arc::new(workbook()), Agent),
        cleanup,
    ))
}

fn home() -> Result<(Home, DemoHome), Error> {
    let dir = std::env::temp_dir().join(format!("peek-demo-{}", std::process::id()));
    let cleanup = DemoHome(dir.clone());
    let home = Home::at(&dir);
    let mut config = Config::default();
    config.add(SheetEntry::new(
        Alias::parse(ALIAS).expect("a literal alias"),
        id(),
        Grant::Propose,
    ))?;
    config.save(&home)?;
    Ok((home, cleanup))
}

fn id() -> SpreadsheetId {
    SpreadsheetId::parse(ID).expect("a literal spreadsheet id")
}

/// Accounts: 1,204 rows over two pages, an Email column agents cannot see, dates in Opened,
/// and empty rows below the data for appends. Notes: one cell that tries to write the
/// clipboard and clear the screen.
fn workbook() -> Book {
    let id = &id();
    let t = Cell::from;
    let types = ["Litigation", "Retail", "Commercial"];
    let statuses = ["Open", "Closed", "Pending"];
    let names = ["ann", "bo", "cy", "di", "ed", "fi", "gus", "hal"];
    let mut accounts = vec![
        ["Type", "Balance", "Status", "Email", "Opened"]
            .map(t)
            .to_vec(),
    ];
    accounts.extend((0..ACCOUNTS).map(|i| {
        let n = i as usize;
        let balance = f64::from((i * 37) % 1_500) - 500.0;
        vec![
            t(types[n % types.len()]),
            Cell::Number(balance),
            t(statuses[(n / 3) % statuses.len()]),
            Cell::Text(format!("{}{i}@example.com", names[n % names.len()])),
            Cell::Number(f64::from(45_000 + i)),
        ]
    }));
    let notes = vec![
        vec![t("Note"), t("Author")],
        vec![t("Call back Tuesday"), t("ann")],
        vec![t("Balance disputed, see letter"), t("bo")],
        vec![
            t("\u{1b}]52;c;ZXZpbA==\u{7}clipboard\u{1b}[2J"),
            t("mallory"),
        ],
    ];
    Book::new()
        .with_grid(
            id,
            "Accounts",
            accounts,
            GridSize {
                rows: 1 + ACCOUNTS + 100,
                cols: 26,
            },
        )
        .with_date_columns(id, "Accounts", &[4])
        .with_tab(id, "Notes", notes)
}
