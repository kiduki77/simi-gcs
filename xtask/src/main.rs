mod graph;

use std::process::ExitCode;

const USAGE: &str = "usage: cargo xtask <gen|graph>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.split_first() {
        Some((command, _)) if command == "gen" => {
            println!("xtask gen: not implemented");
            ExitCode::SUCCESS
        }
        Some((command, rest)) if command == "graph" => graph::run(rest),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
