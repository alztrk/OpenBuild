//! Critical-path parallel DAG scheduler with `rustc` pipelining and
//! `jobserver` integration.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use openbuild_buildscript::{BuildScriptOutput, parse_output};
use openbuild_resolve::PackageKey;
use openbuild_toolchain::Toolchain;
use serde::Deserialize;

use crate::fingerprint::{
    SavedBuildScriptOutput, UnitFingerprint, combined_fingerprint_hash, compute_config_hash,
    compute_unit_hash, hash_inputs, is_fresh, load_fingerprint, save_fingerprint,
    snapshot_build_script_watches,
};
use crate::profile::ProfileSettings;
use crate::{BuildError, BuildMode, BuildPlan, BuildReport, CrateType, Unit};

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

/// Information passed from the coordinator thread to a worker executing one unit.
struct UnitJob {
    index: usize,
    unit: Unit,
    unit_hash: String,
    config_hash: String,
    mode: BuildMode,
    is_local: bool,
    profile_settings: ProfileSettings,
    rustflags: Vec<String>,
    deps_dir: PathBuf,
    incremental_dir: PathBuf,
    fingerprint_path: PathBuf,
    dep_info_path: PathBuf,
    extern_paths: Vec<(String, PathBuf)>,
    script_output: Option<BuildScriptOutput>,
    transitive_link_libs: Vec<String>,
    transitive_link_search: Vec<String>,
    out_dir: Option<PathBuf>,
    run_script_only: bool,
    skip_compile: bool,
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
    fingerprint: UnitFingerprint,
    script_output: Option<BuildScriptOutput>,
    rebuilt: bool,
}

