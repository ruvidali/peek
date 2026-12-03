//! Setup commands: installing the service-account key and keeping the registry of sheets
//! agents may read. Every line of output goes through `emit`, the binary's one stdout writer,
//! because stdout becomes the MCP channel under `peek mcp`.

use crate::audit::{self, AuditError, Event, Who};
use crate::auth::{self, AuthError, Scope, TokenSource};
use crate::config::{Config, ConfigError, Grant, Home, SheetEntry};
use crate::engine::model::{
    Alias, ColumnName, ParseError, RowCount, SpreadsheetId, SpreadsheetRef,
};
use crate::engine::{Agent, BlockReason, ColumnAccess, Error, Human, Peek, Principal, Workbook};
use crate::mcp::{self, ServeError};
use crate::review::{self, Console};
use crate::text::{SafeText, grouped};
use crate::tui;
use clap::{Parser, Subcommand, ValueEnum};
use std::io::{self, Write as _};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(
    name = "peek",
    version,
    about = "Browse and carefully edit Google Sheets. Agents read through MCP and may propose \
             edits, which reach a sheet only once you approve them.",
    after_help = "With no command, peek opens a picker of the registered spreadsheets."
)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Browse a spreadsheet's tabs in the terminal, and edit cells after reviewing each change
    Open {
        /// A registered alias, or a spreadsheet URL or id
        sheet: String,
    },
    /// Install and check the service-account key
    #[command(subcommand)]
    Auth(AuthCommand),
    /// Register spreadsheets for agents and choose which columns they may read
    #[command(subcommand)]
    Sheet(SheetCommand),
    /// Approve or reject the edits agents proposed, after reading each one's diff
    Review,
    /// Serve agents tools over MCP on stdin and stdout. An MCP client starts this
    Mcp {
        /// Serve the in-memory demo workbook, with no key and no network
        #[cfg(feature = "demo")]
        #[arg(long)]
        demo: bool,
    },
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Print the Google Cloud Console steps that create a key for peek
    Guide,
    /// Validate a downloaded JSON key, prove it by minting a token, and install it
    Import {
        file: PathBuf,
        /// Delete the downloaded file once the key is installed
        #[arg(long)]
        remove_source: bool,
    },
    /// Show the installed key and whether it can mint a token
    Status,
    /// Check that a spreadsheet is shared with peek, and show what agents would see
    Verify {
        /// A spreadsheet URL, id, or registered alias
        sheet: String,
    },
}

#[derive(Subcommand)]
enum SheetCommand {
    /// Register a spreadsheet so agents can find it
    Add {
        /// A spreadsheet URL or id
        sheet: String,
        #[arg(long)]
        alias: String,
        /// What agents may do with it: nothing, read it, or also propose edits you review
        #[arg(long, value_enum, default_value_t = AgentGrant::Read)]
        agent: AgentGrant,
    },
    /// Choose what agents may do with a registered spreadsheet
    Grant {
        alias: String,
        #[arg(value_enum)]
        agent: AgentGrant,
    },
    /// List registered spreadsheets and their column rules
    List,
    /// Keep agents away from a column, whatever its header or contents
    Block { alias: String, column: String },
    /// Let agents read a column even though it looks like contact data
    Unblock { alias: String, column: String },
}

#[derive(Clone, Copy, ValueEnum)]
enum AgentGrant {
    None,
    Read,
    Propose,
}

impl From<AgentGrant> for Grant {
    fn from(g: AgentGrant) -> Self {
        match g {
            AgentGrant::None => Grant::None,
            AgentGrant::Read => Grant::Read,
            AgentGrant::Propose => Grant::Propose,
        }
    }
}

