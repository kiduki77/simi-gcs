use std::process::ExitCode;

const USAGE: &str = "usage: cargo xtask <gen|graph>";

enum Command {
    Gen,
    Graph,
}

impl Command {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "gen" => Some(Self::Gen),
            "graph" => Some(Self::Graph),
            _ => None,
        }
    }

    fn run(&self) -> ExitCode {
        let name = match self {
            Self::Gen => "gen",
            Self::Graph => "graph",
        };
        println!("xtask {name}: not implemented");
        ExitCode::SUCCESS
    }
}

fn main() -> ExitCode {
    let Some(command) = std::env::args().nth(1).as_deref().and_then(Command::parse) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    command.run()
}
