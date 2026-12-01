#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the edit path waits for the TUI, which lands next"
    )
)]

mod audit;
mod auth;
mod cli;
mod config;
mod engine;
mod mcp;
mod net;
mod text;
mod tui;

use std::process::ExitCode;

fn main() -> ExitCode {
    let cli = <cli::Cli as clap::Parser>::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("peek: could not start: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(cli::run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("peek: {e}");
            ExitCode::FAILURE
        }
    }
}
