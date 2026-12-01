//! `peek open` and bare `peek`: a terminal UI for a human. `app` holds the state and every
//! transition, `view` draws it, and this shell runs each command against `Peek<Human>`.

mod app;
#[cfg(test)]
mod tests;
mod view;

use crate::engine::{Human, Limit, Peek, Query, QueryResult, Shape};
use app::{Cmd, Msg, PAGE};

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
    }
}