/// Per-unit graph metadata computed once before scheduling.
struct UnitMeta {
    mode: BuildMode,
    is_local: bool,
    profile_settings: ProfileSettings,
    unit_hash: String,
    direct_deps: Vec<usize>,
    build_script_dep: Option<usize>,
    transitive_lib_deps: Vec<usize>,
    priority: usize,
    deps_dir: PathBuf,
    fingerprint_path: PathBuf,
    dep_info_path: PathBuf,
    meta_artifact_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitState {
    Pending,
    Running,
    Done,
}

/// Executes `plan` in parallel with pipelining and fingerprint skipping.
#[allow(clippy::too_many_lines)] // scheduler state machine kept together for clarity
pub(crate) fn execute_plan(
    plan: &BuildPlan,
    toolchain: &Toolchain,
    mode: BuildMode,
    jobs: usize,
) -> Result<BuildReport, BuildError> {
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
    let toolchain_fp = toolchain.fingerprint();
    let jobs = jobs.max(1);
    let jobserver = jobserver::Client::new(jobs).ok();

    let metas = build_unit_metas(plan, mode, &deps_dir, &fp_dir, &rustflags, &toolchain_fp);
    let count = plan.units.len();
    if count == 0 {
        return Ok(BuildReport {
            compiled: 0,
            cached: 0,
        });
    }

    let mut states = vec![UnitState::Pending; count];
    let mut meta_paths: Vec<Option<PathBuf>> = vec![None; count];
    let mut link_artifacts: Vec<Option<PathBuf>> = vec![None; count];
    let mut rebuilt_flags = vec![false; count];
    let mut config_hashes: Vec<Option<String>> = vec![None; count];
    let mut combined_hashes: Vec<Option<String>> = vec![None; count];
    let mut script_outputs: BTreeMap<PackageKey, BuildScriptOutput> = BTreeMap::new();
    let mut cached_count = 0usize;
    let mut compiled_count = 0usize;
    let mut in_flight = 0usize;

    let (tx, rx) = mpsc::channel::<WorkerEvent>();

    std::thread::scope(|scope| -> Result<(), BuildError> {
        loop {
            // Try to launch or cache-skip every ready unit, prioritizing the
            // longest critical path first.
            loop {
                let mut ready: Vec<usize> = (0..count)
                    .filter(|&index| {
                        states[index] == UnitState::Pending
                            && is_ready(
                                index,
                                &plan.units,
                                &metas,
                                &states,
                                &meta_paths,
                                &link_artifacts,
                            )
                    })
                    .collect();

                if ready.is_empty() {
                    break;
                }

                ready.sort_by(|&left, &right| {
                    metas[right]
                        .priority
                        .cmp(&metas[left].priority)
                        .then_with(|| left.cmp(&right))
                });

                let mut progressed = false;

                for index in ready {
                    let unit = &plan.units[index];
                    let meta = &metas[index];

                    let any_dep_rebuilt = meta
                        .direct_deps
                        .iter()
                        .chain(meta.build_script_dep.iter())
                        .any(|&dep| rebuilt_flags[dep]);

                    let dep_hashes_ready = meta
                        .direct_deps
                        .iter()
                        .chain(meta.build_script_dep.iter())
                        .all(|&dep| combined_hashes[dep].is_some());

                    let dep_config_hashes: Vec<String> = meta
                        .direct_deps
                        .iter()
                        .chain(meta.build_script_dep.iter())
                        .filter_map(|&dep| combined_hashes[dep].clone())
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

                    // Fast path: when no dependency was rebuilt, check the saved
                    // fingerprint synchronously on the coordinator thread.
                    let saved = if !any_dep_rebuilt && dep_hashes_ready {
                        load_fingerprint(&meta.fingerprint_path)
                    } else {
                        None
                    };

                    if let Some(saved) = saved {
                        if is_fresh(&saved, &config_hash, &unit.package_root) {
                            states[index] = UnitState::Done;
                            cached_count += 1;
                            rebuilt_flags[index] = false;
                            config_hashes[index] = Some(config_hash);
                            combined_hashes[index] = Some(combined_fingerprint_hash(&saved));
                            if let Some(first_artifact) = saved.artifacts.first() {
                                link_artifacts[index] = Some(PathBuf::from(first_artifact));
                            }
                            if (meta.mode == BuildMode::Build && unit.crate_type == CrateType::Lib)
                                || (meta.mode == BuildMode::Check
                                    && matches!(
                                        unit.crate_type,
                                        CrateType::Lib | CrateType::ProcMacro
                                    ))
                            {
                                meta_paths[index] = Some(meta.meta_artifact_path.clone());
                            }
                            if unit.crate_type == CrateType::BuildScript {
                                if let Some(saved_script) = saved.script_output {
                                    script_outputs
                                        .insert(unit.package.clone(), saved_script.into());
                                }
                            }
                            progressed = true;
                            continue;
                        }
                    }

                    if in_flight >= jobs {
                        continue;
                    }

                    // If only a build script's rerun-if-changed/env watch went stale
                    // while its compiled binary and inputs are unchanged, skip rustc
                    // and only re-run the existing executable.
                    let run_script_only = unit.crate_type == CrateType::BuildScript
                        && !any_dep_rebuilt
                        && dep_hashes_ready
                        && load_fingerprint(&meta.fingerprint_path).is_some_and(|saved| {
                            saved.config_hash == config_hash
                                && !saved.artifacts.is_empty()
                                && saved.artifacts.iter().all(|p| Path::new(p).is_file())
                                && saved.inputs.iter().all(|(p, expected)| {
                                    crate::fingerprint::hash_path(Path::new(p)).ok().as_ref()
                                        == Some(expected)
                                })
                        });

                    let extern_paths = build_extern_paths(
                        unit,
                        meta,
                        &plan.units,
                        &metas,
                        &meta_paths,
                        &link_artifacts,
                    )?;

                    let (transitive_link_libs, transitive_link_search) =
                        collect_transitive_link_flags(unit, meta, &plan.units, &script_outputs);

                    let out_dir = if unit.crate_type != CrateType::BuildScript
                        && script_outputs.contains_key(&unit.package)
                    {
                        Some(plan.build_out_dir(&unit.package))
                    } else {
                        None
                    };

                    let job = UnitJob {
                        index,
                        unit: unit.clone(),
                        unit_hash: meta.unit_hash.clone(),
                        config_hash,
                        mode: meta.mode,
                        is_local: meta.is_local,
                        profile_settings: meta.profile_settings.clone(),
                        rustflags: rustflags.clone(),
                        deps_dir: meta.deps_dir.clone(),
                        incremental_dir: incremental_dir.clone(),
                        fingerprint_path: meta.fingerprint_path.clone(),
                        dep_info_path: meta.dep_info_path.clone(),
                        extern_paths,
                        script_output,
                        transitive_link_libs,
                        transitive_link_search,
                        out_dir,
                        run_script_only,
                        skip_compile: false,
                    };

                    states[index] = UnitState::Running;
                    in_flight += 1;
                    progressed = true;

                    let tx_worker = tx.clone();
                    let jobserver_ref = jobserver.as_ref();
                    scope.spawn(move || {
                        let result = run_unit_job(plan, toolchain, &job, jobserver_ref, &tx_worker);
                        let _ = tx_worker.send(WorkerEvent::Finished {
                            index,
                            result: Box::new(result),
                        });
                    });
                }

                if !progressed {
                    break;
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
                }
                WorkerEvent::Finished { index, result } => {
                    in_flight -= 1;
                    let outcome = (*result)?;
                    states[index] = UnitState::Done;
                    rebuilt_flags[index] = outcome.rebuilt;
                    if outcome.rebuilt {
                        compiled_count += 1;
                    } else {
                        cached_count += 1;
                    }
                    if let Some(meta) = outcome.meta_artifact {
                        meta_paths[index] = Some(meta);
                    }
                    if let Some(artifact) = outcome.artifact {
                        link_artifacts[index] = Some(artifact);
                    }
                    if let Some(script_output) = outcome.script_output {
                        script_outputs.insert(plan.units[index].package.clone(), script_output);
                    }
                    config_hashes[index] = Some(outcome.fingerprint.config_hash.clone());
                    combined_hashes[index] = Some(combined_fingerprint_hash(&outcome.fingerprint));
                }
            }
        }
    })?;

    Ok(BuildReport {
        compiled: compiled_count,
        cached: cached_count,
    })
}

#[allow(clippy::too_many_lines)] // one linear graph metadata pass
fn build_unit_metas(
    plan: &BuildPlan,
    mode: BuildMode,
    deps_dir: &Path,
    fp_dir: &Path,
    rustflags: &[String],
    toolchain_fp: &str,
) -> Vec<UnitMeta> {
    let count = plan.units.len();
    let mut lib_unit_by_pkg: BTreeMap<PackageKey, usize> = BTreeMap::new();
    let mut script_unit_by_pkg: BTreeMap<PackageKey, usize> = BTreeMap::new();

    for (index, unit) in plan.units.iter().enumerate() {
        match unit.crate_type {
            CrateType::Lib | CrateType::ProcMacro => {
                lib_unit_by_pkg.insert(unit.package.clone(), index);
            }
            CrateType::BuildScript => {
                script_unit_by_pkg.insert(unit.package.clone(), index);
            }
            CrateType::Bin => {}
        }
    }

    let mut direct_deps_all: Vec<Vec<usize>> = Vec::with_capacity(count);
    let mut build_script_deps: Vec<Option<usize>> = Vec::with_capacity(count);
    let mut unit_modes: Vec<BuildMode> = Vec::with_capacity(count);
    let mut profile_settings_all: Vec<ProfileSettings> = Vec::with_capacity(count);

    for unit in &plan.units {
        let effective_mode = if unit.crate_type == CrateType::BuildScript
            || plan.full_build.contains(&unit.package)
        {
            BuildMode::Build
        } else {
            mode
        };
        unit_modes.push(effective_mode);
        profile_settings_all.push(ProfileSettings::resolve(
            plan.profile,
            unit.crate_type,
            &plan.profiles,
        ));

        let mut deps = Vec::new();
        for dep in &unit.dependencies {
            if let Some(&dep_index) = lib_unit_by_pkg.get(&dep.package) {
                if !deps.contains(&dep_index) {
                    deps.push(dep_index);
                }
            }
        }
        direct_deps_all.push(deps);

        let script_dep = if unit.crate_type == CrateType::BuildScript {
            None
        } else {
            script_unit_by_pkg.get(&unit.package).copied()
        };
        build_script_deps.push(script_dep);
    }

    // Compute transitive lib dependencies so linking binaries/proc-macros waits
    // for every upstream `.rlib` even when intermediate libs started via `.rmeta`.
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

    // Compute critical-path priority: longest chain of dependents plus a slight
    // boost for build scripts and proc-macros.
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];
    for index in 0..count {
        for &dep in &direct_deps_all[index] {
            dependents[dep].push(index);
        }
        if let Some(script_dep) = build_script_deps[index] {
            dependents[script_dep].push(index);
        }
    }