pub async fn run(cli: Cli) -> Result<(), CliError> {
    let home = Home::resolve()?;
    let Some(command) = cli.command else {
        return browse(&home, None).await;
    };
    match command {
        Command::Open { sheet } => browse(&home, Some(&sheet)).await?,
        Command::Auth(AuthCommand::Guide) => emit(GUIDE),
        Command::Auth(AuthCommand::Import {
            file,
            remove_source,
        }) => import(&home, &file, remove_source).await?,
        Command::Auth(AuthCommand::Status) => status(&home).await?,
        Command::Auth(AuthCommand::Verify { sheet }) => verify(&home, &sheet).await?,
        Command::Sheet(SheetCommand::Add {
            sheet,
            alias,
            agent,
        }) => add(&home, &sheet, &alias, agent.into()).await?,
        Command::Sheet(SheetCommand::Grant { alias, agent }) => grant(&home, &alias, agent.into())?,
        Command::Sheet(SheetCommand::List) => list(&home)?,
        Command::Sheet(SheetCommand::Block { alias, column }) => {
            set_column(&home, &alias, &column, Rule::Block).await?;
        }
        Command::Sheet(SheetCommand::Unblock { alias, column }) => {
            set_column(&home, &alias, &column, Rule::Unblock).await?;
        }
        Command::Review => {
            let peek = connect(&home, at_terminal()?)?;
            review::run(&peek, &mut Terminal).await?;
        }
        #[cfg(feature = "demo")]
        Command::Mcp { demo: true } => {
            let (peek, _home) = crate::demo::agent()?;
            mcp::serve(Ok(peek)).await?;
        }
        Command::Mcp { .. } => {
            let peek = connect(&home, Agent).map_err(|e| {
                eprintln!("peek: {e}. Serving tools that report it");
                e.to_string()
            });
            mcp::serve(peek).await?;
        }
    }
    Ok(())
}

/// The binary's one stdout writer. A closed pipe, as in `peek sheet list | head -1`, ends
/// the output quietly instead of panicking.
#[expect(clippy::disallowed_methods, reason = "the CLI's one stdout writer")]
fn emit(text: &str) {
    let _ = writeln!(io::stdout().lock(), "{text}");
}

/// `peek review` at an interactive terminal, which `Human::at_terminal` proved stdout is.
struct Terminal;

impl Console for Terminal {
    fn say(&mut self, line: &str) {
        emit(line);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a prompt at the terminal Human::at_terminal proved stdout is"
    )]
    fn ask(&mut self, prompt: &str) -> Option<String> {
        let mut out = io::stdout().lock();
        let _ = write!(out, "{prompt}").and_then(|()| out.flush());
        let mut answer = String::new();
        match io::stdin().read_line(&mut answer) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(answer),
        }
    }
}

const GUIDE: &str = "\
Set up a Google service account for peek. Each step is in https://console.cloud.google.com/.

1. Pick or create a project in the project picker at the top.
2. Enable the Google Sheets API, and only that: APIs & Services > Library > Google Sheets API >
   Enable. peek never uses Drive, so leave the Drive API off.
