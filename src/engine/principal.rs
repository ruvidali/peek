//! Who is calling, as a type. `peek mcp` holds a `Peek<Agent>` and the TUI a `Peek<Human>`.
//! Writes exist only on `impl Peek<Human>`, so MCP code cannot name one.

use crate::auth::Scope;

mod sealed {
    pub trait Sealed {}
}

pub trait Principal: sealed::Sealed {
    const KIND: PrincipalKind;
    /// The widest scope this principal's process may hold. A constant, so no config value
    /// can raise it.
    const CEILING: Scope;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalKind {
    Human,
    Agent,
}

pub struct Agent;

/// Built only at an interactive terminal, which an MCP stdio process cannot provide. A
/// guardrail against the MCP surface, not a boundary against an agent with a shell.
pub struct Human {
    _private: (),
}

impl Human {
    /// `None` unless stdin and stdout are both terminals.
    #[expect(
        clippy::disallowed_methods,
        reason = "asks whether stdout is a terminal and writes nothing"
    )]
    pub fn at_terminal() -> Option<Self> {
        use std::io::IsTerminal;
        let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        interactive.then_some(Human { _private: () })
    }

    #[cfg(test)]
    pub fn for_test() -> Self {
        Human { _private: () }
    }
}

impl sealed::Sealed for Agent {}
impl sealed::Sealed for Human {}

impl Principal for Agent {
    const KIND: PrincipalKind = PrincipalKind::Agent;
    const CEILING: Scope = Scope::ReadOnly;
}

impl Principal for Human {
    const KIND: PrincipalKind = PrincipalKind::Human;
    const CEILING: Scope = Scope::ReadWrite;
}

const _: () = assert!(
    matches!(Agent::CEILING, Scope::ReadOnly),
    "agents never hold a write scope"
);
