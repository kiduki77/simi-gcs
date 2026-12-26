use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match simi_predictor::helper::Args::parse(&args) {
        Some(args) => simi_predictor::helper::main(&args),
        None => {
            eprintln!("usage: simi-predictor --dir <dir> --archive-root <root> --models <models>");
            ExitCode::from(2)
        }
    }
}