3. Create a service account: IAM & Admin > Service Accounts > Create service account. Name it
   (for example \"peek\"), then skip the optional role and user-access steps. It needs no
   project roles: spreadsheets you share with it are all it can reach.
4. Create a key: open the service account > Keys > Add key > Create new key > JSON > Create.
   Your browser downloads the key file. If an organization policy blocks key creation, ask an
   admin about iam.disableServiceAccountKeyCreation.
5. Install it, deleting the download:
     peek auth import ~/Downloads/<project>-<key id>.json --remove-source
6. Share each spreadsheet with the service account's email (`peek auth status` prints it):
   Share > add the email > Viewer to read, or Editor to also edit from the TUI. Untick
   \"Notify people\".
7. Check it:
     peek auth verify <spreadsheet URL>
8. Register it for agents:
     peek sheet add <spreadsheet URL> --alias <name>";

async fn import(home: &Home, source: &Path, remove_source: bool) -> Result<(), CliError> {
    let dest = auth::key_path(home);
    let replacing = dest.exists();
    let key = auth::import(source, &dest, remove_source).await?;
    emit(&format!(
        "ok  key {} for {} is valid",
        key.key_id(),
        key.email()
    ));
    emit("ok  minted a read token (spreadsheets.readonly)");
    let stored = if replacing { "replaced" } else { "stored" };
    emit(&format!("ok  {stored} {} (mode 600)", dest.display()));
    if remove_source {
        emit(&format!("ok  removed {}", source.display()));
    }
    emit("");
    emit(&format!("Share each spreadsheet with  {}", key.email()));
    emit("Viewer to read. Editor to also edit from the TUI.");
    emit("Then check one:  peek auth verify <spreadsheet URL>");
    Ok(())
}

async fn status(home: &Home) -> Result<(), CliError> {
    let path = auth::key_path(home);
    let key = auth::load(&path)?;
    let mode = std::fs::metadata(&path)
        .map(|m| m.mode() & 0o777)
        .map_err(|source| AuthError::Io {
            path: path.clone(),
            source,
        })?;
    emit(&format!("service account  {}", key.email()));
    emit(&format!("key id           {}", key.key_id()));
    emit(&format!(
        "key file         {} (mode {mode:o})",
        path.display()
    ));
    TokenSource::new(key, Scope::ReadOnly)?
        .bearer(Scope::ReadOnly)
        .await?;
    emit("token            ok (spreadsheets.readonly)");
    let registered = Config::load(home)?.sheets().len();
    emit(&format!(
        "registry         {} ({registered} registered)",
        home.config_path().display()
    ));
    emit(&format!("audit log        {}", home.audit_path().display()));
    Ok(())
}

async fn verify(home: &Home, sheet: &str) -> Result<(), CliError> {
    let sheet = SpreadsheetRef::parse(sheet)?;
    let peek = connect(home, at_terminal()?)?;
    let book = peek.describe(&sheet).await?;
    emit(&format!(
        "ok  \"{}\" is shared with {} and readable",
        SafeText::new(&book.title),
        peek.service_account()
    ));
    let registered = Config::load(home)?.by_id(&book.id).cloned();
    emit(&match registered {
        Some(e) => format!("    registered as \"{}\": {}", e.alias, may(e.agent)),
        None => format!(
            "    not registered: agents cannot see it. Run `peek sheet add {} --alias <name>`",
            book.id
        ),
    });
    emit(&describe(&book));
    Ok(())
}

/// Tabs, counts, and every header, marking the columns agents cannot read. Each tab opens
/// with a blank line.
fn describe(book: &Workbook) -> String {
    let mut lines = Vec::new();
    for tab in &book.tabs {
        let rows = match tab.data_rows {
            RowCount::Exact(n) => format!("{} data rows", grouped(n)),
            RowCount::AtLeast(n) => format!("at least {} data rows", grouped(n)),
        };
        lines.push(String::new());
        lines.push(format!(
            "{}  {rows}, grid {} x {}",
            SafeText::new(tab.title.as_str()),
            grouped(tab.grid.rows),
            grouped(tab.grid.cols)
        ));
        if tab.columns.is_empty() {
            lines.push("  row 1 has no headers, so agents can name no column".to_owned());
        }
        for c in &tab.columns {
            let what = match c.access {
                ColumnAccess::Open(kind) => kind.as_str().to_owned(),
                ColumnAccess::AgentsBlocked { kind, reason } => {
                    format!("{:<7} blocked for agents: {}", kind.as_str(), why(reason))
                }
                ColumnAccess::Blocked(reason) => format!("blocked: {}", why(reason)),
            };
            lines.push(format!(
                "  {:<3} {:<28} {what}",
                c.col.letters(),
                SafeText::new(c.name.as_str())
            ));
        }
    }
    lines.join("\n")
}

fn why(reason: BlockReason) -> &'static str {
    match reason {
        BlockReason::ContactHeader => "contact header",
        BlockReason::EmailValues => "holds email addresses",
        BlockReason::Configured => "blocked in config",
    }
}

