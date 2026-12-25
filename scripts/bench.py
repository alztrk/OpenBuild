#!/usr/bin/env python3
"""Head-to-head benchmark kit: Cargo vs OpenBuild.

Runs the same scenarios against a git checkout with both tools and prints a
markdown table (plus optional JSON):

  cold        fresh build with every target directory wiped (and the global
              OpenBuild CAS cleared, so nobody gets a head start)
  warm-noop   rebuild immediately after with no changes
  warm-touch  rebuild after appending a comment to one source file (then
              restores the file)
  worktree    build the same commit in a second git worktree: Cargo starts
              from an empty target directory there, OpenBuild restores units
              from the machine-wide CAS populated by the first checkout

Usage:
  python scripts/bench.py --repo ../OpenTaskbar --openbuild target/release/openbuild.exe
  python scripts/bench.py --repo . --profile dev --scenarios cold,warm-noop
  python scripts/bench.py --repo . --json bench.json --no-warm-touch

Notes:
  - RUSTC_WRAPPER / RUSTC_WORKSPACE_WRAPPER are removed for the child
    processes so an sccache (or similar) cache cannot skew either tool.
    Pass --keep-rustc-wrapper to measure with the ambient wrapper.
  - Cargo is called with --offline; run `cargo fetch` first if the registry
    cache is cold.
  - The worktree scenario leaves a detached worktree until it finishes and
    removes it afterwards.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SCENARIOS = ("cold", "warm-noop", "warm-touch", "worktree")


def exe(name: str) -> str:
    return name + (".exe" if os.name == "nt" else "")


def build_env(keep_wrapper: bool) -> dict[str, str]:
    env = dict(os.environ)
    if not keep_wrapper:
        env.pop("RUSTC_WRAPPER", None)
        env.pop("RUSTC_WORKSPACE_WRAPPER", None)
    return env


def run(cmd: list[str], cwd: Path, env: dict[str, str]) -> tuple[float, int, str]:
    start = time.perf_counter()
    proc = subprocess.run(
        cmd,
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    elapsed = time.perf_counter() - start
    tail = "\n".join(proc.stdout.strip().splitlines()[-4:])
    return elapsed, proc.returncode, tail


def remove_tree(path: Path) -> None:
    if path.exists():
        shutil.rmtree(path, ignore_errors=True)


def git(repo: Path, *args: str) -> str:
    out = subprocess.run(
        ["git", *args],
        cwd=str(repo),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        check=True,
    )
    return out.stdout.strip()


def cargo_target_dir(repo: Path, env: dict[str, str]) -> Path:
    if env.get("CARGO_TARGET_DIR"):
        return Path(env["CARGO_TARGET_DIR"])
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline"],
        cwd=str(repo),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        check=True,
    )
    return Path(json.loads(out.stdout)["target_directory"])


def openbuild_target_dir(repo: Path, env: dict[str, str]) -> Path:
    override = env.get("OPENBUILD_TARGET_DIR")
    return Path(override) if override else repo / "target"


def openbuild_cas_dir(env: dict[str, str]) -> Path:
    home = Path(env.get("USERPROFILE") or env.get("HOME") or Path.home())
    return home / ".openbuild" / "cache" / "cas"


def tool_commands(profile: str) -> tuple[list[str], list[str]]:
    cargo = ["cargo", "build", "--offline"]
    ob = ["openbuild", "build"]
    if profile == "release":
        cargo.append("--release")
        ob.append("--release")
    return cargo, ob


def pick_touch_file(repo: Path) -> str:
    files = git(repo, "ls-files", "*/src/lib.rs", "src/lib.rs").splitlines()
    if not files:
        files = [f for f in git(repo, "ls-files", "*.rs").splitlines()]
    if not files:
        raise SystemExit("no tracked .rs file to touch; pass --touch")
    files.sort(key=lambda f: (f.count("/"), len(f), f))
    return files[0]


def measure(
    name: str,
    cargo_cmd: list[str],
    ob_cmd: list[str],
    repo: Path,
    env: dict[str, str],
    wipe_before_openbuild: bool,
    results: list[dict],
    cargo_dir: Path,
    ob_dir: Path,
) -> None:
    c_time, c_rc, c_tail = run(cargo_cmd, repo, env)
    remove_tree(cargo_dir)
    if wipe_before_openbuild:
        remove_tree(ob_dir)
    o_time, o_rc, o_tail = run(ob_cmd, repo, env)
    row = {
        "scenario": name,
        "cargo_seconds": round(c_time, 2),
        "openbuild_seconds": round(o_time, 2),
        "speedup": round(c_time / o_time, 2) if o_time > 0 else None,
        "cargo_rc": c_rc,
        "openbuild_rc": o_rc,
    }
    results.append(row)
    status = "ok" if c_rc == 0 and o_rc == 0 else "FAILED"
    print(
        f"[{name}] cargo {c_time:8.2f}s  openbuild {o_time:8.2f}s  "
        f"x{row['speedup']}  ({status})",
        flush=True,
    )
    if c_rc != 0:
        print(f"--- cargo output (tail) ---\n{c_tail}", file=sys.stderr)
    if o_rc != 0:
        print(f"--- openbuild output (tail) ---\n{o_tail}", file=sys.stderr)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repo", default=".", help="git checkout to benchmark (default: .)")
    parser.add_argument("--openbuild", default="openbuild", help="path to the openbuild binary")
    parser.add_argument("--profile", choices=("release", "dev"), default="release")
    parser.add_argument(
        "--scenarios",
        default=",".join(SCENARIOS),
        help=f"comma separated subset of {','.join(SCENARIOS)}",
    )
    parser.add_argument("--touch", help="file (repo-relative) modified by warm-touch")
    parser.add_argument("--worktree", help="path of the second worktree used by worktree")
    parser.add_argument("--json", help="also write the results as JSON to this path")
    parser.add_argument("--keep-rustc-wrapper", action="store_true")
    parser.add_argument("--keep-cas", action="store_true", help="do not clear the OpenBuild CAS")
    parser.add_argument("--cargo-arg", action="append", default=[], help="extra cargo build arg")
    parser.add_argument("--openbuild-arg", action="append", default=[], help="extra openbuild arg")
    args = parser.parse_args()

    repo = Path(args.repo).resolve()
    env = build_env(args.keep_rustc_wrapper)
    cargo_base, ob_base = tool_commands(args.profile)
    cargo_cmd = cargo_base + args.cargo_arg
    ob_cmd = [args.openbuild] + ob_base[1:] + args.openbuild_arg
    cargo_dir = cargo_target_dir(repo, env)
    ob_dir = openbuild_target_dir(repo, env)
    cas_dir = openbuild_cas_dir(env)
    chosen = [s.strip() for s in args.scenarios.split(",") if s.strip()]
    unknown = [s for s in chosen if s not in SCENARIOS]
    if unknown:
        parser.error(f"unknown scenarios: {', '.join(unknown)}")

    results: list[dict] = []
    touch_file = args.touch or (pick_touch_file(repo) if "warm-touch" in chosen else None)

    if "cold" in chosen:
        remove_tree(cargo_dir)
        remove_tree(ob_dir)
        if not args.keep_cas:
            remove_tree(cas_dir)
        measure(
            "cold",
            cargo_cmd,
            ob_cmd,
            repo,
            env,
            wipe_before_openbuild=True,
            results=results,
            cargo_dir=cargo_dir,
            ob_dir=ob_dir,
        )

    if "warm-noop" in chosen:
        measure(
            "warm-noop",
            cargo_cmd,
            ob_cmd,
            repo,
            env,
            wipe_before_openbuild=False,
            results=results,
            cargo_dir=cargo_dir,
            ob_dir=ob_dir,
        )

    if "warm-touch" in chosen and touch_file is not None:
        target = repo / touch_file
        original = target.read_bytes()
        target.write_bytes(original + b"\n// bench touch\n")
        try:
            measure(
                "warm-touch",
                cargo_cmd,
                ob_cmd,
                repo,
                env,
                wipe_before_openbuild=False,
                results=results,
                cargo_dir=cargo_dir,
                ob_dir=ob_dir,
            )
        finally:
            target.write_bytes(original)

    if "worktree" in chosen:
        wt = Path(args.worktree).resolve() if args.worktree else Path(
            tempfile.mkdtemp(prefix="openbuild-bench-wt-")
        )
        if wt.exists():
            remove_tree(wt)
        wt.parent.mkdir(parents=True, exist_ok=True)
        git(repo, "worktree", "add", "--detach", str(wt), "HEAD")
        try:
            wt_env = dict(env)
            wt_cargo_dir = cargo_target_dir(wt, wt_env)
            wt_ob_dir = openbuild_target_dir(wt, wt_env)
            remove_tree(wt_cargo_dir)
            remove_tree(wt_ob_dir)
            measure(
                "worktree",
                cargo_cmd,
                ob_cmd,
                wt,
                wt_env,
                wipe_before_openbuild=True,
                results=results,
                cargo_dir=wt_cargo_dir,
                ob_dir=wt_ob_dir,
            )
        finally:
            subprocess.run(
                ["git", "worktree", "remove", "--force", str(wt)],
                cwd=str(repo),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
            remove_tree(wt)

    print()
    print("| Scenario | Cargo | OpenBuild | Speedup |")
    print("| --- | ---: | ---: | ---: |")
    for row in results:
        print(
            f"| {row['scenario']} | {row['cargo_seconds']:.2f}s | "
            f"{row['openbuild_seconds']:.2f}s | {row['speedup']}x |"
        )

    if args.json:
        commit = git(repo, "rev-parse", "--short", "HEAD")
        payload = {
            "repo": str(repo),
            "commit": commit,
            "profile": args.profile,
            "date": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "host": platform.node(),
            "platform": platform.platform(),
            "cpus": os.cpu_count(),
            "rustc_wrapper_removed": not args.keep_rustc_wrapper,
            "openbuild": args.openbuild,
            "results": results,
        }
        Path(args.json).write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(f"\nwrote {args.json}")

    return 0 if all(r["cargo_rc"] == 0 and r["openbuild_rc"] == 0 for r in results) else 1


if __name__ == "__main__":
    sys.exit(main())
