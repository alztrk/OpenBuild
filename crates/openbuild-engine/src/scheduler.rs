//! Critical-path parallel DAG scheduler with `rustc` pipelining, global
//! BLAKE3 AC/CAS reuse, zero-clone worker borrows, and `jobserver` coordination.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use openbuild_buildscript::BuildScriptOutput;
use openbuild_cas::Cas;
use openbuild_pkg::PkgConfig;
use openbuild_resolve::PackageKey;
use openbuild_toolchain::Toolchain;
use serde::Deserialize;

use crate::fingerprint::{
    ArtifactIndex, FingerprintStore, HashCache, SavedBuildScriptOutput, SourceListStore,
    UnitFingerprint, compute_cas_action_key, compute_config_hash, compute_unit_hash,
    fetch_root_identity, hash_inputs, input_stamps, inputs_confined_to_root, is_fresh,
    script_output_hash, snapshot_build_script_watches,
};
use crate::profile::ProfileSettings;
use crate::{
    BuildError, BuildMode, BuildPlan, BuildReport, CrateType, DoctestOutcome, MessageFormat, Unit,
};

/// Subset of `rustc --error-format=json --json=artifacts,diagnostic-rendered-ansi`.
#[derive(Debug, Deserialize)]
#[serde(tag = "$message_type")]
enum RustcMessage {
    #[serde(rename = "artifact")]
    Artifact { artifact: String, emit: String },
    #[serde(rename = "diagnostic")]
    Diagnostic {
        #[serde(default)]
        rendered: Option<String>,
    },
    #[serde(other)]
    Other,
}

/// Borrowed job descriptor passed into a scoped worker thread (zero cloning of
/// `Unit`, `ProfileSettings`, or `rustflags`).
struct UnitJob<'a> {
    index: usize,
    unit: &'a Unit,
    meta: &'a UnitMeta,
    config_hash: String,
    rustflags: &'a [String],
    incremental_dir: &'a Path,
    extern_paths: Vec<(String, PathBuf)>,
    script_output: Option<BuildScriptOutput>,
    dep_metadata: Vec<(String, String)>,
    transitive_link_libs: Vec<String>,
    transitive_link_search: Vec<String>,
    out_dir: Option<PathBuf>,
    run_script_only: bool,
    /// The artifact was restored from the cache, so `rustc` must not run.
    skip_compile: bool,
    cas_action_key: Option<String>,
    /// How compiler diagnostics are reported for this run.
    message_format: MessageFormat,
}

/// Outcome reported back from a worker thread.
enum WorkerEvent {
    MetadataReady {
        index: usize,
        path: PathBuf,
    },
    Finished {
        index: usize,
        result: Box<Result<UnitOutcome, BuildError>>,
    },
}

struct UnitOutcome {
    artifact: Option<PathBuf>,
    meta_artifact: Option<PathBuf>,
    script_output: Option<BuildScriptOutput>,
    /// Fingerprint produced by a real compile, persisted by the main thread
    /// into the shared [`FingerprintStore`].
    fingerprint: Option<(PathBuf, UnitFingerprint)>,
    rebuilt: bool,
}

