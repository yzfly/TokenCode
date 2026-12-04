#![recursion_limit = "256"]

mod account;
mod agent;
mod auth;
mod calltrace;
mod cancel;
mod cli;
mod cliargs;
mod compaction;
mod config;
mod control;
mod daemon;
mod export;
mod connections;
mod gitflow;
mod home;
mod hooks;
mod markdown;
mod modelicons;
mod models;
mod mcp;
mod pricing;
mod progress;
mod providers;
mod pyjson;
mod session;
mod sessions;
mod settings;
mod shellenv;
mod server;
mod skills;
mod snapshots;
mod stats;
mod suggestions;
mod terminals;
mod tracecmd;
mod tui;
mod turn;
mod usercommands;
mod wberror;
mod webui;
mod workbench;

fn main() {
    std::process::exit(cli::main(std::env::args().skip(1).collect()));
}
