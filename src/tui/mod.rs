//! `peek open` and bare `peek`: a terminal UI for a human. `app` holds the state and every
//! transition, `view` draws it, and this shell runs each command against `Peek<Human>`.

mod app;
#[cfg(test)]
mod tests;
mod view;

use crate::engine::{Human, Limit, Peek, Query, QueryResult, Shape};
use app::{App, Cmd, Msg, PAGE};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::Size;
use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Stdout};
use std::pin::Pin;

/// Runs until the human quits. `open` is what `peek open` was given. The terminal is restored
/// on every way out: quitting, an error, or a panic.
pub async fn run(peek: Peek<Human>, open: Option<&str>) -> io::Result<()> {
    let (_restore, mut terminal) = start()?;
    let size = terminal.size()?;
    let (mut app, cmds) = App::start(peek.list(), open, size);
    let mut queue = VecDeque::from(cmds);
    let mut events = events();
    let mut running: Option<Pin<Box<dyn Future<Output = Msg> + '_>>> = None;
    loop {
        terminal.draw(|frame| view::render(frame, &app))?;
        if app.quit {
            return Ok(());
        }
        if running.is_none() {
            running = queue
                .pop_front()
                .map(|cmd| Box::pin(exec(&peek, cmd)) as Pin<Box<dyn Future<Output = Msg>>>);
        }
        let msg = tokio::select! {
            msg = async { running.as_mut().expect("guarded by the branch condition").await },
                if running.is_some() => {
                running = None;
                msg
            }
            event = events.recv() => match event.map(message) {
                Some(Some(msg)) => msg,
                Some(None) => continue,
                None => return Ok(()),
            },
        };
        queue.extend(app::update(&mut app, msg));
    }
}

fn message(event: Event) -> Option<Msg> {
    #[cfg(feature = "demo")]
    if let Event::Key(key) = &event
        && key.code == ratatui::crossterm::event::KeyCode::F(12)
    {
        panic!("demo panic on F12, to show the terminal is restored before this prints");
    }
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => Some(Msg::Key(key)),
        Event::Paste(text) => Some(Msg::Paste(text)),
        Event::Resize(width, height) => Some(Msg::Resize(Size { width, height })),
        _ => None,
    }
}

/// Terminal events, read on their own thread so a slow request never stops a keypress.
fn events() -> tokio::sync::mpsc::UnboundedReceiver<Event> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        while let Ok(event) = event::read() {
            if tx.send(event).is_err() {
                break;
            }
        }
    });
    rx
}

/// Puts the terminal back as it was when dropped.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        restore();
    }
}

/// Raw mode, the alternate screen, and bracketed paste, so a paste arrives as text instead of
/// keystrokes that could edit or write. A panic restores the terminal before its message
/// prints.
fn start() -> io::Result<(Restore, Terminal<CrosstermBackend<Stdout>>)> {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        report(info);
    }));
    let restore = Restore;
    enable_raw_mode()?;
    execute!(terminal_out(), EnterAlternateScreen, EnableBracketedPaste)?;
    let terminal = Terminal::new(CrosstermBackend::new(terminal_out()))?;
    Ok((restore, terminal))
}

fn restore() {
    let _ = execute!(
        terminal_out(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        Show
    );
    let _ = disable_raw_mode();
}

#[expect(
    clippy::disallowed_methods,
    reason = "the TUI draws on the terminal, and Human::at_terminal proved stdout is one, so this \
              is never peek mcp's channel"
)]
fn terminal_out() -> Stdout {
    io::stdout()
}

/// Runs one command against the engine and answers with the message it produces.
async fn exec(peek: &Peek<Human>, cmd: Cmd) -> Msg {
    match cmd {
        Cmd::Describe(sheet) => {
            let result = peek.describe(&sheet).await;
            Msg::Described { sheet, result }
        }
        Cmd::Page {
            sheet,
            tab,
            id,
            page,
            cursor,
        } => {
            let query = Query {
                tab,
                filters: Vec::new(),
                shape: Shape::Rows {
                    select: Vec::new(),
                    limit: Limit::new(PAGE),
                    cursor,
                },
            };
            let result = peek.query(&sheet, query).await.map(|result| {
                let QueryResult::Rows(rows) = result else {
                    unreachable!("a rows query answers with rows")
                };
                rows
            });
            Msg::Page {
                tab: id,
                page,
                result,
            }
        }
        Cmd::Propose(sheet, edit) => Msg::Proposed(peek.propose(&sheet, edit).await),
        Cmd::Apply(proposal) => Msg::Applied(peek.apply(&proposal).await),
        Cmd::Pending { open } => Msg::Pending {
            open,
            result: peek.pending(),
        },
        Cmd::Approve(change) => Msg::Decided {
            change,
            result: peek.approve(change).await,
        },
        Cmd::Reject(change) => Msg::Decided {
            change,
            result: peek.reject(change),
        },
    }
}