    let mut priority = vec![1usize; count];
    for index in (0..count).rev() {
        let max_child = dependents[index]
            .iter()
            .map(|&child| priority[child])
            .max()
            .unwrap_or(0);
        let role_bonus = usize::from(matches!(
            plan.units[index].crate_type,
            CrateType::BuildScript | CrateType::ProcMacro
        ));
        priority[index] = 1 + max_child + role_bonus;
    }

    // Units are in topological order, so every dependency hash is already computed.
    let mut unit_hashes: Vec<String> = Vec::with_capacity(count);
    let mut metas = Vec::with_capacity(count);

    for index in 0..count {
        let unit = &plan.units[index];
        let effective_mode = unit_modes[index];
        let mode_tag = match effective_mode {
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
            toolchain_fp,
            &dep_hashes,
            mode_tag,
        );
        unit_hashes.push(unit_hash.clone());

        let dep_info_path = deps_dir.join(format!("{}-{unit_hash}.d", unit.crate_name));
        let fingerprint_path = fp_dir.join(format!("{}-{unit_hash}.json", unit.crate_name));
        let meta_artifact_path =
            expected_meta_artifact_path(unit, effective_mode, deps_dir, &unit_hash);

        metas.push(UnitMeta {
            mode: effective_mode,
            is_local: unit.package.source.is_none(),
            profile_settings: profile_settings_all[index].clone(),
            unit_hash,
            direct_deps: direct_deps_all[index].clone(),
            build_script_dep: build_script_deps[index],
            transitive_lib_deps: transitive_lib_deps_all[index].clone(),
            priority: priority[index],
            deps_dir: deps_dir.to_path_buf(),
            fingerprint_path,
            dep_info_path,
            meta_artifact_path,
        });
    }

