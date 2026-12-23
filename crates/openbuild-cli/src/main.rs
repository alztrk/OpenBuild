//! The `openbuild` command-line interface.

use std::process::ExitCode;

/// Usage text shared by `--help` and error output.
const USAGE: &str = "\
Reproducible builds, from manifest to artifact.

Usage: openbuild [OPTIONS]

Options:
  -h, --help     Print help
  -V, --version  Print version";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);

    match args.next().as_deref() {
        None | Some("-h" | "--help") => {
            print_help();
            ExitCode::SUCCESS
        }
        Some("-V" | "--version") => {
            println!("openbuild {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("error: unrecognized argument `{other}`");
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
