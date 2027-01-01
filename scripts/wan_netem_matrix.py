#!/usr/bin/env python3
"""WAN/netem matrix for the Ghostlink ggml-rpc split path.

Applies `tc qdisc netem` delay/loss profiles (default 0/10/30/50 ms x 0/1% loss)
to an interface and runs scripts/two_node_split_lan.py for each profile, then
reports streaming TTFT and tokens/s for the single-node baseline vs the split,
plus the split benefit per profile.

Prerequisites: root or CAP_NET_ADMIN on the host/netns owning --interface, and
the `tc` binary. If either is missing (common in unprivileged containers), the
script exits 3 with a clear MANUAL/BLOCKED status and the exact commands — it
does not fabricate a pass.

What this measures: the RPC tensor-split path under emulated link latency/loss
on the chosen interface. With --interface lo this is loopback traffic with
netem inserted (a latency/loss emulator, not a physical NIC); with a real
interface/veth pair or two hosts it is a real link. The JSON label states which.

Examples:
  # loopback netem (needs CAP_NET_ADMIN; e.g. privileged container or root)
  sudo python3 scripts/wan_netem_matrix.py --interface lo \
    --model models/stories15M-q4_0.gguf --runs 3

  # real LAN: netem on the coordinator's egress interface, coordinator/worker remote
  sudo python3 scripts/wan_netem_matrix.py --interface eth0 --mode lan \
    --coordinator-url http://10.0.0.87:8080 \
    --single-node-url http://10.0.0.87:8081 \
    --worker-addr 10.0.0.29:50052 \
    --harness-arg "--worker-evidence-command=ssh root@10.0.0.29 cat /tmp/ggml-rpc-server.log"

  # manual/no-privileges path: print the exact commands and exit 3
  python3 scripts/wan_netem_matrix.py --manual-only
"""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
from pathlib import Path

DEFAULT_DELAYS = "0,10,30,50"
DEFAULT_LOSS = "0,0.01"


def log(msg: str) -> None:
    print(f"[netem] {msg}", flush=True)


def run(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, text=True, **kwargs)


def tc_apply(interface: str, delay_ms: int, loss: float, tc_bin: str) -> tuple[bool, str]:
    loss_spec = f"{loss * 100:g}%"
    cmd = [tc_bin, "qdisc", "replace", "dev", interface, "root", "netem",
           f"delay {delay_ms}ms", f"loss {loss_spec}"]
    result = run(cmd)
    output = (result.stdout + result.stderr).strip()
    return result.returncode == 0, output


def tc_del(interface: str, tc_bin: str) -> tuple[bool, str]:
    result = run([tc_bin, "qdisc", "del", "dev", interface, "root"])
    return result.returncode == 0, (result.stdout + result.stderr).strip()


def tc_show(interface: str, tc_bin: str) -> str:
    result = run([tc_bin, "qdisc", "show", "dev", interface])
    return (result.stdout + result.stderr).strip()


