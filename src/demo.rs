//! `peek open demo`: the TUI over an in-memory workbook, with no key and no network. Built only
//! with `--features demo`, so release builds never carry it. Its registry and audit log live in
//! a throwaway directory, removed on exit, so a demo never touches the real ones.

use crate::config::{Config, ConfigError, Grant, Home, SheetEntry};
use crate::engine::model::{Alias, Cell, SpreadsheetId};
use crate::engine::{Book, Human, Peek};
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

/// A `Peek<Human>` over the demo workbook, registered as `demo`.
pub fn peek(human: Human) -> Result<(Peek<Human>, DemoHome), ConfigError> {
    let dir = std::env::temp_dir().join(format!("peek-demo-{}", std::process::id()));
    let cleanup = DemoHome(dir.clone());
    let home = Home::at(&dir);
    let id = SpreadsheetId::parse(ID).expect("a literal spreadsheet id");
    let mut config = Config::default();
    config.add(SheetEntry::new(
        Alias::parse(ALIAS).expect("a literal alias"),
        id.clone(),
        Grant::Read,
    ))?;
    config.save(&home)?;
    Ok((
        Peek::with_memory(home, Arc::new(workbook(&id)), human),
        cleanup,
    ))
}

/// Accounts: 1,204 rows over two pages, an Email column agents cannot see, and dates in
/// Opened. Notes: one cell that tries to write the clipboard and clear the screen.
fn workbook(id: &SpreadsheetId) -> Book {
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
        .with_tab(id, "Accounts", accounts)
        .with_date_columns(id, "Accounts", &[4])
        .with_tab(id, "Notes", notes)
}
