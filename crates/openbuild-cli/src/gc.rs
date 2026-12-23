//! The `gc` subcommand for cleaning the global BLAKE3 AC/CAS.

use std::time::Duration;

use openbuild_cas::{Cas, GcPolicy};
use openbuild_pkg::PkgConfig;

/// Usage text of the `gc` subcommand.
pub const USAGE: &str = "\
Usage: openbuild gc [OPTIONS]

Options:
  --max-size <SIZE>  Maximum retained CAS size (e.g. 15G, 512M, 100K; default: 15G)
  --max-age <DAYS>   Remove action entries older than DAYS days
  --dry-run          Report what would be removed without deleting files
  -h, --help         Print this help";

/// Options accepted by `openbuild gc`.
#[derive(Debug, Clone, Default)]
pub struct GcOptions {
    /// Maximum retained CAS blob size in bytes.
    pub max_size_bytes: Option<u64>,
    /// Maximum age of action cache entries in days.
    pub max_age_days: Option<u64>,
    /// Report only without removing files.
    pub dry_run: bool,
}

/// Runs the `gc` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let mut policy = GcPolicy {
        dry_run: options.dry_run,
        ..GcPolicy::default()
    };
    if let Some(max_size) = options.max_size_bytes {
        policy.max_size_bytes = max_size;
    }
    if let Some(days) = options.max_age_days {
        policy.max_age = Some(Duration::from_secs(days.saturating_mul(86_400)));
    }

    let cas_root = PkgConfig::from_env().home.join("cache").join("cas");
    let cas = Cas::new(cas_root);
    let report = cas.gc(policy).map_err(|error| error.to_string())?;
    let verb = if options.dry_run {
        "would remove"
    } else {
        "removed"
    };

    println!(
        "gc: {verb} {} actions, {} blobs, {} temp files ({}); retained {}",
        report.removed_actions,
        report.removed_blobs,
        report.removed_temp_files,
        format_bytes(report.freed_bytes),
        format_bytes(report.retained_bytes)
    );

    Ok(())
}

fn parse_args(args: &[String]) -> Result<GcOptions, String> {
    let mut options = GcOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--max-size" => {
                let raw = next_value(&mut iter, arg)?;
                options.max_size_bytes = Some(parse_size(raw)?);
            }
            "--max-age" => {
                let raw = next_value(&mut iter, arg)?;
                let days: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid day count `{raw}` for `{arg}`"))?;
                options.max_age_days = Some(days);
            }
            "--dry-run" => options.dry_run = true,
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    Ok(options)
}

fn parse_size(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    let (digits, multiplier) = if let Some(rest) = trimmed
        .strip_suffix("GiB")
        .or_else(|| trimmed.strip_suffix('G'))
        .or_else(|| trimmed.strip_suffix('g'))
    {
        (rest, 1024_u64 * 1024 * 1024)
    } else if let Some(rest) = trimmed
        .strip_suffix("MiB")
        .or_else(|| trimmed.strip_suffix('M'))
        .or_else(|| trimmed.strip_suffix('m'))
    {
        (rest, 1024_u64 * 1024)
    } else if let Some(rest) = trimmed
        .strip_suffix("KiB")
        .or_else(|| trimmed.strip_suffix('K'))
        .or_else(|| trimmed.strip_suffix('k'))
    {
        (rest, 1024_u64)
    } else if let Some(rest) = trimmed
        .strip_suffix('B')
        .or_else(|| trimmed.strip_suffix('b'))
    {
        (rest, 1_u64)
    } else {
        (trimmed, 1_u64)
    };

    let value: u64 = digits
        .trim()
        .parse()
        .map_err(|_| format!("invalid size `{raw}`"))?;
    Ok(value.saturating_mul(multiplier))
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;

    let (unit, label) = if bytes >= GIB {
        (GIB, "GiB")
    } else if bytes >= MIB {
        (MIB, "MiB")
    } else if bytes >= KIB {
        (KIB, "KiB")
    } else {
        return format!("{bytes} B");
    };

    let whole = bytes / unit;
    let frac = ((bytes % unit) * 100) / unit;
    format!("{whole}.{frac:02} {label}")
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
    use super::{parse_args, parse_size};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_human_sizes() {
        assert_eq!(parse_size("512"), Ok(512));
        assert_eq!(parse_size("2K"), Ok(2048));
        assert_eq!(parse_size("4MiB"), Ok(4 * 1024 * 1024));
        assert_eq!(parse_size("10G"), Ok(10 * 1024 * 1024 * 1024));
        assert!(parse_size("nope").is_err());
    }

    #[test]
    fn parses_flags() {
        let options =
            parse_args(&args(&["--max-size", "1G", "--max-age", "7", "--dry-run"])).expect("args");
        assert_eq!(options.max_size_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(options.max_age_days, Some(7));
        assert!(options.dry_run);
        assert!(parse_args(&args(&["--bogus"])).is_err());
    }
}
