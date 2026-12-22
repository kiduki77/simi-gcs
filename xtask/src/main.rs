mod graph;
mod guard_sites;
mod openapi;

use std::process::ExitCode;

const USAGE: &str = "usage: cargo xtask <gen|graph|guard-sites>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.split_first() {
        Some((command, rest)) if command == "gen" => openapi::run(rest),
        Some((command, rest)) if command == "graph" => graph::run(rest),
        Some((command, rest)) if command == "guard-sites" => guard_sites::run(rest),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