    metas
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
        (CrateType::BuildScript, _) | (CrateType::Bin, BuildMode::Build) => unit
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

    if let Some(script_dep) = meta.build_script_dep {
        if states[script_dep] != UnitState::Done {
            return false;
        }
    }

    let needs_full_link = meta.mode == BuildMode::Build
        && matches!(
            unit.crate_type,
            CrateType::Bin | CrateType::BuildScript | CrateType::ProcMacro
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
    metas: &[UnitMeta],
    meta_paths: &[Option<PathBuf>],
    link_artifacts: &[Option<PathBuf>],
) -> Result<Vec<(String, PathBuf)>, BuildError> {
    let needs_full_link = meta.mode == BuildMode::Build
        && matches!(
            unit.crate_type,
            CrateType::Bin | CrateType::BuildScript | CrateType::ProcMacro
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

    let _ = metas;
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
        CrateType::Bin | CrateType::ProcMacro | CrateType::BuildScript
    ) {
        for &dep_index in &meta.transitive_lib_deps {
            push_from(&units[dep_index].package);
        }
    }

    (libs, search)
}

#[allow(clippy::too_many_lines)] // one rustc + optional build.rs execution
fn run_unit_job(
    plan: &BuildPlan,
    toolchain: &Toolchain,
    job: &UnitJob,
    jobserver: Option<&jobserver::Client>,
    tx: &mpsc::Sender<WorkerEvent>,
) -> Result<UnitOutcome, BuildError> {
    let unit = &job.unit;
    let is_binary_output = matches!(unit.crate_type, CrateType::Bin | CrateType::BuildScript)
        && job.mode == BuildMode::Build;

    if let Some(parent) = unit.output.as_deref().and_then(Path::parent) {
        std::fs::create_dir_all(parent).map_err(|source| BuildError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let mut emitted_link: Option<PathBuf> = None;
    let mut emitted_meta: Option<PathBuf> = None;

    if !job.skip_compile && !job.run_script_only {
        let mut command = Command::new(toolchain.rustc());
        if let Some(server) = jobserver {
            server.configure(&mut command);
        }

        command
            .arg("--crate-name")
            .arg(&unit.crate_name)
            .arg("--edition")
            .arg(unit.edition.as_str())
            .arg(&unit.src_path)
            .arg("--crate-type")
            .arg(match unit.crate_type {
                CrateType::Lib => "lib",
                CrateType::ProcMacro => "proc-macro",
                CrateType::Bin | CrateType::BuildScript => "bin",
            })
            .arg("-C")
            .arg(format!("metadata={}", job.unit_hash))
            .arg("-C")
            .arg(format!("extra-filename=-{}", job.unit_hash))
            .arg("--error-format=json")
            .arg("--json=artifacts,diagnostic-rendered-ansi")
            .arg("-L")
            .arg(format!("dependency={}", job.deps_dir.display()))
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

        if !job.is_local {
            command.arg("--cap-lints").arg("allow");
        }

        match (unit.crate_type, job.mode) {
            (CrateType::Lib, BuildMode::Build) => {
                command
                    .arg("--emit=dep-info,metadata,link")
                    .arg("--out-dir")
                    .arg(&job.deps_dir);
            }
            (CrateType::ProcMacro, BuildMode::Build) => {
                command
                    .arg("--emit=dep-info,link")
                    .arg("--out-dir")
                    .arg(&job.deps_dir);
            }
            (_, BuildMode::Check) => {
                command
                    .arg("--emit=dep-info,metadata")
                    .arg("--out-dir")
                    .arg(&job.deps_dir);
            }
            (CrateType::Bin | CrateType::BuildScript, BuildMode::Build) => {
                command.arg(format!(
                    "--emit=dep-info={},link",
                    job.dep_info_path.display()
                ));
                if let Some(output) = &unit.output {
                    command.arg("-o").arg(output);
                }
            }
        }

        if unit.crate_type == CrateType::ProcMacro {
            command.arg("--extern").arg("proc_macro");
        }

        command
            .arg("-C")
            .arg(format!("opt-level={}", job.profile_settings.opt_level))
            .arg("-C")
            .arg(format!("debuginfo={}", job.profile_settings.debuginfo));

        if let Some(cgu) = job.profile_settings.codegen_units {
            command.arg("-C").arg(format!("codegen-units={cgu}"));
        }
        if let Some(lto) = &job.profile_settings.lto {
            command.arg("-C").arg(format!("lto={lto}"));
        }
        if job.is_local && job.profile_settings.incremental && job.mode == BuildMode::Build {
            std::fs::create_dir_all(&job.incremental_dir).map_err(|source| BuildError::Io {
                path: job.incremental_dir.clone(),
                source,
            })?;
            command
                .arg("-C")
                .arg(format!("incremental={}", job.incremental_dir.display()));
        }

        for flag in &job.rustflags {
            command.arg(flag);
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
                            if unit.crate_type == CrateType::Lib && job.mode == BuildMode::Build {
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
                    Ok(RustcMessage::Diagnostic {
                        rendered: Some(rendered),
                    }) => {
                        diagnostics.push_str(&rendered);
                    }
                    Ok(RustcMessage::Diagnostic { rendered: None } | RustcMessage::Other) => {}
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

        if !diagnostics.trim().is_empty() {
            eprint!("{diagnostics}");
        }
    }

    let final_artifact = if is_binary_output {
        unit.output.clone().or(emitted_link)
    } else if job.mode == BuildMode::Check {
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
        let output = plan.run_build_script(unit, toolchain, jobserver)?;
        for warning in &output.warnings {
            eprintln!("warning({}): {warning}", unit.package.name);
        }
        Some(output)
    } else {
        None
    };

    let inputs = hash_inputs(&job.dep_info_path, &unit.src_path);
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

    let (watched_paths, watched_env) = script_output
        .as_ref()
        .map(|output| snapshot_build_script_watches(&unit.package_root, output))
        .unwrap_or_default();

    let fingerprint = UnitFingerprint {
        config_hash: job.config_hash.clone(),
        inputs,
        artifacts,
        script_output: script_output.as_ref().map(SavedBuildScriptOutput::from),
        watched_env,
        watched_paths,
    };

    if let Err(error) = save_fingerprint(&job.fingerprint_path, &fingerprint) {
        eprintln!(
            "warning: failed to persist fingerprint `{}`: {error}",
            job.fingerprint_path.display()
        );
    }

    Ok(UnitOutcome {
        artifact: final_artifact,
        meta_artifact: emitted_meta,
        fingerprint,
        script_output,
        rebuilt: true,
    })
}

#[allow(dead_code)] // kept for clarity when inspecting build script outputs
pub(crate) fn parse_script_stdout(stdout: &str) -> BuildScriptOutput {
    parse_output(stdout)
}
