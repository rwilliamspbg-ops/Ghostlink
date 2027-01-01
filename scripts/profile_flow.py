#!/usr/bin/env python3
"""External profiler harness for the `ghost-link flow` pipeline.

Why a wrapper
-------------
`flow` is a short, single-shot process: one execution, tens to hundreds of
milliseconds, then exit. Sampling that once gives too few samples to attribute
time to stages, and a profile that starts mid-runtime is misleading. This
harness builds the release binary once, warms it up, and records a profile
across a *loop* of N flow invocations.

What it does
------------
* `--tool perf` (default when available): runs
  `perf record -F <freq> -g --call-graph dwarf` over the loop, then writes
  `perf.data`, a flat/text `perf report` to `profile.txt`, and a flamegraph
  SVG when `flamegraph.pl` is on PATH.
* `--tool cargo-flamegraph`: profiles a single flow invocation with
  cargo-flamegraph. That backend cannot aggregate a loop, so the report says so
  plainly; use `perf` when a loop profile is what you need.
* If neither tool is available (or `perf` lacks permission), the script exits
  non-zero with instructions instead of silently producing no profile.

It does not modify `main.rs` or the flow command: the loop is entirely
external, and the flow binary is built from the current tree.

What is and is not profiled
--------------------------
Profiled: the release `flow` process(es) in tcp/inmem/xdp mode, including the
pipeline stages, transport ring/loopback work, and process startup, for the
requested exec_tokens/micro-batch and simulated hidden-dim/dtype.

Not profiled: the LLM itself (there is no model in `flow`), any GPU/kernel
work (this is CPU/loopback), and any network path outside the flow transport.
The per-invocation wall time and the loop's process startup are part of the
sampled cost; read the report with that in mind.

Usage
-----
    python3 scripts/profile_flow.py --runs 30 --exec-tokens 4096 --micro-batch 8 \
        --hidden-dim 4096 --dtype-bytes 2 --output-dir tmp/profile_flow

Exit codes: 0 profile written, 2 usage/build failure, 3 no usable profiler,
4 profiler failure.
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import time
from pathlib import Path


def fail(message: str, code: int = 2) -> int:
    print(f"profile_flow: {message}", file=sys.stderr)
    return code


def build_flow_command(
    repo_root: Path,
    exec_tokens: int,
    micro_batch: int,
    hidden_dim: int | None,
    dtype_bytes: int,
    mode: str,
    local_id: str,
    remote_id: str,
    remote_vram_gb: float,
    remote_mem_gb: float,
) -> tuple[list[str], dict[str, str]]:
    command = [
        str(repo_root / "target" / "release" / "ghost-link"),
        "flow",
        local_id,
        remote_id,
        str(remote_vram_gb),
        str(remote_mem_gb),
        str(exec_tokens),
        str(micro_batch),
        mode,
    ]
    env_extra: dict[str, str] = {}
    if hidden_dim is not None:
        env_extra["GHOSTLINK_FLOW_HIDDEN_DIM"] = str(hidden_dim)
        env_extra["GHOSTLINK_FLOW_DTYPE_BYTES"] = str(dtype_bytes)
    return command, env_extra


def run(command: list[str], cwd: Path, env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        command,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )


def perf_available() -> tuple[bool, str]:
    perf = shutil.which("perf")
    if perf is None:
        return False, "perf not found on PATH"
    probe = run([perf, "stat", "-e", "task-clock", "/bin/true"], Path("."))
    if probe.returncode != 0:
        detail = (probe.stderr or probe.stdout or "").strip().splitlines()
        return False, (
            "perf exists but cannot access hardware events "
            f"({detail[-1] if detail else 'unknown error'}); check "
            "/proc/sys/kernel/perf_event_paranoid and run with the needed "
            "privilege/capability"
        )
    return True, ""


def cargo_flamegraph_available() -> tuple[bool, str]:
    if shutil.which("cargo-flamegraph") is not None:
        return True, ""
    probe = run(["cargo", "flamegraph", "--version"], Path("."))
    if probe.returncode == 0:
        return True, ""
    return False, "cargo-flamegraph is not installed (cargo install cargo-flamegraph)"


def detect_tool(requested: str) -> tuple[str | None, str]:
    if requested == "perf":
        # Explicit request: if perf exists but lacks permissions, still hand back
        # "perf" so perf record fails with exit 4 and the permission hint, rather
        # than silently falling back to a single-shot profile.
        if shutil.which("perf") is None:
            return None, "perf not found on PATH"
        ok, detail = perf_available()
        return ("perf", "") if ok else ("perf", detail)
    if requested == "cargo-flamegraph":
        ok, detail = cargo_flamegraph_available()
        return ("cargo-flamegraph", "") if ok else (None, detail)
    # auto: prefer perf, because it is the only backend that can profile a loop
    ok, detail = perf_available()
    if ok:
        return "perf", ""
    ok2, detail2 = cargo_flamegraph_available()
    if ok2:
        return "cargo-flamegraph", ""
    return None, f"{detail}; {detail2}"


def write_report(
    path: Path,
    *,
    tool: str,
    mode: str,
    exec_tokens: int,
    micro_batch: int,
    hidden_dim: int | None,
    dtype_bytes: int,
    runs: int,
    warmup: int,
    command: list[str],
    env_extra: dict[str, str],
    artifacts: list[str],
    notes: list[str],
    elapsed_s: float,
) -> None:
    payload = {
        "tool": tool,
        "mode": mode,
        "exec_tokens": exec_tokens,
        "micro_batch": micro_batch,
        "hidden_dim": hidden_dim,
        "dtype_bytes": dtype_bytes,
        "bytes_per_token": hidden_dim * dtype_bytes if hidden_dim is not None else 64,
        "loop_runs": runs,
        "warmup_runs": warmup,
        "elapsed_s": round(elapsed_s, 3),
        "flow_command": command,
        "flow_env": env_extra,
        "artifacts": artifacts,
        "notes": notes,
        "profiled": "release flow binary, CPU/loopback, single process per iteration",
        "not_profiled": "LLM model weights, GPU kernels, and any non-flow network path",
    }
    path.write_text(json.dumps(payload, indent=2), encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--repo-root", default=".")
    parser.add_argument("--output-dir", default="tmp/profile_flow")
    parser.add_argument("--mode", choices=["tcp", "inmem", "xdp"], default="tcp")
    parser.add_argument("--exec-tokens", type=int, default=4096)
    parser.add_argument("--micro-batch", type=int, default=8)
    parser.add_argument("--hidden-dim", type=int, default=None)
    parser.add_argument("--dtype-bytes", type=int, default=2)
    parser.add_argument("--runs", type=int, default=30, help="flow invocations inside the profile loop")
    parser.add_argument("--warmup", type=int, default=3, help="warmup invocations before recording")
    parser.add_argument("--freq", type=int, default=999, help="perf sampling frequency Hz")
    parser.add_argument(
        "--tool",
        choices=["auto", "perf", "cargo-flamegraph"],
        default="auto",
        help="auto prefers perf (loop-capable); cargo-flamegraph profiles one invocation",
    )
    parser.add_argument(
        "--no-build",
        action="store_true",
        help="skip cargo build and use target/release/ghost-link as-is",
    )
    parser.add_argument("--local-id", default="iprada-16gb")
    parser.add_argument("--remote-id", default="zenbook-32gb")
    parser.add_argument("--remote-vram-gb", type=float, default=32.0)
    parser.add_argument("--remote-mem-gb", type=float, default=32.0)
    args = parser.parse_args()

    if args.runs <= 0:
        parser.error("--runs must be greater than 0")
    if args.warmup < 0:
        parser.error("--warmup must be 0 or greater")
    if args.micro_batch <= 0:
        parser.error("--micro-batch must be greater than 0")
    if args.exec_tokens <= 0:
        parser.error("--exec-tokens must be greater than 0")

    repo_root = Path(args.repo_root).resolve()
    output_dir = Path(args.output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    # Detect the profiler before building: a missing tool must fail fast with
    # instructions rather than after a full release build.
    tool, detail = detect_tool(args.tool)
    if tool is None:
        print(
            "profile_flow: no usable profiler found.\n"
            f"  {detail}\n\n"
            "Install one and re-run:\n"
            "  Debian/Ubuntu: sudo apt-get install linux-tools-common linux-tools-generic\n"
            "  cargo-flamegraph: cargo install cargo-flamegraph\n"
            "  flamegraph.pl (for the SVG): install the flamegraph package or put "
            "flamegraph.pl on PATH\n\n"
            "This is a hard failure, not a silent skip: a missing profile is not a result.",
            file=sys.stderr,
        )
        return 3

    if not args.no_build:
        print("building release ghost-link ...", flush=True)
        build = run(["cargo", "build", "--release", "-p", "ghost-link"], repo_root)
        if build.returncode != 0:
            print(build.stdout[-4000:], file=sys.stderr)
            print(build.stderr[-4000:], file=sys.stderr)
            return fail("release build failed", 2)

    binary = repo_root / "target" / "release" / "ghost-link"
    if not binary.exists():
        return fail(f"binary not found: {binary} (build it, or pass --no-build only if it exists)", 2)

    command, env_extra = build_flow_command(
        repo_root=repo_root,
        exec_tokens=args.exec_tokens,
        micro_batch=args.micro_batch,
        hidden_dim=args.hidden_dim,
        dtype_bytes=args.dtype_bytes,
        mode=args.mode,
        local_id=args.local_id,
        remote_id=args.remote_id,
        remote_vram_gb=args.remote_vram_gb,
        remote_mem_gb=args.remote_mem_gb,
    )
    env = os.environ.copy()
    env.update(env_extra)
    env["GHOSTLINK_FLOW_ENABLE_REBALANCE"] = "0"

    # Warmup outside the profile so the first invocation's page faults and
    # allocator growth do not dominate the sample.
    for _ in range(args.warmup):
        warm = run([str(binary), *command[1:]], repo_root, env)
        if warm.returncode != 0:
            return fail(
                "warmup flow invocation failed:\n" + (warm.stderr or warm.stdout)[-2000:],
                2,
            )

    started = time.perf_counter()
    artifacts: list[str] = []
    notes: list[str] = []

    if tool == "perf":
        perf_data = output_dir / "perf.data"
        record_cmd = [
            "perf",
            "record",
            "-F",
            str(args.freq),
            "-g",
            "--call-graph",
            "dwarf",
            "-o",
            str(perf_data),
            "--",
            "/bin/sh",
            "-c",
            f"for i in $(seq 1 {args.runs}); do {shlex.quote(str(binary))} {' '.join(shlex.quote(a) for a in command[1:])} >/dev/null 2>&1 || exit 1; done",
        ]
        print("recording profile with perf ...", flush=True)
        recorded = run(record_cmd, repo_root, env)
        if recorded.returncode != 0 or not perf_data.exists() or perf_data.stat().st_size == 0:
            print(recorded.stderr[-4000:], file=sys.stderr)
            return fail(
                "perf record failed (permissions or kernel support). If perf stat works "
                "but record does not, you may need perf_event_paranoid<=1 or a granted "
                "perf_event_paranoid capability.",
                4,
            )
        artifacts.append(str(perf_data))

        report_txt = output_dir / "profile.txt"
        report = run(
            ["perf", "report", "--stdio", "--no-children", "-i", str(perf_data)],
            repo_root,
        )
        if report.returncode == 0:
            report_txt.write_text(report.stdout, encoding="utf-8")
            artifacts.append(str(report_txt))
        else:
            notes.append("perf report failed; perf.data is still available for inspection.")

        flamegraph_pl = shutil.which("flamegraph.pl")
        if flamegraph_pl:
            svg = output_dir / "flamegraph.svg"
            scripted = subprocess.run(
                ["/bin/sh", "-c", f"perf script -i {shlex.quote(str(perf_data))} | {shlex.quote(flamegraph_pl)}"],
                cwd=repo_root,
                capture_output=True,
                text=True,
                check=False,
            )
            if scripted.returncode == 0 and svg.exists() is False:
                svg.write_text(scripted.stdout, encoding="utf-8")
                artifacts.append(str(svg))
            elif scripted.returncode != 0:
                notes.append("flamegraph.pl ran but SVG generation failed; see profile.txt.")
        else:
            notes.append(
                "flamegraph.pl not found; profile.txt and perf.data are the artifacts. "
                "Generate an SVG with: perf script -i perf.data | flamegraph.pl > flamegraph.svg"
            )
        notes.append(
            "The loop samples process startup and teardown as well as the pipeline; "
            "per-stage shares include that fixed overhead."
        )
    else:  # cargo-flamegraph: single invocation, explicitly not a loop profile
        svg = output_dir / "flamegraph.svg"
        print("profiling a single flow invocation with cargo-flamegraph ...", flush=True)
        profiled = run(
            [
                "cargo",
                "flamegraph",
                "--release",
                "--bin",
                "ghost-link",
                "--",
                *command[1:],
            ],
            repo_root,
            env,
        )
        if profiled.returncode != 0 or not svg.exists():
            print(profiled.stderr[-4000:], file=sys.stderr)
            return fail(
                "cargo-flamegraph failed. Note: this backend profiles one short flow "
                "invocation, not the loop; use --tool perf for a loop profile.",
                4,
            )
        artifacts.append(str(svg))
        notes.append(
            "cargo-flamegraph profiles a single flow invocation; this is not a loop "
            "profile and startup/teardown are a larger share of the samples. Use "
            "--tool perf for the loop."
        )

    elapsed = time.perf_counter() - started
    write_report(
        output_dir / "profile.json",
        tool=tool,
        mode=args.mode,
        exec_tokens=args.exec_tokens,
        micro_batch=args.micro_batch,
        hidden_dim=args.hidden_dim,
        dtype_bytes=args.dtype_bytes,
        runs=args.runs if tool == "perf" else 1,
        warmup=args.warmup,
        command=command,
        env_extra=env_extra,
        artifacts=artifacts,
        notes=notes,
        elapsed_s=elapsed,
    )
    print(f"profile written to {output_dir} (tool={tool}, {elapsed:.1f}s)")
    for artifact in artifacts:
        print(f"  - {artifact}")
    for note in notes:
        print(f"  note: {note}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())