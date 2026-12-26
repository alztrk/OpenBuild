//! The `openbuild` command-line interface.

mod add;
mod audit;
mod bench;
mod build;
mod casserve;
mod clean;
mod clippy;
mod doc;
mod doctor;
mod fetch;
mod fmt;
mod gc;
mod ide;
mod init;
mod lockops;
mod metadata;
mod new;
mod remove;
mod run;
mod scaffold;
mod selfupdate;
mod test;
mod timings;
mod tree;
mod update;
mod vendor;

use std::process::ExitCode;

/// Usage text shared by `--help` and error output.
const USAGE: &str = "\
Reproducible builds, from manifest to artifact.

Usage: openbuild [COMMAND] [OPTIONS]

Commands:
  init      Create a new OpenBuild project
  new       Create a new OpenBuild project package
  add       Add dependencies to a package manifest
  remove    Remove dependencies from a package manifest
  update    Update the lockfile to the latest matching versions
  tree      Display the dependency tree
  fetch     Resolve and download dependencies
  build     Compile the workspace
  check     Type-check the workspace
  run       Compile and run a binary
  test      Compile and run the test suites
  clean     Remove build artifacts
  gc        Prune the global BLAKE3 AC/CAS cache
  timings   Report prepare, plan and build timings
  doctor    Print environment and workspace diagnostics
  metadata  Print Cargo-compatible machine-readable metadata
  doc       Build HTML documentation for workspace members
  vendor    Copy all registry dependency sources into vendor/
  self-update  Update openbuild from GitHub releases
  bench       Measure cold and warm build times on this workspace
  cas-serve   Serve a remote CAS directory over HTTP
  audit       License policy and advisory scan over the lockfile
  ide       Editor integration (rust-project.json)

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
        Some("tree") => finish(tree::run(&args[1..])),
        Some("fetch") => finish(fetch::run(&args[1..])),
        Some("build") => finish(build::run(&args[1..])),
        Some("check") => finish(build::run_check(&args[1..])),
        Some("clippy") => finish(clippy::run(&args[1..])),
        Some("fmt") => finish(fmt::run(&args[1..])),
        Some("run") => finish(run::run(&args[1..])),
        Some("test") => finish(test::run(&args[1..])),
        Some("clean") => finish(clean::run(&args[1..])),
        Some("gc") => finish(gc::run(&args[1..])),
        Some("init") => finish(init::run(&args[1..])),
        Some("new") => finish(new::run(&args[1..])),
        Some("add") => finish(add::run(&args[1..])),
        Some("remove") => finish(remove::run(&args[1..])),
        Some("update") => finish(update::run(&args[1..])),
        Some("timings") => finish(timings::run(&args[1..])),
        Some("doctor") => finish(doctor::run(&args[1..])),
        Some("metadata") => finish(metadata::run(&args[1..])),
        Some("doc") => finish(doc::run(&args[1..])),
        Some("vendor") => finish(vendor::run(&args[1..])),
        Some("self-update") => finish(selfupdate::run(&args[1..])),
        Some("bench") => finish(bench::run(&args[1..])),
        Some("cas-serve") => finish(casserve::run(&args[1..])),
        Some("audit") => finish(audit::run(&args[1..])),
        Some("ide") => finish(ide::run(&args[1..])),
        Some(other) => {
            eprintln!("error: unrecognized command `{other}`");
            eprintln!();
            print_help();
            ExitCode::from(2)
        }
    }
}

/// Converts a subcommand result into the process exit code.
fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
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
