#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "phase 1 builds the engine alone; the TUI and MCP surfaces that call it land next"
    )
)]

mod audit;
mod auth;
mod config;
mod engine;
mod net;

fn main() {}
