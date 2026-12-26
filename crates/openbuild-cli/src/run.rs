//! The `run` subcommand.

use std::ffi::OsStr;
use std::path::PathBuf;

use crate::build::{self, BuildOptions};

/// Usage text of the `run` subcommand.
pub const USAGE: &str = "\
Usage: openbuild run [OPTIONS] [-- ARGS...]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple or custom *.json spec path (host only)
  --release               Build with optimizations
  --target-dir <PATH>     Artifact directory (default: $OPENBUILD_TARGET_DIR or <workspace>/target)
  -j, --jobs <N>          Number of parallel jobs (default: available CPUs)
  --single-core           Single-core preset (-j 1, one codegen unit, no LTO)
  --codegen-backend <B>   Codegen backend: llvm (default) or cranelift
  --bin <NAME>            Binary to run when the package has several
  -h, --help              Print this help

Everything after `--` is passed to the program.";

/// Options accepted by `openbuild run`.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Build options shared with `openbuild build`.
    pub build: BuildOptions,
    /// Binary to run.
    pub bin: Option<String>,
    /// Arguments forwarded to the program.
    pub program_args: Vec<String>,
}

/// Runs the `run` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let (plan, toolchain) = build::prepare(&options.build)?;
    plan.build_with_jobs(&toolchain, build::jobs_for(&options.build))
        .map_err(|error| error.to_string())?;

    let executables = plan.executables();
    let executable = match &options.bin {
        Some(name) => executables
            .iter()
            .find(|path| path.file_stem() == Some(OsStr::new(name)))
            .ok_or_else(|| format!("no binary named `{name}` was built"))?,
        None => match executables.as_slice() {
            [single] => single,
            [] => return Err("the workspace has no binary target to run".to_owned()),
            _ => {
                return Err(
                    "several binaries were built; select one with `--bin <NAME>`".to_owned(),
                );
            }
        },
    };

    plan.run(executable, &options.program_args)
        .map_err(|error| error.to_string())
}

fn parse_args(args: &[String]) -> Result<RunOptions, String> {
    let mut options = RunOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => {
                options.program_args.extend(iter.cloned());
                break;
            }
            "--manifest-path" => {
                options.build.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--target" => options.build.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--release" => options.build.release = true,
            "--target-dir" => {
                options.build.target_dir = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "-j" | "--jobs" => {
                let raw = next_value(&mut iter, arg)?;
                let parsed: usize = raw
                    .parse()
                    .map_err(|_| format!("invalid value `{raw}` for `{arg}`"))?;
                if parsed == 0 {
                    return Err(format!("`{arg}` must be at least 1"));
                }
                options.build.jobs = Some(parsed);
            }
            "--single-core" => options.build.single_core = true,
            "--codegen-backend" => {
                options.build.codegen_backend = Some(next_value(&mut iter, arg)?.to_owned());
            }
            other if other.starts_with("--codegen-backend=") => {
                options.build.codegen_backend =
                    Some(other["--codegen-backend=".len()..].to_owned());
            }
            "--bin" => options.bin = Some(next_value(&mut iter, arg)?.to_owned()),
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    Ok(options)
}

fn next_value<'a>(
    iter: &mut impl Iterator<Item = &'a String>,
    flag: &str,
) -> Result<&'a str, String> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn separates_program_arguments() {
        let options = parse_args(&args(&[
            "--release",
            "--bin",
            "app",
            "--",
            "--flag",
            "value",
        ]))
        .expect("valid args");

        assert!(options.build.release);
        assert_eq!(options.bin.as_deref(), Some("app"));
        assert_eq!(options.program_args, ["--flag", "value"]);
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert!(parse_args(&args(&["--nope"])).is_err());
    }
}
