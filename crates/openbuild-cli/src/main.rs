//! The `openbuild` command-line interface.

mod tree;

use std::process::ExitCode;

/// Usage text shared by `--help` and error output.
const USAGE: &str = "\
Reproducible builds, from manifest to artifact.

Usage: openbuild [COMMAND] [OPTIONS]

Commands:
  tree  Display the dependency tree

Options:
  -h, --help     Print help
  -V, --version  Print version";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        None | Some("-h" | "--help") => {
            print_help();
            ExitCode::SUCCESS
        }
        Some("-V" | "--version") => {
            println!("openbuild {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("tree") => match tree::run(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
        },
        Some(other) => {
            eprintln!("error: unrecognized command `{other}`");
            eprintln!();
            print_help();
            ExitCode::from(2)
        }
    }
}

/// Prints the CLI help text.
fn print_help() {
    println!("openbuild {}\n{USAGE}", env!("CARGO_PKG_VERSION"));
}

#[cfg(test)]
mod tests {
    use super::USAGE;

    #[test]
    fn usage_mentions_the_binary() {
        assert!(USAGE.contains("Usage: openbuild"));
    }
}