def manual_instructions(interface: str, delays: list[int], losses: list[float], tc_bin: str) -> str:
    lines = [
        "MANUAL / REAL RUN REQUIRED — netem could not be applied here.",
        f"interface={interface} tc={tc_bin}",
        "",
        "The matrix needs root/CAP_NET_ADMIN on the namespace that owns the interface.",
        "Exact commands (one profile shown; loop over the matrix):",
        f"  sudo {tc_bin} qdisc replace dev {interface} root netem delay 10ms loss 1%",
        f"  sudo python3 scripts/two_node_split_lan.py --model <MODEL> --runs 3 \\",
        f"    --require-parity --require-compute-split --output-dir tmp/netem_10ms_1pct",
        f"  sudo {tc_bin} qdisc del dev {interface} root",
        "",
        "Then re-run this script with the same privileges, or drive the matrix by hand",
        "and fill results/docs/DISTRIBUTED_BENCHMARKS.md with the real numbers.",
        "No numbers in this run are measured.",
    ]
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--interface", default="lo")
    parser.add_argument("--tc", default="tc")
    parser.add_argument("--delays", default=DEFAULT_DELAYS, help="comma-separated ms, e.g. 0,10,30,50")
    parser.add_argument("--loss", default=DEFAULT_LOSS, help="comma-separated fractions, e.g. 0,0.01")
    parser.add_argument("--runs", type=int, default=3, help="harness runs per profile (default 3)")
    parser.add_argument("--model", default="", help="GGUF model path passed to the two-node harness (not needed with --manual-only)")
    parser.add_argument("--llama-server-bin", default="llama-server")
    parser.add_argument("--ggml-rpc-server-bin", default="ggml-rpc-server")
    parser.add_argument("--harness", default="scripts/two_node_split_lan.py")
    parser.add_argument("--harness-arg", action="append", default=[], help="extra argument for the harness (repeatable)")
    parser.add_argument("--mode", choices=["loopback", "lan"], default="loopback")
    parser.add_argument("--coordinator-url", default="", help="LAN: split coordinator base URL")
    parser.add_argument("--single-node-url", default="", help="LAN: single-node coordinator base URL for parity")
    parser.add_argument("--worker-addr", default="", help="LAN: remote ggml-rpc worker host:port")
    parser.add_argument("--worker-evidence-command", default="", help="LAN: command that prints the remote worker log")
    parser.add_argument("--output-dir", default="tmp/wan_netem_matrix")
    parser.add_argument("--manual-only", action="store_true")
    parser.add_argument("--keep-going", action="store_true", help="continue after a harness failure, recording it")
    args = parser.parse_args()

    delays = [int(d) for d in args.delays.split(",") if d.strip() != ""]
    losses = [float(x) for x in args.loss.split(",") if x.strip() != ""]
    if args.runs < 3:
        log(f"warning: --runs {args.runs} is below the documented 3+ minimum")
    if args.manual_only:
        print(manual_instructions(args.interface, delays, losses, args.tc))
        return 3
    if not args.model:
        parser.error("--model is required unless --manual-only is used")

    output_dir = Path(args.output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    if shutil.which(args.tc) is None:
        log(f"BLOCKED/MANUAL: '{args.tc}' not found")
        print(manual_instructions(args.interface, delays, losses, args.tc))
        return 3

    # Probe that we can actually attach a qdisc (fails without CAP_NET_ADMIN/root).
    ok, msg = tc_apply(args.interface, 0, 0.0, args.tc)
    if not ok:
        log(f"BLOCKED/MANUAL: cannot apply netem to {args.interface}: {msg}")
        print(manual_instructions(args.interface, delays, losses, args.tc))
        return 3
    tc_del(args.interface, args.tc)

    harness_path = Path(args.harness)
    if not harness_path.is_file():
        log(f"BLOCKED/MANUAL: harness not found: {harness_path}")
        return 3

    rows = []
    baseline = None
    try:
        for delay in delays:
            for loss in losses:
                profile = f"{delay}ms_{int(loss * 100)}pct"
                profile_dir = output_dir / profile
                profile_dir.mkdir(parents=True, exist_ok=True)
                ok, msg = tc_apply(args.interface, delay, loss, args.tc)
                if not ok:
                    log(f"FAILED applying {profile}: {msg}")
                    return 1
                log(f"=== profile {profile}: {tc_show(args.interface, args.tc)} ===")
                cmd = [
                    sys.executable, str(harness_path),
                    "--mode", args.mode,
                    "--model", args.model,
                    "--llama-server-bin", args.llama_server_bin,
                    "--ggml-rpc-server-bin", args.ggml_rpc_server_bin,
                    "--runs", str(args.runs),
                    "--require-parity",
                    "--require-compute-split",
                    "--output-dir", str(profile_dir),
                    *args.harness_arg,
                ]
                if args.mode == "lan":
                    cmd += [
                        "--coordinator-url", args.coordinator_url,
                        "--single-node-url", args.single_node_url,
                        "--worker-addr", args.worker_addr,
                    ]
                    if args.worker_evidence_command:
                        cmd += ["--worker-evidence-command", args.worker_evidence_command]
                result = run(cmd)
                (profile_dir / "harness.stdout.txt").write_text(result.stdout, encoding="utf-8")
                (profile_dir / "harness.stderr.txt").write_text(result.stderr, encoding="utf-8")
                summary_path = profile_dir / "summary.json"
                summary = json.loads(summary_path.read_text(encoding="utf-8")) if summary_path.is_file() else {}
                tc_del(args.interface, args.tc)

                if result.returncode != 0:
                    row = {
                        "profile": profile,
                        "delay_ms": delay,
                        "loss": loss,
                        "harness_exit": result.returncode,
                        "ok": False,
                        "error": result.stderr.strip()[-2000:] or result.stdout.strip()[-2000:],
                    }
                    rows.append(row)
                    log(f"profile {profile}: HARNESS FAILED (exit {result.returncode})")
                    if not args.keep_going:
                        return 1
                    continue

                single_runs = (summary.get("phases") or {}).get("single-node", {}).get("runs", [])
                split_runs = (summary.get("phases") or {}).get("split", {}).get("runs", [])

                def avg(values):
                    vals = [v for v in values if v is not None]
                    return sum(vals) / len(vals) if vals else None

                single_ttfts = [r.get("ttft_ms") for r in single_runs]
                split_ttfts = [r.get("ttft_ms") for r in split_runs]
                single_tps = [r.get("tokens_per_sec") for r in single_runs]
                split_tps = [r.get("tokens_per_sec") for r in split_runs]
                row = {
                    "profile": profile,
                    "delay_ms": delay,
                    "loss": loss,
                    "harness_exit": 0,
                    "ok": True,
                    "single_node_ttft_ms_avg": avg(single_ttfts),
                    "split_ttft_ms_avg": avg(split_ttfts),
                    "single_node_tok_s_avg": avg(single_tps),
                    "split_tok_s_avg": avg(split_tps),
                    "parity_all_match": (summary.get("parity") or {}).get("all_match"),
                    "compute_events": (summary.get("compute_evidence") or {}).get("compute_event_lines"),
                    "harness_summary": str(profile_dir / "summary.json"),
                }
                if baseline is None:
                    baseline = {"delay_ms": delay, "loss": loss, "row": row}
                row["split_benefit_tok_s"] = (
                    row["split_tok_s_avg"] - row["single_node_tok_s_avg"]
                    if row["split_tok_s_avg"] is not None and row["single_node_tok_s_avg"] is not None
                    else None
                )
                rows.append(row)
                log(
                    f"profile {profile}: single {row['single_node_tok_s_avg']} tok/s, "
                    f"split {row['split_tok_s_avg']} tok/s, "
                    f"benefit {row['split_benefit_tok_s']} tok/s, "
                    f"parity={row['parity_all_match']} compute_events={row['compute_events']}"
                )
    finally:
        # Always leave the interface without our netem qdisc.
        tc_del(args.interface, args.tc)

    matrix = {
        "interface": args.interface,
        "mode": args.mode,
        "runs_per_profile": args.runs,
        "delays_ms": delays,
        "loss": losses,
        "baseline_profile": None if baseline is None else {"delay_ms": baseline["row"]["delay_ms"], "loss": baseline["row"]["loss"]},
        "rows": rows,
        "note": (
            "loopback netem: latency/loss emulated on loopback, not a physical NIC; "
            "not a WAN measurement. LAN mode requires a real interface/veth pair or two hosts."
        ),
    }
    (output_dir / "matrix.json").write_text(json.dumps(matrix, indent=2), encoding="utf-8")
    log(f"wrote {output_dir / 'matrix.json'}")
    if not rows or not all(r.get("ok") for r in rows):
        log("WARNING: at least one profile did not complete; matrix.json records the failure")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())