/// Per-unit graph metadata computed once before scheduling.
struct UnitMeta {
    mode: BuildMode,
    is_local: bool,
    profile_settings: ProfileSettings,
    unit_hash: String,
    /// Content identity of the package sources when the unit is cacheable.
    cas_source_id: Option<String>,
    direct_deps: Vec<usize>,
    build_script_dep: Option<usize>,
    /// Upstream `build.rs` units of direct normal dependencies whose `links`
    /// metadata must be available before this build script runs.
    linked_script_deps: Vec<usize>,
    transitive_lib_deps: Vec<usize>,
    dependents: Vec<usize>,
    priority: usize,
    deps_dir: PathBuf,
    fingerprint_path: PathBuf,
    dep_info_path: PathBuf,
    meta_artifact_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitState {
    Pending,
    Queued,
    Running,
    Done,
}

/// Executes `plan` in parallel with pipelining, local fingerprint skipping,
/// and global BLAKE3 AC/CAS reuse.
#[allow(clippy::too_many_lines)] // scheduler state machine kept together for clarity
pub(crate) fn execute_plan(
    plan: &BuildPlan,
    toolchain: &Toolchain,
    mode: BuildMode,
    jobs: usize,
    message_format: MessageFormat,
) -> Result<BuildReport, BuildError> {
    // Serialize builds that share a target directory (for example several
    // Git worktrees built with `--target-dir`).
    let _target_lock = crate::TargetLock::acquire(&plan.target_dir)?;

    // Proc-macro policy: a denied proc-macro must never reach rustc,
    // including via the action cache, so reject it before any unit runs.
    for unit in &plan.units {
        if unit.crate_type == CrateType::ProcMacro
            && crate::buildscript_policy::proc_macro_denied(&unit.package.name)
        {
            return Err(BuildError::ProcMacroDenied {
                package: unit.package.name.clone(),
                env: crate::buildscript_policy::PROCMACRO_ENV_VAR,
            });
        }
    }

    let profile_dir = plan.target_dir.join(plan.profile.directory());
    let deps_dir = profile_dir.join("deps");
    let fp_dir = profile_dir.join(".fingerprint");
    let incremental_dir = profile_dir.join("incremental");
    std::fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
        path: deps_dir.clone(),
        source,
    })?;
    std::fs::create_dir_all(&fp_dir).map_err(|source| BuildError::Io {
        path: fp_dir.clone(),
        source,
    })?;

    let rustflags = crate::rustflags(
        std::env::var("CARGO_ENCODED_RUSTFLAGS").ok().as_deref(),
        std::env::var("RUSTFLAGS").ok().as_deref(),
    );
    let jobs = jobs.max(1);
    let jobserver = jobserver::Client::new(jobs).ok();
    let cas = Cas::with_remote_env(PkgConfig::from_env().home.join("cache").join("cas"));
    let hash_cache = HashCache::with_disk(&fp_dir.join("hash-cache.json"));
    let trace_started = std::time::Instant::now();
    let trace_on = std::env::var_os("OPENBUILD_TRACE").is_some();

    let (metas, file_stamps) = build_unit_metas(
        plan,
        mode,
        &deps_dir,
        &fp_dir,
        &rustflags,
        toolchain,
        &hash_cache,
    )?;
    if std::env::var_os("OPENBUILD_TRACE").is_some() {
        eprintln!("[trace] build_unit_metas: {:?}", trace_started.elapsed());
    }
    let count = plan.units.len();
    if count == 0 {
        return Ok(BuildReport {
            compiled: 0,
            cached: 0,
        });
    }

    // Drop incremental sessions of crates that are no longer part of the
    // workspace, keeping recent ones in case another build is still using them.
    let live_sessions: BTreeSet<String> = plan
        .units
        .iter()
        .zip(&metas)
        .filter(|(_, meta)| {
            meta.is_local && meta.profile_settings.incremental && meta.mode == BuildMode::Build
        })
        .map(|(unit, _)| unit.crate_name.clone())
        .collect();
    prune_incremental(
        &incremental_dir,
        &live_sessions,
        std::time::Duration::from_hours(7 * 24),
    );

    let artifact_index = ArtifactIndex::default();
    let fingerprints = FingerprintStore::new(&fp_dir);
    let mut states = vec![UnitState::Pending; count];
    let mut meta_paths: Vec<Option<PathBuf>> = vec![None; count];
    let mut link_artifacts: Vec<Option<PathBuf>> = vec![None; count];
    let mut rebuilt_flags = vec![false; count];
    let mut cas_keys: Vec<Option<String>> = vec![None; count];
    let mut script_outputs: BTreeMap<PackageKey, BuildScriptOutput> = BTreeMap::new();
    let mut cached_count = 0usize;
    let mut compiled_count = 0usize;
    let mut in_flight = 0usize;
    let mut unit_started: Vec<Option<std::time::Instant>> = vec![None; count];
    let mut measured: Vec<Option<u64>> = vec![None; count];
    let mut ready_heap: BinaryHeap<(usize, Reverse<usize>)> = BinaryHeap::new();
    let mut deferred: Vec<usize> = Vec::new();

    for index in 0..count {
        if is_ready(
            index,
            &plan.units,
            &metas,
            &states,
            &meta_paths,
            &link_artifacts,
        ) {
            states[index] = UnitState::Queued;
            ready_heap.push((metas[index].priority, Reverse(index)));
        }
    }

    let (tx, rx) = mpsc::channel::<WorkerEvent>();

    std::thread::scope(|scope| -> Result<(), BuildError> {
        loop {
            while let Some((_, Reverse(index))) = ready_heap.pop() {
                if states[index] != UnitState::Queued {
                    continue;
                }

                let unit = &plan.units[index];
                let meta = &metas[index];

                let any_dep_rebuilt = meta
                    .direct_deps
                    .iter()
                    .chain(meta.build_script_dep.iter())
                    .chain(meta.linked_script_deps.iter())
                    .any(|&dep| rebuilt_flags[dep]);

                // A dependency that is still running is guaranteed to be
                // rebuilt, so freshness can only be checked once every
                // dependency is Done.
                let dep_hashes_ready = meta
                    .direct_deps
                    .iter()
                    .chain(meta.build_script_dep.iter())
                    .chain(meta.linked_script_deps.iter())
                    .all(|&dep| states[dep] == UnitState::Done);

                // Dependency unit hashes are stable across runs (they only
                // depend on the plan), unlike hashes of compiled inputs, which
                // are not known yet while a dependency is still pipelining.
                // Rebuilt dependencies are handled separately through
                // `any_dep_rebuilt`.
                let dep_config_hashes: Vec<String> = meta
                    .direct_deps
                    .iter()
                    .chain(meta.build_script_dep.iter())
                    .chain(meta.linked_script_deps.iter())
                    .map(|&dep| metas[dep].unit_hash.clone())
                    .collect();

                let script_output = if unit.crate_type == CrateType::BuildScript {
                    None
                } else {
                    script_outputs.get(&unit.package).cloned()
                };

                let config_hash = compute_config_hash(
                    &meta.unit_hash,
                    script_output.as_ref(),
                    &dep_config_hashes,
                );

                // The action key is content-addressed: package sources, every
                // dependency artifact and the build script output all feed it.
                let dep_cas_keys: Vec<Option<String>> = meta
                    .direct_deps
                    .iter()
                    .chain(meta.build_script_dep.iter())
                    .chain(meta.linked_script_deps.iter())
                    .map(|&dep| cas_keys[dep].clone())
                    .collect();
                let script_hash = script_outputs.get(&unit.package).map(script_output_hash);
                let cas_key = meta.cas_source_id.as_ref().and_then(|source| {
                    dep_cas_keys.iter().all(Option::is_some).then(|| {
                        compute_cas_action_key(
                            &meta.unit_hash,
                            source,
                            &dep_cas_keys,
                            script_hash.as_deref(),
                        )
                    })
                });
                if unit.crate_type != CrateType::BuildScript {
                    cas_keys[index].clone_from(&cas_key);
                }

                // Fast path 1: local fingerprint hit (no dependency rebuilt).
                if !any_dep_rebuilt
                    && dep_hashes_ready
                    && let Some(saved) = fingerprints.get(&meta.fingerprint_path)
                    && is_fresh(
                        &saved,
                        &config_hash,
                        &unit.package_root,
                        &hash_cache,
                        &artifact_index,
                        &file_stamps,
                    )
                {
                    mark_cached(
                        index,
                        unit,
                        meta,
                        saved,
                        &mut states,
                        &mut cached_count,
                        &mut rebuilt_flags,
                        &mut link_artifacts,
                        &mut meta_paths,
                        &mut script_outputs,
                        &mut cas_keys,
                    );
                    enqueue_dependents(
                        index,
                        &plan.units,
                        &metas,
                        &mut states,
                        &meta_paths,
                        &link_artifacts,
                        &mut ready_heap,
                    );
                    continue;
                }

                // Fast path 2: global BLAKE3 AC/CAS hit (shared across
                // worktrees and homes).
                let mut restored_script = false;
                if let Some(cas_key) = &cas_key
                    && let Ok(Some(restored)) = cas.restore_action(cas_key, &meta.deps_dir)
                {
                    let link_path = restored.get("link").cloned();
                    let meta_path = restored.get("meta").cloned();
                    let dep_info_path = restored.get("dep-info").cloned();
                    // Fail open: a truncated or empty artifact is treated
                    // as a cache miss and compiled normally.
                    let usable = link_path.iter().chain(meta_path.iter()).all(|path| {
                        path.metadata()
                            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
                    });
                    let primary = usable
                        .then(|| link_path.as_ref().or(meta_path.as_ref()))
                        .flatten();
                    if let Some(primary) = primary {
                        if unit.crate_type == CrateType::BuildScript {
                            // The script binary comes from the cache, but
                            // the script still runs to regenerate OUT_DIR.
                            if let Some(output) = &unit.output {
                                if let Some(parent) = output.parent() {
                                    std::fs::create_dir_all(parent).map_err(|source| {
                                        BuildError::Io {
                                            path: parent.to_path_buf(),
                                            source,
                                        }
                                    })?;
                                }
                                std::fs::rename(primary, output).map_err(|source| {
                                    BuildError::Io {
                                        path: output.clone(),
                                        source,
                                    }
                                })?;
                                restored_script = true;
                            }
                        } else {
                            // Binary artifacts are restored under a hashed name
                            // in `deps`; move them where the CLI expects them.
                            let primary =
                                if matches!(unit.crate_type, CrateType::Bin | CrateType::Test) {
                                    match &unit.output {
                                        Some(output) => {
                                            if let Some(parent) = output.parent() {
                                                std::fs::create_dir_all(parent).map_err(
                                                    |source| BuildError::Io {
                                                        path: parent.to_path_buf(),
                                                        source,
                                                    },
                                                )?;
                                            }
                                            std::fs::rename(primary, output).map_err(|source| {
                                                BuildError::Io {
                                                    path: output.clone(),
                                                    source,
                                                }
                                            })?;
                                            output.clone()
                                        }
                                        None => primary.clone(),
                                    }
                                } else {
                                    primary.clone()
                                };
                            // A restored dep-info can list paths from another
                            // worktree, so it must not make the local
                            // fingerprint look fresh.
                            let inputs = if meta.is_local {
                                BTreeMap::new()
                            } else {
                                hash_inputs(
                                    dep_info_path.as_deref().unwrap_or(&meta.dep_info_path),
                                    &unit.src_path,
                                    &unit.package_root,
                                    &hash_cache,
                                )
                            };
                            let mut artifacts = vec![primary.to_string_lossy().into_owned()];
                            if let Some(meta_file) = &meta_path {
                                let meta_str = meta_file.to_string_lossy().into_owned();
                                if !artifacts.contains(&meta_str) {
                                    artifacts.push(meta_str);
                                }
                            }
                            let stamps = input_stamps(&inputs);
                            let saved = UnitFingerprint {
                                config_hash: config_hash.clone(),
                                inputs,
                                input_stamps: stamps,
                                artifacts,
                                script_output: None,
                                watched_env: BTreeMap::default(),
                                watched_paths: BTreeMap::default(),
                            };
                            fingerprints.insert(&meta.fingerprint_path, saved.clone());
                            mark_cached(
                                index,
                                unit,
                                meta,
                                saved,
                                &mut states,
                                &mut cached_count,
                                &mut rebuilt_flags,
                                &mut link_artifacts,
                                &mut meta_paths,
                                &mut script_outputs,
                                &mut cas_keys,
                            );
                            enqueue_dependents(
                                index,
                                &plan.units,
                                &metas,
                                &mut states,
                                &meta_paths,
                                &link_artifacts,
                                &mut ready_heap,
                            );
                            continue;
                        }
                    }
                }

                if in_flight >= jobs {
                    deferred.push(index);
                    continue;
                }

                let run_script_only = unit.crate_type == CrateType::BuildScript
                    && !any_dep_rebuilt
                    && dep_hashes_ready
                    && fingerprints
                        .get(&meta.fingerprint_path)
                        .is_some_and(|saved| {
                            saved.config_hash == config_hash
                                && !saved.artifacts.is_empty()
                                && saved.artifacts.iter().all(|p| Path::new(p).is_file())
                                && saved.inputs.iter().all(|(p, expected)| {
                                    hash_cache.hash_path(Path::new(p)).ok().as_ref()
                                        == Some(expected)
                                })
                        });

                let extern_paths =
                    build_extern_paths(unit, meta, &plan.units, &meta_paths, &link_artifacts)?;
                let (transitive_link_libs, transitive_link_search) =
                    collect_transitive_link_flags(unit, meta, &plan.units, &script_outputs);
                let dep_metadata = if unit.crate_type == CrateType::BuildScript {
                    collect_dep_metadata(unit, meta, &plan.units, &script_outputs)
                } else {
                    Vec::new()
                };
                let out_dir = if unit.crate_type != CrateType::BuildScript
                    && script_outputs.contains_key(&unit.package)
                {
                    Some(plan.build_out_dir(&unit.package))
                } else {
                    None
                };

                let job = UnitJob {
                    index,
                    unit,
                    meta,
                    config_hash,
                    rustflags: &rustflags,
                    incremental_dir: &incremental_dir,
                    extern_paths,
                    script_output,
                    dep_metadata,
                    transitive_link_libs,
                    transitive_link_search,
                    out_dir,
                    run_script_only,
                    skip_compile: restored_script,
                    cas_action_key: cas_key,
                    message_format,
                };

                states[index] = UnitState::Running;
                in_flight += 1;
                unit_started[index] = Some(std::time::Instant::now());
                if trace_on {
                    eprintln!(
                        "TRACE	start	{}	{}	{}",
                        index,
                        unit.crate_name,
                        trace_started.elapsed().as_millis()
                    );
                }

                let tx_worker = tx.clone();
                let jobserver_ref = jobserver.as_ref();
                let cas_ref = &cas;
                let hash_cache_ref = &hash_cache;
                scope.spawn(move || {
                    // Hold one jobserver token while the unit compiles, like
                    // Cargo: nested parallelism (rustc codegen threads, C
                    // compilers in build scripts) may only use the tokens
                    // left over by the running units.
                    let _token = jobserver_ref.and_then(|server| server.acquire().ok());
                    let result = run_unit_job(
                        plan,
                        toolchain,
                        &job,
                        jobserver_ref,
                        cas_ref,
                        hash_cache_ref,
                        &tx_worker,
                    );
                    let _ = tx_worker.send(WorkerEvent::Finished {
                        index,
                        result: Box::new(result),
                    });
                });
            }

            for index in deferred.drain(..) {
                if states[index] == UnitState::Queued {
                    ready_heap.push((metas[index].priority, Reverse(index)));
                }
            }

            if states.iter().all(|&state| state == UnitState::Done) {
                return Ok(());
            }

            if in_flight == 0 {
                return Err(BuildError::Cycle {
                    package: "unit scheduler deadlock".to_owned(),
                });
            }

            let event = rx.recv().map_err(|_| BuildError::Cycle {
                package: "worker channel closed unexpectedly".to_owned(),
            })?;

            match event {
                WorkerEvent::MetadataReady { index, path } => {
                    meta_paths[index] = Some(path);
                    enqueue_dependents(
                        index,
                        &plan.units,
                        &metas,
                        &mut states,
                        &meta_paths,
                        &link_artifacts,
                        &mut ready_heap,
                    );
                }
                WorkerEvent::Finished { index, result } => {
                    in_flight -= 1;
                    let outcome = (*result)?;
                    measured[index] = unit_started[index].take().map(|started| {
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                    });
                    if trace_on {
                        eprintln!(
                            "TRACE	end	{}	{}	{}	{}",
                            index,
                            plan.units[index].crate_name,
                            trace_started.elapsed().as_millis(),
                            if outcome.rebuilt {
                                "compiled"
                            } else {
                                "cached"
                            }
                        );
                    }
                    if let Some((path, fingerprint)) = outcome.fingerprint {
                        fingerprints.insert(&path, fingerprint);
                    }
                    states[index] = UnitState::Done;
                    rebuilt_flags[index] = outcome.rebuilt;
                    if outcome.rebuilt {
                        compiled_count += 1;
                    } else {
                        cached_count += 1;
                    }
                    if let Some(meta_path) = outcome.meta_artifact {
                        meta_paths[index] = Some(meta_path);
                    }
                    if let Some(artifact) = outcome.artifact {
                        link_artifacts[index] = Some(artifact);
                    }
                    if let Some(script_output) = outcome.script_output {
                        if plan.units[index].crate_type == CrateType::BuildScript {
                            cas_keys[index] = Some(script_output_hash(&script_output));
                        }
                        script_outputs.insert(plan.units[index].package.clone(), script_output);
                    }
                    enqueue_dependents(
                        index,
                        &plan.units,
                        &metas,
                        &mut states,
                        &meta_paths,
                        &link_artifacts,
                        &mut ready_heap,
                    );
                }
            }
        }
    })?;

    let live_names: BTreeSet<String> = metas
        .iter()
        .filter_map(|meta| {
            meta.fingerprint_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    fingerprints.retain(&live_names);
    fingerprints.flush();
    save_durations(&fp_dir, &metas, &measured);
    hash_cache.save();
    if std::env::var_os("OPENBUILD_TRACE").is_some() {
        eprintln!("[trace] scheduler: {:?}", trace_started.elapsed());
    }
    Ok(BuildReport {
        compiled: compiled_count,
        cached: cached_count,
    })
}

/// Runs `rustdoc --test` for every workspace member library target in the plan.
///
/// The plan must have been built first; artifacts are located by the same
/// deterministic names `execute_plan` uses.
#[allow(clippy::too_many_lines)] // one target pass with its rustdoc invocation
pub(crate) fn run_doctests(
    plan: &BuildPlan,
    toolchain: &Toolchain,
    filter: Option<&str>,
    args: &[String],
) -> Result<Vec<DoctestOutcome>, BuildError> {
    let profile_dir = plan.target_dir.join(plan.profile.directory());
    let deps_dir = profile_dir.join("deps");
    let fp_dir = profile_dir.join(".fingerprint");
    let rustflags = crate::rustflags(
        std::env::var("CARGO_ENCODED_RUSTFLAGS").ok().as_deref(),
        std::env::var("RUSTFLAGS").ok().as_deref(),
    );
    let hash_cache = HashCache::default();
    let (metas, _file_stamps) = build_unit_metas(
        plan,
        BuildMode::Build,
        &deps_dir,
        &fp_dir,
        &rustflags,
        toolchain,
        &hash_cache,
    )?;

    let mut outcomes = Vec::new();
    for (index, unit) in plan.units.iter().enumerate() {
        if unit.crate_type != CrateType::Lib
            || unit.in_build_graph
            || unit.package.source.is_some()
            || !plan.roots.contains(&unit.package)
        {
            continue;
        }
        let meta = &metas[index];
        let mut command = Command::new(toolchain.rustdoc());
        command.current_dir(&unit.package_root);
        command
            .arg(format!("--edition={}", unit.edition.as_str()))
            .arg("--crate-type")
            .arg("lib")
            .arg("--color")
            .arg("auto")
            .arg("--crate-name")
            .arg(&unit.crate_name)
            .arg("--test");
        let src_arg = unit
            .src_path
            .strip_prefix(&unit.package_root)
            .unwrap_or(&unit.src_path);
        command.arg(src_arg);
        command.arg("--test-run-directory").arg(&unit.package_root);
        command.arg("-C").arg("embed-bitcode=no");
        command
            .arg("--check-cfg")
            .arg("cfg(docsrs,test)")
            .arg("--check-cfg")
            .arg(doctest_feature_check_cfg(&unit.features));
        command
            .arg("-L")
            .arg(format!("dependency={}", deps_dir.display()));

        // Doctests link against the crate's own built rlib.
        let own_rlib = deps_dir.join(format!("lib{}-{}.rlib", unit.crate_name, meta.unit_hash));
        command
            .arg("--extern")
            .arg(format!("{}={}", unit.crate_name, own_rlib.display()));

        for dependency in &unit.dependencies {
            let Some(&dep_index) = meta
                .direct_deps
                .iter()
                .find(|&&idx| plan.units[idx].package == dependency.package)
            else {
                continue;
            };
            let dep_unit = &plan.units[dep_index];
            let dep_hash = &metas[dep_index].unit_hash;
            let path = if dep_unit.crate_type == CrateType::ProcMacro {
                expected_meta_artifact_path(dep_unit, BuildMode::Build, &deps_dir, dep_hash)
            } else {
                deps_dir.join(format!("lib{}-{dep_hash}.rlib", dep_unit.crate_name))
            };
            command
                .arg("--extern")
                .arg(format!("{}={}", dependency.extern_name, path.display()));
        }

        for feature in &unit.features {
            command
                .arg("--cfg")
                .arg(format!("feature={}", crate::quote_cfg(feature)));
        }
        for flag in &rustflags {
            command.arg(flag);
        }

        command
            .env("CARGO_MANIFEST_DIR", &unit.package_root)
            .env("CARGO_PKG_NAME", &unit.package.name)
            .env("CARGO_PKG_VERSION", crate::package_version(&unit.package))
            .env(
                "CARGO_PKG_VERSION_MAJOR",
                crate::version_part(&unit.package, 0),
            )
            .env(
                "CARGO_PKG_VERSION_MINOR",
                crate::version_part(&unit.package, 1),
            )
            .env(
                "CARGO_PKG_VERSION_PATCH",
                crate::version_part(&unit.package, 2),
            );

        if filter.is_some() || !args.is_empty() {
            command.arg("--");
            if let Some(filter) = filter {
                command.arg(filter);
            }
            command.args(args);
        }

        let output = command.output().map_err(|source| BuildError::Spawn {
            command: format!(
                "{} --test {}",
                toolchain.rustdoc().display(),
                unit.crate_name
            ),
            source,
        })?;
        outcomes.push(DoctestOutcome {
            crate_name: unit.crate_name.clone(),
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(outcomes)
}

fn doctest_feature_check_cfg(features: &BTreeSet<String>) -> String {
    let values: Vec<String> = features
        .iter()
        .map(|feature| format!("\"{feature}\""))
        .collect();
    format!("cfg(feature, values({}))", values.join(", "))
}

#[allow(clippy::too_many_arguments)]
fn mark_cached(
    index: usize,
    unit: &Unit,
    meta: &UnitMeta,
    saved: UnitFingerprint,
    states: &mut [UnitState],
    cached_count: &mut usize,
    rebuilt_flags: &mut [bool],
    link_artifacts: &mut [Option<PathBuf>],
    meta_paths: &mut [Option<PathBuf>],
    script_outputs: &mut BTreeMap<PackageKey, BuildScriptOutput>,
    cas_keys: &mut [Option<String>],
) {
    states[index] = UnitState::Done;
    *cached_count += 1;
    rebuilt_flags[index] = false;
    if let Some(first_artifact) = saved.artifacts.first() {
        link_artifacts[index] = Some(PathBuf::from(first_artifact));
    }
    if (meta.mode == BuildMode::Build && unit.crate_type == CrateType::Lib)
        || (meta.mode == BuildMode::Check
            && matches!(unit.crate_type, CrateType::Lib | CrateType::ProcMacro))
    {
        meta_paths[index] = Some(meta.meta_artifact_path.clone());
    }
    if unit.crate_type == CrateType::BuildScript
        && let Some(saved_script) = saved.script_output
    {
        let output: BuildScriptOutput = saved_script.into();
        cas_keys[index] = Some(script_output_hash(&output));
        script_outputs.insert(unit.package.clone(), output);
    }
}

fn enqueue_dependents(
    completed: usize,
    units: &[Unit],
    metas: &[UnitMeta],
    states: &mut [UnitState],
    meta_paths: &[Option<PathBuf>],
    link_artifacts: &[Option<PathBuf>],
    ready_heap: &mut BinaryHeap<(usize, Reverse<usize>)>,
) {
    for &dep_of in &metas[completed].dependents {
        if states[dep_of] == UnitState::Pending
            && is_ready(dep_of, units, metas, states, meta_paths, link_artifacts)
        {
            states[dep_of] = UnitState::Queued;
            ready_heap.push((metas[dep_of].priority, Reverse(dep_of)));
        }
    }
}

#[allow(clippy::too_many_lines)] // one linear graph metadata pass
fn build_unit_metas(
    plan: &BuildPlan,
    mode: BuildMode,
    deps_dir: &Path,
    fp_dir: &Path,
    rustflags: &[String],
    toolchain: &Toolchain,
    hash_cache: &HashCache,
) -> Result<(Vec<UnitMeta>, crate::fingerprint::FileStamps), BuildError> {
    let meta_trace = std::env::var_os("OPENBUILD_TRACE").is_some();
    let meta_clock = std::time::Instant::now();
    let toolchain_fp = toolchain.fingerprint();
    if meta_trace {
        eprintln!("[trace] um.toolchain_fp: {:?}", meta_clock.elapsed());
    }
    let count = plan.units.len();
    // Libraries can exist twice for one package: once for the target graph
    // and once for the build graph (build-override profile). Dependents
    // link the variant compiled in their own context.
    let mut lib_units_by_pkg: BTreeMap<PackageKey, Vec<(bool, usize)>> = BTreeMap::new();
    let mut script_unit_by_pkg: BTreeMap<PackageKey, usize> = BTreeMap::new();

    for (index, unit) in plan.units.iter().enumerate() {
        match unit.crate_type {
            CrateType::Lib | CrateType::ProcMacro => {
                lib_units_by_pkg
                    .entry(unit.package.clone())
                    .or_default()
                    .push((unit.in_build_graph, index));
            }
            CrateType::BuildScript => {
                script_unit_by_pkg.insert(unit.package.clone(), index);
            }
            CrateType::Bin | CrateType::Test => {}
        }
    }

    let dep_variant = |package: &PackageKey, in_build_graph: bool| -> Option<usize> {
        let variants = lib_units_by_pkg.get(package)?;
        variants
            .iter()
            .find(|(context, _)| *context == in_build_graph)
            // A package with a single variant (proc macros and build-only
            // dependencies) is only compiled for the build graph; a target
            // unit linking it still resolves to that unit.
            .or_else(|| (variants.len() == 1).then(|| &variants[0]))
            .map(|(_, index)| *index)
    };

    let mut direct_deps_all: Vec<Vec<usize>> = Vec::with_capacity(count);
    let mut build_script_deps: Vec<Option<usize>> = Vec::with_capacity(count);
    let mut linked_script_deps_all: Vec<Vec<usize>> = Vec::with_capacity(count);
    let mut unit_modes: Vec<BuildMode> = Vec::with_capacity(count);
    let mut profile_settings_all: Vec<ProfileSettings> = Vec::with_capacity(count);

    for unit in &plan.units {
        // Test harnesses are always fully linked: they are executables even
        // during `openbuild check`.
        let effective_mode = if unit.crate_type == CrateType::BuildScript
            || unit.crate_type == CrateType::Test
            || unit.in_build_graph
        {
            BuildMode::Build
        } else {
            mode
        };
        unit_modes.push(effective_mode);
        let mut settings = ProfileSettings::resolve(
            plan.profile,
            unit.crate_type,
            &plan.profiles,
            unit.in_build_graph,
            &unit.package.name,
            &crate::package_version(&unit.package),
            plan.roots.contains(&unit.package),
        );
        if plan.single_core {
            settings.apply_single_core_preset();
        }
        if let Some(backend) = &plan.codegen_backend {
            settings.apply_codegen_backend(backend);
        }
        profile_settings_all.push(settings);

        let mut deps = Vec::new();
        for dep in &unit.dependencies {
            if let Some(dep_index) = dep_variant(&dep.package, unit.in_build_graph)
                && !deps.contains(&dep_index)
            {
                deps.push(dep_index);
            }
        }
        direct_deps_all.push(deps);

        let script_dep = if unit.crate_type == CrateType::BuildScript {
            None
        } else {
            script_unit_by_pkg.get(&unit.package).copied()
        };
        build_script_deps.push(script_dep);

        let mut linked_scripts = Vec::new();
        if unit.crate_type == CrateType::BuildScript {
            for dep_pkg in &unit.linked_dependencies {
                if let Some(&script_index) = script_unit_by_pkg.get(dep_pkg)
                    && !linked_scripts.contains(&script_index)
                {
                    linked_scripts.push(script_index);
                }
            }
        }
        linked_script_deps_all.push(linked_scripts);
    }

    let mut transitive_lib_deps_all: Vec<Vec<usize>> = vec![Vec::new(); count];
    for index in 0..count {
        let mut seen = BTreeSet::new();
        let mut stack = direct_deps_all[index].clone();
        while let Some(dep) = stack.pop() {
            if seen.insert(dep) {
                for &grand in &direct_deps_all[dep] {
                    stack.push(grand);
                }
            }
        }
        transitive_lib_deps_all[index] = seen.into_iter().collect();
    }

    // Track direct and transitive wake-up edges so `enqueue_dependents` wakes
    // linking binaries/proc-macros as soon as any transitive `.rlib` finishes.
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];
    for index in 0..count {
        let mut notify: BTreeSet<usize> = direct_deps_all[index].iter().copied().collect();
        if let Some(script_dep) = build_script_deps[index] {
            notify.insert(script_dep);
        }
        for &linked_script in &linked_script_deps_all[index] {
            notify.insert(linked_script);
        }
        for &trans in &transitive_lib_deps_all[index] {
            notify.insert(trans);
        }
        for dep in notify {
            dependents[dep].push(index);
        }
    }

    let mut unit_hashes: Vec<String> = Vec::with_capacity(count);
    let um_phase = std::time::Instant::now();
    for index in 0..count {
        let unit = &plan.units[index];
        let mode_tag = match unit_modes[index] {
            BuildMode::Build => "build",
            BuildMode::Check => "check",
        };
        let dep_hashes: Vec<String> = direct_deps_all[index]
            .iter()
            .chain(build_script_deps[index].iter())
            .map(|&dep| unit_hashes[dep].clone())
            .collect();

        let unit_hash = compute_unit_hash(
            unit,
            &profile_settings_all[index],
            rustflags,
            rustc_wrapper(unit.package.source.is_none(), toolchain).as_deref(),
            &toolchain_fp,
            &dep_hashes,
            mode_tag,
        );
        unit_hashes.push(unit_hash);
    }

    if meta_trace {
        eprintln!("[trace] um.unit_hashes: {:?}", um_phase.elapsed());
    }
    let um_weights = std::time::Instant::now();
    // Schedule order: bottom-level of a critical-path heuristic, weighted by
    // the duration each unit took on earlier builds (persisted in
    // `durations.json` next to the fingerprints). Units without history fall
    // back to a source-size estimate so big generated crates are not starved
    // behind alphabetically earlier small ones on a cold build.
    let durations = load_durations(fp_dir);
    // Source-size estimates are persisted next to the fingerprints: walking
    // the `windows` source tree to size one fallback weight costs more than
    // the whole no-op build otherwise.
    let mut sizes: BTreeMap<PathBuf, u64> = load_sizes(fp_dir);
    let mut sizes_dirty = false;
    let mut weights: Vec<u64> = Vec::with_capacity(count);
    for (index, unit) in plan.units.iter().enumerate() {
        let weight = if let Some(&ms) = durations.get(&unit_hashes[index]) {
            ms / 1000 + 1
        } else {
            let bytes = if let Some(&bytes) = sizes.get(&unit.package_root) {
                bytes
            } else {
                let bytes = rs_source_bytes(&unit.package_root);
                sizes.insert(unit.package_root.clone(), bytes);
                sizes_dirty = true;
                bytes
            };
            1 + bytes / 100_000
        };
        weights.push(weight);
    }
    if sizes_dirty {
        save_sizes(fp_dir, &sizes);
    }
    let mut priority = vec![1u64; count];
    for index in (0..count).rev() {
        let max_child = dependents[index]
            .iter()
            .map(|&child| priority[child])
            .max()
            .unwrap_or(0);
        let role_bonus = u64::from(matches!(
            plan.units[index].crate_type,
            CrateType::BuildScript | CrateType::ProcMacro
        ));
        priority[index] = weights[index] + max_child + role_bonus;
    }

    if meta_trace {
        eprintln!("[trace] um.weights: {:?}", um_weights.elapsed());
    }
    let um_metas = std::time::Instant::now();
    let mut source_ids: BTreeMap<PackageKey, String> = BTreeMap::new();
    let mut source_lists = SourceListStore::with_disk(&fp_dir.join("source-lists.json"));
    let mut metas = Vec::with_capacity(count);
    let mut cas_time = std::time::Duration::ZERO;

    for index in 0..count {
        let unit = &plan.units[index];
        let effective_mode = unit_modes[index];
        let unit_hash = unit_hashes[index].clone();

        let is_local = unit.package.source.is_none();
        let cas_started = std::time::Instant::now();
        let cas_eligible = effective_mode == BuildMode::Build
            && matches!(
                unit.crate_type,
                CrateType::Lib
                    | CrateType::ProcMacro
                    | CrateType::Bin
                    | CrateType::BuildScript
                    | CrateType::Test
            );
        let cas_source_id = if cas_eligible {
            let identity = if let Some(fetch) = fetch_root_identity(&unit.package_root) {
                fetch
            } else if let Some(cached) = source_ids.get(&unit.package) {
                cached.clone()
            } else {
                let hash = source_lists
                    .source_hash(&unit.package_root, hash_cache)
                    .map_err(|source| BuildError::Io {
                        path: unit.package_root.clone(),
                        source,
                    })?;
                source_ids.insert(unit.package.clone(), hash.clone());
                hash
            };
            Some(identity)
        } else {
            None
        };
        cas_time += cas_started.elapsed();

        let dep_info_path = deps_dir.join(format!("{}-{unit_hash}.d", unit.crate_name));
        let fingerprint_path = fp_dir.join(format!("{}-{unit_hash}.json", unit.crate_name));
        let meta_artifact_path =
            expected_meta_artifact_path(unit, effective_mode, deps_dir, &unit_hash);

        metas.push(UnitMeta {
            mode: effective_mode,
            is_local,
            profile_settings: profile_settings_all[index].clone(),
            unit_hash,
            cas_source_id,
            direct_deps: direct_deps_all[index].clone(),
            build_script_dep: build_script_deps[index],
            linked_script_deps: linked_script_deps_all[index].clone(),
            transitive_lib_deps: transitive_lib_deps_all[index].clone(),
            dependents: dependents[index].clone(),
            priority: usize::try_from(priority[index]).unwrap_or(usize::MAX),
            deps_dir: deps_dir.to_path_buf(),
            fingerprint_path,
            dep_info_path,
            meta_artifact_path,
        });
    }

    if meta_trace {
        eprintln!(
            "[trace] um.metas: {:?} (cas_source_id: {:?})",
            um_metas.elapsed(),
            cas_time
        );
    }
    source_lists.save();
    Ok((metas, source_lists.file_stamps()))
}

/// Path of the persisted per-unit duration table (unit hash -> milliseconds).
fn durations_path(fp_dir: &Path) -> PathBuf {
    fp_dir.join("durations.json")
}

/// Loads measured unit durations; corrupt or missing data yields an empty map.
fn load_durations(fp_dir: &Path) -> BTreeMap<String, u64> {
    std::fs::read(durations_path(fp_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn sizes_path(fp_dir: &Path) -> PathBuf {
    fp_dir.join("source-sizes.json")
}

/// Loads the persisted cold-cost estimates per package root.
fn load_sizes(fp_dir: &Path) -> BTreeMap<PathBuf, u64> {
    std::fs::read(sizes_path(fp_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Persists the cold-cost estimates so later builds skip the source walk.
fn save_sizes(fp_dir: &Path, sizes: &BTreeMap<PathBuf, u64>) {
    let path = sizes_path(fp_dir);
    let temp = fp_dir.join(format!("source-sizes.json.tmp.{}", std::process::id()));
    if let Ok(encoded) = serde_json::to_vec(sizes)
        && std::fs::write(&temp, encoded).is_ok()
    {
        let _ = std::fs::rename(&temp, &path);
    }
}

/// Persists the durations measured in this run together with the previous
/// values of units that were not rebuilt, keeping only units in `metas`.
fn save_durations(fp_dir: &Path, metas: &[UnitMeta], measured: &[Option<u64>]) {
    let mut durations = load_durations(fp_dir);
    let mut next = BTreeMap::new();
    for (meta, ms) in metas.iter().zip(measured) {
        if let Some(ms) = ms {
            durations.insert(meta.unit_hash.clone(), *ms);
        }
        if let Some(ms) = durations.get(&meta.unit_hash) {
            next.insert(meta.unit_hash.clone(), *ms);
        }
    }
    let path = durations_path(fp_dir);
    let temp = fp_dir.join(format!("durations.json.tmp.{}", std::process::id()));
    if let Ok(encoded) = serde_json::to_vec(&next)
        && std::fs::write(&temp, encoded).is_ok()
    {
        let _ = std::fs::rename(&temp, &path);
    }
}

/// Approximate compile cost of a unit's package on a cold build: the number
/// of `.rs` bytes under `src/` (or the package root when there is no `src/`).
fn rs_source_bytes(package_root: &Path) -> u64 {
    fn walk(dir: &Path, depth: u32, total: &mut u64) {
        if depth > 16 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                let name = entry.file_name();
                if name == "target"
                    || name == ".git"
                    || name == "tests"
                    || name == "examples"
                    || name == "benches"
                {
                    continue;
                }
                walk(&path, depth + 1, total);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                *total += metadata.len();
            }
        }
    }

    let src = package_root.join("src");
    let root = if src.is_dir() {
        src
    } else {
        package_root.to_path_buf()
    };
    let mut total = 0;
    walk(&root, 0, &mut total);
    total
}

fn expected_meta_artifact_path(
    unit: &Unit,
    mode: BuildMode,
    deps_dir: &Path,
    unit_hash: &str,
) -> PathBuf {
    let lib_prefix = if cfg!(windows) { "" } else { "lib" };
    let dll_ext = if cfg!(windows) {
        "dll"
    } else if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };

    match (unit.crate_type, mode) {
        (CrateType::Lib, BuildMode::Build)
        | (CrateType::Lib | CrateType::ProcMacro | CrateType::Bin, BuildMode::Check) => {
            deps_dir.join(format!("lib{}-{unit_hash}.rmeta", unit.crate_name))
        }
        (CrateType::ProcMacro, BuildMode::Build) => deps_dir.join(format!(
            "{lib_prefix}{}-{unit_hash}.{dll_ext}",
            unit.crate_name
        )),
        (CrateType::BuildScript | CrateType::Test, _) | (CrateType::Bin, BuildMode::Build) => unit
            .output
            .clone()
            .unwrap_or_else(|| deps_dir.join(format!("{}-{unit_hash}", unit.crate_name))),
    }
}

fn is_ready(
    index: usize,
    units: &[Unit],
    metas: &[UnitMeta],
    states: &[UnitState],
    meta_paths: &[Option<PathBuf>],
    link_artifacts: &[Option<PathBuf>],
) -> bool {
    let unit = &units[index];
    let meta = &metas[index];

    if let Some(script_dep) = meta.build_script_dep
        && states[script_dep] != UnitState::Done
    {
        return false;
    }

    if !meta
        .linked_script_deps
        .iter()
        .all(|&dep| states[dep] == UnitState::Done)
    {
        return false;
    }

    let needs_full_link = meta.mode == BuildMode::Build
        && matches!(
            unit.crate_type,
            CrateType::Bin | CrateType::BuildScript | CrateType::ProcMacro | CrateType::Test
        );

    if needs_full_link {
        return meta
            .transitive_lib_deps
            .iter()
            .all(|&dep| states[dep] == UnitState::Done && link_artifacts[dep].is_some());
    }

    for &dep in &meta.direct_deps {
        let dep_type = units[dep].crate_type;
        if dep_type == CrateType::ProcMacro {
            if states[dep] != UnitState::Done || link_artifacts[dep].is_none() {
                return false;
            }
        } else if meta_paths[dep].is_none() && link_artifacts[dep].is_none() {
            return false;
        }
    }

    true
}

fn build_extern_paths(
    unit: &Unit,
    meta: &UnitMeta,
    units: &[Unit],
    meta_paths: &[Option<PathBuf>],
    link_artifacts: &[Option<PathBuf>],
) -> Result<Vec<(String, PathBuf)>, BuildError> {
    let needs_full_link = meta.mode == BuildMode::Build
        && matches!(
            unit.crate_type,
            CrateType::Bin | CrateType::BuildScript | CrateType::ProcMacro | CrateType::Test
        );
    let mut externs = Vec::with_capacity(unit.dependencies.len());

    for dependency in &unit.dependencies {
        let Some(&dep_index) = meta
            .direct_deps
            .iter()
            .find(|&&idx| units[idx].package == dependency.package)
        else {
            return Err(BuildError::UnresolvedDependency {
                package: unit.package.to_string(),
                dependency: dependency.extern_name.clone(),
            });
        };

        let dep_is_proc_macro = units[dep_index].crate_type == CrateType::ProcMacro;
        let path = if needs_full_link || dep_is_proc_macro {
            link_artifacts[dep_index].clone()
        } else {
            meta_paths[dep_index]
                .clone()
                .or_else(|| link_artifacts[dep_index].clone())
        };

        let Some(path) = path else {
            return Err(BuildError::UnresolvedDependency {
                package: unit.package.to_string(),
                dependency: dependency.extern_name.clone(),
            });
        };

        externs.push((dependency.extern_name.clone(), path));
    }

    Ok(externs)
}

fn collect_transitive_link_flags(
    unit: &Unit,
    meta: &UnitMeta,
    units: &[Unit],
    script_outputs: &BTreeMap<PackageKey, BuildScriptOutput>,
) -> (Vec<String>, Vec<String>) {
    let mut libs = Vec::new();
    let mut search = Vec::new();
    let mut seen_libs = BTreeSet::new();
    let mut seen_search = BTreeSet::new();

    let mut push_from = |pkg: &PackageKey| {
        if let Some(script) = script_outputs.get(pkg) {
            for lib in &script.link_libs {
                if seen_libs.insert(lib.clone()) {
                    libs.push(lib.clone());
                }
            }
            for dir in &script.link_search {
                if seen_search.insert(dir.clone()) {
                    search.push(dir.clone());
                }
            }
        }
    };

    push_from(&unit.package);
    if matches!(
        unit.crate_type,
        CrateType::Bin | CrateType::ProcMacro | CrateType::BuildScript | CrateType::Test
    ) {
        for &dep_index in &meta.transitive_lib_deps {
            push_from(&units[dep_index].package);
        }
    }

    (libs, search)
}

/// Collects `DEP_<LINKS>_<KEY>` environment variables from direct normal
/// dependencies whose manifest declares `links = "..."`.
fn collect_dep_metadata(
    _unit: &Unit,
    meta: &UnitMeta,
    units: &[Unit],
    script_outputs: &BTreeMap<PackageKey, BuildScriptOutput>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for &script_index in &meta.linked_script_deps {
        let dep = &units[script_index];
        let Some(links) = &dep.links else {
            continue;
        };
        let Some(output) = script_outputs.get(&dep.package) else {
            continue;
        };
        let links_prefix = links.replace('-', "_").to_ascii_uppercase();
        for (key, value) in &output.metadata {
            let key_upper = key.replace('-', "_").to_ascii_uppercase();
            env.push((format!("DEP_{links_prefix}_{key_upper}"), value.clone()));
        }
    }
    env
}

#[allow(clippy::too_many_lines)] // one rustc + optional build.rs execution
fn run_unit_job(
    plan: &BuildPlan,
    toolchain: &Toolchain,
    job: &UnitJob<'_>,
    jobserver: Option<&jobserver::Client>,
    cas: &Cas,
    hash_cache: &HashCache,
    tx: &mpsc::Sender<WorkerEvent>,
) -> Result<UnitOutcome, BuildError> {
    let unit = job.unit;
    let meta = job.meta;
    let is_binary_output = matches!(
        unit.crate_type,
        CrateType::Bin | CrateType::BuildScript | CrateType::Test
    ) && meta.mode == BuildMode::Build;

    if let Some(parent) = unit.output.as_deref().and_then(Path::parent) {
        std::fs::create_dir_all(parent).map_err(|source| BuildError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let mut emitted_link: Option<PathBuf> = None;
    let mut emitted_meta: Option<PathBuf> = None;

    if !job.run_script_only {
        let wrapper = rustc_wrapper(meta.is_local, toolchain);
        let mut command = match &wrapper {
            Some(wrapper) => {
                let mut command = Command::new(wrapper);
                command.arg(toolchain.rustc());
                command
            }
            None => Command::new(toolchain.rustc()),
        };
        if let Some(server) = jobserver {
            server.configure(&mut command);
        }

        // Compile local packages from their package root with a relative
        // crate root, matching Cargo. Diagnostics and panic locations then
        // read `src/lib.rs` rather than an absolute path, the artifact embeds
        // the same relative path wherever the package is checked out (so it
        // stays safe to share through the global CAS), and compiler-wrapper
        // cache keys no longer depend on the directory `openbuild` was
        // invoked from.
        let src_arg: &Path = if meta.is_local {
            unit.src_path
                .strip_prefix(&unit.package_root)
                .unwrap_or(&unit.src_path)
        } else {
            &unit.src_path
        };
        command.current_dir(&unit.package_root);

        command
            .arg("--crate-name")
            .arg(&unit.crate_name)
            // `--edition=<year>` (joined form) rather than `--edition <year>`:
            // sccache only recognizes the joined form as a value-taking flag,
            // so the space-separated form leaks the year into its input-file
            // count and marks the whole invocation "multiple input files" —
            // i.e. non-cacheable, forcing a full recompile on every build.
            .arg(format!("--edition={}", unit.edition.as_str()))
            .arg(src_arg)
            .arg("--crate-type")
            .arg(match unit.crate_type {
                CrateType::Lib => "lib",
                CrateType::ProcMacro => "proc-macro",
                CrateType::Bin | CrateType::BuildScript | CrateType::Test => "bin",
            })
            .arg("-C")
            .arg(format!("metadata={}", meta.unit_hash))
            .arg("--error-format=json")
            .arg("--json=artifacts,diagnostic-rendered-ansi")
            .arg("-L")
            .arg(format!("dependency={}", meta.deps_dir.display()))
            .env("CARGO_MANIFEST_DIR", &unit.package_root)
            .env("CARGO_PKG_NAME", &unit.package.name)
            .env("CARGO_PKG_VERSION", crate::package_version(&unit.package))
            .env(
                "CARGO_PKG_VERSION_MAJOR",
                crate::version_part(&unit.package, 0),
            )
            .env(
                "CARGO_PKG_VERSION_MINOR",
                crate::version_part(&unit.package, 1),
            )
            .env(
                "CARGO_PKG_VERSION_PATCH",
                crate::version_part(&unit.package, 2),
            );

        if !meta.is_local {
            command.arg("--cap-lints").arg("allow");
        }
        if meta.cas_source_id.is_some() {
            command.arg("--remap-path-prefix").arg(format!(
                "{}=/openbuild/src/{}-{}",
                unit.package_root.display(),
                unit.crate_name,
                meta.unit_hash
            ));
        }

        match (unit.crate_type, meta.mode) {
            (CrateType::Lib, BuildMode::Build) => {
                command
                    .arg("-C")
                    .arg(format!("extra-filename=-{}", meta.unit_hash))
                    .arg("--emit=dep-info,metadata,link")
                    .arg("--out-dir")
                    .arg(&meta.deps_dir);
            }
            (CrateType::ProcMacro, BuildMode::Build) => {
                command
                    .arg("-C")
                    .arg(format!("extra-filename=-{}", meta.unit_hash))
                    .arg("--emit=dep-info,link")
                    .arg("--out-dir")
                    .arg(&meta.deps_dir);
            }
            (_, BuildMode::Check) => {
                command
                    .arg("-C")
                    .arg(format!("extra-filename=-{}", meta.unit_hash))
                    .arg("--emit=dep-info,metadata")
                    .arg("--out-dir")
                    .arg(&meta.deps_dir);
            }
            (CrateType::Bin | CrateType::BuildScript | CrateType::Test, BuildMode::Build) => {
                command.arg(format!(
                    "--emit=dep-info={},link",
                    meta.dep_info_path.display()
                ));
                if let Some(output) = &unit.output {
                    command.arg("-o").arg(output);
                }
            }
        }

        if unit.crate_type == CrateType::ProcMacro || unit.is_proc_macro_source {
            command.arg("--extern").arg("proc_macro");
        }

        if unit.crate_type == CrateType::Test {
            command.arg("--test");
        }

        command
            .arg("-C")
            .arg(format!("opt-level={}", meta.profile_settings.opt_level))
            .arg("-C")
            .arg(format!("debuginfo={}", meta.profile_settings.debuginfo));

        if let Some(cgu) = meta.profile_settings.codegen_units {
            command.arg("-C").arg(format!("codegen-units={cgu}"));
        }
        if let Some(backend) = &meta.profile_settings.codegen_backend {
            // Alternate backends are selected through the unstable flag; the
            // CLI/engine only allow it on toolchains that accept it.
            command.arg("-Z").arg(format!("codegen-backend={backend}"));
        }
        let lto_enabled = meta
            .profile_settings
            .lto
            .as_deref()
            .is_some_and(|lto| !matches!(lto, "off" | "false" | "no"));
        if lto_enabled {
            // Mirror Cargo: library rlibs are compiled to LLVM bitcode for
            // link-time optimization (which skips machine-code generation, so
            // the final link does the optimization work once), final binaries
            // run `-C lto=<value>`, and proc-macros / build scripts are never
            // LTO inputs.
            match unit.crate_type {
                CrateType::Lib => {
                    command.arg("-C").arg("linker-plugin-lto");
                }
                CrateType::Bin | CrateType::Test => {
                    let lto = meta.profile_settings.lto.as_deref().unwrap_or("thin");
                    command.arg("-C").arg(format!("lto={lto}"));
                }
                CrateType::ProcMacro | CrateType::BuildScript => {
                    command.arg("-C").arg("embed-bitcode=no");
                }
            }
        } else {
            // Bitcode is only needed for LTO; skipping it speeds up codegen.
            command.arg("-C").arg("embed-bitcode=no");
        }
        if meta.is_local && meta.profile_settings.incremental && meta.mode == BuildMode::Build {
            std::fs::create_dir_all(job.incremental_dir).map_err(|source| BuildError::Io {
                path: job.incremental_dir.to_path_buf(),
                source,
            })?;
            command
                .arg("-C")
                .arg(format!("incremental={}", job.incremental_dir.display()));
        }

        for flag in job.rustflags {
            command.arg(flag);
        }

        // Apply the auto-discovered fast linker (`lld-link` / `rust-lld` on
        // Windows MSVC, `mold` / `ld.lld` on Linux) only when actually linking
        // and only if the user did not supply a linker override in RUSTFLAGS.
        if matches!(
            unit.crate_type,
            CrateType::Bin | CrateType::BuildScript | CrateType::ProcMacro | CrateType::Test
        ) && meta.mode == BuildMode::Build
            && !has_user_linker_override(job.rustflags)
        {
            for arg in toolchain.linker_args() {
                command.arg(arg);
            }
        }

        for feature in &unit.features {
            command
                .arg("--cfg")
                .arg(format!("feature={}", crate::quote_cfg(feature)));
        }

        for (extern_name, path) in &job.extern_paths {
            command
                .arg("--extern")
                .arg(format!("{extern_name}={}", path.display()));
        }

        if let Some(out_dir) = &job.out_dir {
            command.env("OUT_DIR", out_dir);
        }

        if let Some(script) = &job.script_output {
            for cfg in &script.cfgs {
                command.arg("--cfg").arg(cfg);
            }
            for check in &script.check_cfgs {
                command.arg("--check-cfg").arg(check);
            }
            for (name, value) in &script.env {
                command.env(name, value);
            }
        }

        for library in &job.transitive_link_libs {
            command.arg("-l").arg(library);
        }
        for search in &job.transitive_link_search {
            command.arg("-L").arg(search);
        }

        command.stdout(Stdio::null()).stderr(Stdio::piped());

        let mut child = command.spawn().map_err(|source| BuildError::Spawn {
            command: format!("{} {}", toolchain.rustc().display(), unit.crate_name),
            source,
        })?;

        let mut diagnostics = String::new();
        if let Some(stderr) = child.stderr.take() {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                match serde_json::from_str::<RustcMessage>(&line) {
                    Ok(RustcMessage::Artifact { artifact, emit }) => {
                        let path = PathBuf::from(artifact);
                        if emit == "metadata" {
                            if unit.crate_type == CrateType::Lib && meta.mode == BuildMode::Build {
                                let _ = tx.send(WorkerEvent::MetadataReady {
                                    index: job.index,
                                    path: path.clone(),
                                });
                            }
                            emitted_meta = Some(path);
                        } else if emit == "link" {
                            emitted_link = Some(path);
                        }
                    }
                    Ok(RustcMessage::Diagnostic { rendered }) => {
                        if job.message_format == MessageFormat::Json {
                            emit_json_message(unit, &line);
                        }
                        if let Some(rendered) = rendered {
                            diagnostics.push_str(&rendered);
                        }
                    }
                    Ok(RustcMessage::Other) => {}
                    Err(_) => {
                        diagnostics.push_str(&line);
                        diagnostics.push('\n');
                    }
                }
            }
        }

        let status = child.wait().map_err(|source| BuildError::Spawn {
            command: format!("{} {}", toolchain.rustc().display(), unit.crate_name),
            source,
        })?;

        if !status.success() {
            return Err(BuildError::Compile {
                crate_name: unit.crate_name.clone(),
                stderr: diagnostics,
            });
        }

        if job.message_format == MessageFormat::Human && !diagnostics.trim().is_empty() {
            eprint!("{diagnostics}");
        }
    }

    let final_artifact = if is_binary_output {
        unit.output.clone().or(emitted_link)
    } else if meta.mode == BuildMode::Check {
        emitted_meta.clone()
    } else {
        emitted_link
    };

    if !is_binary_output && !job.run_script_only && final_artifact.is_none() {
        return Err(BuildError::MissingArtifact {
            crate_name: unit.crate_name.clone(),
        });
    }

    let script_output = if unit.crate_type == CrateType::BuildScript {
        if crate::buildscript_policy::is_denied(&unit.package.name) {
            eprintln!(
                "warning({}): build script execution skipped by OPENBUILD_BUILDSCRIPT_ALLOW policy",
                unit.package.name
            );
            Some(BuildScriptOutput::default())
        } else {
            let output = plan.run_build_script(
                unit,
                toolchain,
                jobserver,
                &job.dep_metadata,
                job.rustflags,
            )?;
            for warning in &output.warnings {
                eprintln!("warning({}): {warning}", unit.package.name);
            }
            Some(output)
        }
    } else {
        None
    };

    let inputs = hash_inputs(
        &meta.dep_info_path,
        &unit.src_path,
        &unit.package_root,
        hash_cache,
    );
    let mut artifacts = Vec::new();
    if let Some(path) = &final_artifact {
        artifacts.push(path.to_string_lossy().into_owned());
    }
    if let Some(path) = &emitted_meta {
        let meta_str = path.to_string_lossy().into_owned();
        if !artifacts.contains(&meta_str) {
            artifacts.push(meta_str);
        }
    }

    // Publish into the global AC/CAS only when every discovered input is
    // confined to an immutable source dir or to this package's build output
    // (whose contents are pinned by the build script hash in the action key).
    if let Some(cas_key) = &job.cas_action_key {
        let out_dir = plan.build_out_dir(&unit.package);
        if inputs_confined_to_root(&inputs, &[&unit.package_root, &out_dir]) {
            let mut outputs: Vec<(&str, &Path)> = Vec::new();
            if let Some(link) = &final_artifact {
                outputs.push(("link", link.as_path()));
            }
            if let Some(meta_path) = &emitted_meta {
                outputs.push(("meta", meta_path.as_path()));
            }
            if meta.dep_info_path.is_file() {
                outputs.push(("dep-info", meta.dep_info_path.as_path()));
            }
            if !outputs.is_empty()
                && let Err(error) = cas.put_action(cas_key, &outputs)
            {
                eprintln!("warning: failed to store CAS entry `{cas_key}`: {error}");
            }
        }
    }

    let (watched_paths, watched_env) = script_output
        .as_ref()
        .map(|output| snapshot_build_script_watches(&unit.package_root, output, hash_cache))
        .unwrap_or_default();

    let fingerprint = UnitFingerprint {
        config_hash: job.config_hash.clone(),
        input_stamps: input_stamps(&inputs),
        inputs,
        artifacts,
        script_output: script_output.as_ref().map(SavedBuildScriptOutput::from),
        watched_env,
        watched_paths,
    };

    Ok(UnitOutcome {
        artifact: final_artifact,
        meta_artifact: emitted_meta,
        script_output,
        fingerprint: Some((meta.fingerprint_path.clone(), fingerprint)),
        rebuilt: !job.skip_compile,
    })
}

/// Prints one rustc diagnostic as a Cargo `compiler-message` JSON line so
/// rust-analyzer's flycheck can consume `openbuild check --message-format=json`.
fn emit_json_message(unit: &Unit, raw: &str) {
    let Ok(message) = serde_json::from_str::<serde_json::Value>(raw) else {
        return;
    };
    let (kind, crate_types) = match unit.crate_type {
        CrateType::Lib => ("lib", "lib"),
        CrateType::ProcMacro => ("proc-macro", "proc-macro"),
        CrateType::BuildScript => ("custom-build", "bin"),
        CrateType::Bin | CrateType::Test => ("bin", "bin"),
    };
    let manifest_path = unit.package_root.join("Cargo.toml");
    let value = serde_json::json!({
        "reason": "compiler-message",
        "package_id": cargo_package_id(unit),
        "manifest_path": manifest_path.to_string_lossy().replace('\\', "/"),
        "target": {
            "kind": [kind],
            "crate_types": [crate_types],
            "name": unit.crate_name,
            "src_path": unit.src_path.to_string_lossy().replace('\\', "/"),
            "edition": unit.edition.as_str(),
            "doc": true,
            "doctest": unit.crate_type == CrateType::Lib,
            "test": false,
        },
        "message": message,
    });
    println!("{value}");
}

/// Cargo-style package id of `unit`'s package (`kind+source#name@version`).
fn cargo_package_id(unit: &Unit) -> String {
    let name = &unit.package.name;
    let version = unit
        .package
        .version
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    match &unit.package.source {
        Some(source) => {
            let base = source.split('#').next().unwrap_or(source);
            format!("{base}#{name}@{version}")
        }
        None => format!(
            "path+file:///{}#{name}@{version}",
            unit.package_root.to_string_lossy().replace('\\', "/")
        ),
    }
}

/// Compiler wrapper from the environment, mirroring Cargo.
///
/// `RUSTC_WORKSPACE_WRAPPER` only applies to workspace members; both are
/// commonly set to `sccache` or `cachepot`.
fn rustc_wrapper(is_local: bool, toolchain: &Toolchain) -> Option<String> {
    let read = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let workspace = toolchain
        .workspace_wrapper()
        .map(|path| path.to_string_lossy().into_owned())
        .or_else(|| read("RUSTC_WORKSPACE_WRAPPER"));

    select_wrapper(is_local, workspace, read("RUSTC_WRAPPER"))
}

fn select_wrapper(
    is_local: bool,
    workspace: Option<String>,
    global: Option<String>,
) -> Option<String> {
    if is_local {
        workspace.or(global)
    } else {
        global
    }
}

fn has_user_linker_override(rustflags: &[String]) -> bool {
    rustflags.iter().any(|flag| {
        flag.starts_with("linker=") || flag.contains("-C linker=") || flag.contains("-fuse-ld=")
    })
}

/// Removes incremental sessions that no current unit can use.
///
/// `rustc` creates one subdirectory per crate inside the shared incremental
/// directory. Sessions of crates that left the workspace are dead weight, but
/// recent ones are kept in case another build is still using them.
fn prune_incremental(directory: &Path, keep: &BTreeSet<String>, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let now = std::time::SystemTime::now();

    for entry in entries.filter_map(Result::ok) {
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let crate_name = name.split('-').next().unwrap_or(&name);
        if keep.contains(crate_name) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > max_age);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::prune_incremental;

    #[test]
    fn selects_the_rustc_wrapper_like_cargo() {
        use super::select_wrapper;

        assert_eq!(
            select_wrapper(true, Some("ws".to_owned()), Some("global".to_owned())),
            Some("ws".to_owned())
        );
        assert_eq!(
            select_wrapper(true, None, Some("global".to_owned())),
            Some("global".to_owned())
        );
        assert_eq!(
            select_wrapper(false, Some("ws".to_owned()), Some("global".to_owned())),
            Some("global".to_owned())
        );
        assert_eq!(select_wrapper(false, Some("ws".to_owned()), None), None);
    }

    #[test]
    fn prunes_only_old_unused_incremental_sessions() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(dir.path().join("alive-123")).expect("alive");
        std::fs::create_dir_all(dir.path().join("gone-456")).expect("gone");
        std::fs::write(dir.path().join("stray-file"), "").expect("file");

        let keep: BTreeSet<String> = ["alive".to_owned()].into();
        prune_incremental(dir.path(), &keep, std::time::Duration::ZERO);

        assert!(dir.path().join("alive-123").exists());
        assert!(!dir.path().join("gone-456").exists());
        assert!(dir.path().join("stray-file").exists());

        std::fs::create_dir_all(dir.path().join("recent-789")).expect("recent");
        prune_incremental(dir.path(), &keep, std::time::Duration::from_secs(3600));
        assert!(
            dir.path().join("recent-789").exists(),
            "recent sessions are kept"
        );
    }
}