async fn add(home: &Home, sheet: &str, alias: &str, agent: Grant) -> Result<(), CliError> {
    let id = SpreadsheetId::parse(sheet)?;
    let alias = Alias::parse(alias)?;
    let human = at_terminal()?;
    let mut config = Config::load(home)?;
    config.add(SheetEntry::new(alias.clone(), id.clone(), agent))?;
    let peek = connect(home, human)?;
    let book = peek.describe(&SpreadsheetRef::Id(id)).await?;
    let event = Event::Registry {
        action: "add",
        alias: alias.as_str(),
        column: None,
    };
    audit::record(&home.audit_path(), Who::Human, event)?;
    config.save(home)?;
    emit(&format!(
        "ok  \"{}\" is readable: {} tabs",
        SafeText::new(&book.title),
        book.tabs.len()
    ));
    emit(&format!("ok  registered as \"{alias}\": {}", may(agent)));
    let blocked: Vec<String> = book
        .tabs
        .iter()
        .flat_map(|t| {
            t.columns
                .iter()
                .filter(|c| matches!(c.access, ColumnAccess::AgentsBlocked { .. }))
                .map(move |c| {
                    format!(
                        "{} ({})",
                        SafeText::new(c.name.as_str()),
                        SafeText::new(t.title.as_str())
                    )
                })
        })
        .collect();
    if !blocked.is_empty() {
        emit(&format!("    blocked for agents: {}", blocked.join(", ")));
        emit(&format!(
            "    to open one: peek sheet unblock {alias} <column>"
        ));
    }
    Ok(())
}

fn list(home: &Home) -> Result<(), CliError> {
    let config = Config::load(home)?;
    if config.sheets().is_empty() {
        emit("Nothing is registered yet. Run `peek sheet add <spreadsheet URL> --alias <name>`.");
        return Ok(());
    }
    let names = |cols: &[ColumnName]| {
        if cols.is_empty() {
            "-".to_owned()
        } else {
            cols.iter()
                .map(|c| SafeText::new(c.as_str()).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    emit(&format!(
        "{:<20} {:<7} {:<24} {:<24} id",
        "alias", "agent", "blocked", "unblocked"
    ));
    for s in config.sheets() {
        emit(&format!(
            "{:<20} {:<7} {:<24} {:<24} {}",
            s.alias.as_str(),
            s.agent.as_str(),
            names(&s.blocked_columns),
            names(&s.unblocked_columns),
            s.id
        ));
    }
    Ok(())
}

/// What agents may do at `grant`, as said after "registered as".
fn may(grant: Grant) -> &'static str {
    match grant {
        Grant::None => "agents cannot see it (agent = \"none\")",
        Grant::Read => "agents may read it",
        Grant::Propose => "agents may read it and propose edits, which wait for `peek review`",
    }
}

fn grant(home: &Home, alias: &str, agent: Grant) -> Result<(), CliError> {
    let alias = Alias::parse(alias)?;
    at_terminal()?;
    let mut config = Config::load(home)?;
    let Some(entry) = config.by_alias_mut(&alias) else {
        return Err(unknown_alias(&config, &alias));
    };
    entry.agent = agent;
    let event = Event::Grant {
        alias: alias.as_str(),
        agent: agent.as_str(),
    };
    audit::record(&home.audit_path(), Who::Human, event)?;
    config.save(home)?;
    emit(&format!("ok  \"{alias}\": {}", may(agent)));
    Ok(())
}

fn unknown_alias(config: &Config, alias: &Alias) -> CliError {
    let all: Vec<_> = config
        .sheets()
        .iter()
        .map(|s| s.alias.to_string())
        .collect();
    CliError::Usage(format!(
        "no spreadsheet registered as \"{alias}\". Registered: {}",
        if all.is_empty() {
            "none".to_owned()
        } else {
            all.join(", ")
        }
    ))
}

#[derive(Clone, Copy)]
enum Rule {
    Block,
    Unblock,
}

/// Checks the column against the sheet's real headers first, so a typo can never leave the
/// intended column open while the registry claims it is blocked.
async fn set_column(home: &Home, alias: &str, column: &str, rule: Rule) -> Result<(), CliError> {
    let alias = Alias::parse(alias)?;
    let human = at_terminal()?;
    let mut config = Config::load(home)?;
    let Some(id) = config.by_alias(&alias).map(|e| e.id.clone()) else {
        return Err(unknown_alias(&config, &alias));
    };
    let book = connect(home, human)?
        .describe(&SpreadsheetRef::Id(id))
        .await?;
    let Some(header) = rule_name(&book, column, rule) else {
        let mut all: Vec<String> = book
            .tabs
            .iter()
            .flat_map(|t| &t.columns)
            .map(|c| SafeText::new(c.name.as_str()).to_string())
            .collect();
        all.dedup();
        return Err(CliError::Usage(format!(
            "no tab of \"{alias}\" has a column \"{}\". Columns: {}",
            SafeText::new(column),
            all.join(", ")
        )));
    };
    let entry = config
        .by_alias_mut(&alias)
        .expect("the alias was found above");
    let (action, now) = match rule {
        Rule::Block => {
            entry.block(header);
            ("block", "blocked for agents")
        }
        Rule::Unblock => {
            entry.unblock(header);
            ("unblock", "open to agents")
        }
    };
    let event = Event::Registry {
        action,
        alias: alias.as_str(),
        column: Some(header.as_str()),
    };
    audit::record(&home.audit_path(), Who::Human, event)?;
    config.save(home)?;
    emit(&format!(
        "ok  \"{}\" on {alias} is now {now}, on every tab",
        SafeText::new(header.as_str())
    ));
    if !header.matches(column) {
        emit(&format!(
            "    \"{}\" repeats that header, so the block covers every column under it",
            SafeText::new(column)
        ));
    }
    Ok(())
}

/// What `set_column` stores for the column `column` names. A block is stored under the
/// header, which covers every repeat and still holds when columns move. An unblock keeps the
/// column's own name, so it opens one column, and nothing once a move changes its letter.
fn rule_name<'a>(book: &'a Workbook, column: &str, rule: Rule) -> Option<&'a ColumnName> {
    let found = book
        .tabs
        .iter()
        .flat_map(|t| &t.columns)
        .find(|c| c.name.matches(column))?;
    Some(match rule {
        Rule::Block => &found.header,
        Rule::Unblock => &found.name,
    })
}

