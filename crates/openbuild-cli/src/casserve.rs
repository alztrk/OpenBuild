//! The `cas-serve` subcommand: hosts a remote CAS directory over HTTP
//! (`GET`/`PUT /blobs/<hash>`, `/actions/<key>.json`) for team/CI sharing
//! via `OPENBUILD_REMOTE_CAS`.

use std::path::PathBuf;

use openbuild_cas::CasHttpServer;
use openbuild_pkg::PkgConfig;

/// Usage text of the `cas-serve` subcommand.
pub const USAGE: &str = "\
Usage: openbuild cas-serve [OPTIONS]

Options:
  --root <PATH>  Directory holding blobs/ and actions/ (default: ~/.openbuild/cache/remote)
  --bind <ADDR>  Listen address (default: 127.0.0.1:7878)
  -h, --help     Print this help

Clients point at this server with OPENBUILD_REMOTE_CAS=http://<addr>.";

/// Runs the `cas-serve` subcommand (blocks until killed).
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut root: Option<PathBuf> = None;
    let mut bind = "127.0.0.1:7878".to_owned();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--root" => {
                root = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "missing value for `--root`".to_owned())?,
                ));
            }
            "--bind" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for `--bind`".to_owned())?;
                bind.clone_from(value);
            }
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    let root = root.unwrap_or_else(|| PkgConfig::from_env().home.join("cache").join("remote"));
    let (server, addr) = CasHttpServer::bind(&root, &bind).map_err(|error| error.to_string())?;
    println!("cas-serve: http://{addr} serving {}", root.display());
    println!("clients: OPENBUILD_REMOTE_CAS=http://{addr} openbuild build");
    server.run();
    Ok(())
}