/// The TUI, at an interactive terminal only.
async fn browse(home: &Home, sheet: Option<&str>) -> Result<(), CliError> {
    let human = at_terminal()?;
    #[cfg(feature = "demo")]
    if sheet == Some(crate::demo::ALIAS) {
        let (peek, _home) = crate::demo::human(human).await?;
        return tui::run(peek, sheet).await.map_err(CliError::Terminal);
    }
    let peek = connect(home, human)?;
    tui::run(peek, sheet).await.map_err(CliError::Terminal)
}

fn connect<P: Principal>(home: &Home, principal: P) -> Result<Peek<P>, CliError> {
    let key = auth::load(&auth::key_path(home))?;
    Ok(Peek::connect(home.clone(), key, principal)?)
}

fn at_terminal() -> Result<Human, CliError> {
    Human::at_terminal().ok_or(CliError::NotATerminal)
}

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error(
        "run this from an interactive terminal. It reads any shared sheet, approves edits agents \
         proposed, or changes what agents may see, so it is for humans only"
    )]
    NotATerminal,
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Peek(#[from] Error),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Parse(#[from] ParseError),
    #[error(transparent)]
    Audit(#[from] AuditError),
    #[error(transparent)]
    Mcp(#[from] ServeError),
    #[error("the terminal failed: {0}")]
    Terminal(io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `peek auth verify` prints under the header lines, for a human's describe.
    #[test]
    fn verify_lists_tabs_counts_and_what_agents_cannot_read() {
        use crate::engine::model::{Col, ColumnKind, GridSize, TabId, TabTitle};
        use crate::engine::{ColumnInfo, TabSummary};
        let column = |name: &str, col: u32, access| ColumnInfo {
            name: ColumnName::new(name),
            header: ColumnName::new(name),
            col: Col(col),
            access,
        };
        let book = Workbook {
            id: SpreadsheetId::parse(crate::config::tests::ID).unwrap(),
            title: "Q3".to_owned(),
            tabs: vec![
                TabSummary {
                    id: TabId(0),
                    title: TabTitle::new("Accounts"),
                    index: 0,
                    grid: GridSize {
                        rows: 2000,
                        cols: 26,
                    },
                    data_rows: RowCount::Exact(1_204),
                    columns: vec![
                        column("Opened", 0, ColumnAccess::Open(ColumnKind::Date)),
                        column(
                            "Email",
                            3,
                            ColumnAccess::AgentsBlocked {
                                kind: ColumnKind::Text,
                                reason: BlockReason::ContactHeader,
                            },
                        ),
                    ],
                },
                TabSummary {
                    id: TabId(7),
                    title: TabTitle::new("Log\u{1b}[2J"),
                    index: 1,
                    grid: GridSize {
                        rows: 9000,
                        cols: 2,
                    },
                    data_rows: RowCount::AtLeast(5_000),
                    columns: vec![],
                },
            ],
        };
        let lines: Vec<String> = describe(&book)
            .lines()
            .map(|l| l.trim_end().to_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "",
                "Accounts  1,204 data rows, grid 2,000 x 26",
                "  A   Opened                       date",
                "  D   Email                        text    blocked for agents: contact header",
                "",
                "Log\u{FFFD}[2J  at least 5,000 data rows, grid 9,000 x 2",
                "  row 1 has no headers, so agents can name no column",
            ]
        );
    }

    /// A block is stored under the header, so it covers every repeat wherever columns move.
    /// An unblock keeps the repeat's own name, so it opens that one column.
    #[test]
    fn a_block_is_stored_under_the_header_and_an_unblock_under_the_name() {
        use crate::engine::model::{Col, ColumnKind, GridSize, TabId, TabTitle};
        use crate::engine::{ColumnInfo, TabSummary};
        let column = |name: &str, header: &str, col: u32| ColumnInfo {
            name: ColumnName::new(name),
            header: ColumnName::new(header),
            col: Col(col),
            access: ColumnAccess::Open(ColumnKind::Text),
        };
        let book = Workbook {
            id: SpreadsheetId::parse(crate::config::tests::ID).unwrap(),
            title: "Q3".to_owned(),
            tabs: vec![TabSummary {
                id: TabId(0),
                title: TabTitle::new("Accounts"),
                index: 0,
                grid: GridSize { rows: 2, cols: 3 },
                data_rows: RowCount::Exact(1),
                columns: vec![column("Ref", "Ref", 0), column("Ref (C)", "Ref", 2)],
            }],
        };
        let stored = |typed: &str, rule| rule_name(&book, typed, rule).map(ColumnName::as_str);
        assert_eq!(stored(" ref (c) ", Rule::Block), Some("Ref"));
        assert_eq!(stored("Ref (C)", Rule::Unblock), Some("Ref (C)"));
        assert_eq!(stored("Ref", Rule::Unblock), Some("Ref"));
        assert_eq!(stored("Ref (B)", Rule::Block), None);
    }

    #[test]
    fn the_parser_accepts_the_documented_commands() {
        for args in [
            &["peek", "auth", "guide"][..],
            &["peek", "auth", "import", "key.json", "--remove-source"],
            &["peek", "auth", "status"],
            &[
                "peek",
                "auth",
                "verify",
                "https://docs.google.com/spreadsheets/d/x/edit",
            ],
            &["peek", "sheet", "add", "x", "--alias", "budget"],
            &[
                "peek", "sheet", "add", "x", "--alias", "budget", "--agent", "none",
            ],
            &[
                "peek", "sheet", "add", "x", "--alias", "budget", "--agent", "propose",
            ],
            &["peek", "sheet", "grant", "budget", "propose"],
            &["peek", "sheet", "grant", "budget", "read"],
            &["peek", "sheet", "grant", "budget", "none"],
            &["peek", "sheet", "list"],
            &["peek", "sheet", "block", "budget", "Email"],
            &["peek", "sheet", "unblock", "budget", "Contact Status"],
            &["peek", "mcp"],
            &["peek", "review"],
            &["peek", "open", "budget"],
            &["peek"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
        assert!(
            Cli::try_parse_from(["peek", "sheet", "add", "x"]).is_err(),
            "--alias is required"
        );
        assert!(
            Cli::try_parse_from([
                "peek", "sheet", "add", "x", "--alias", "b", "--agent", "write"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from(["peek", "sheet", "grant", "budget", "write"]).is_err(),
            "there is no write grant"
        );
    }
}
