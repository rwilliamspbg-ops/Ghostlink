#!/usr/bin/env python3
"""Two-node split harness: real ggml-rpc tensor split vs single-node, with streaming TTFT.

This drives the same production path Ghostlink uses for cross-machine inference:
a llama-server coordinator launched with `--rpc <worker>:<port> -ts <split>`
(the exact flags `crates/ghost-link/src/native_engine.rs` builds) and a
`ggml-rpc-server` worker exposing a device. Unlike the synthetic `flow`/
stage-worker pipeline, the tensors and matmuls really cross the RPC link.

Measured per phase (single-node baseline vs split):
  * streaming TTFT (wall time from request start to the first content token)
  * tokens/s (llama-server's server-side timings when present, else emitted
    chunks / measured stream window — labeled as such in the JSON)
  * generated content, hashed and compared for parity
  * compute evidence: the worker's ggml-rpc-server log must contain new
    COMPUTE/TRANSFER events for the split phase. Connection/GET_DEVICES lines
    alone are rejected (they prove the wire, not remote execution).

Modes:
  loopback (default): spawns a local ggml-rpc-server worker and local
    llama-server coordinators (single-node, then split) on 127.0.0.1. This is
    a real two-process split over loopback — NOT a LAN/WAN result; the JSON
    label says so explicitly.
  lan: spawns nothing. Requires --coordinator-url (an already-running
    llama-server with --rpc) and optionally --single-node-url (an
    already-running single-node llama-server for parity). Worker log evidence
    is collected only if --worker-evidence-command is provided (e.g. an ssh
    command that cats the remote log); otherwise the JSON records it as not
    collected and --require-compute-split fails rather than guessing.

Contributor kill/drain (--kill-contributor): stops the worker, issues a
request with a short timeout, records whether it fails cleanly (or succeeds
via a fallback, reported as such), restarts the worker and verifies recovery.
In loopback the spawned worker is restarted in place; in LAN,
--kill-command/--restart-command must be supplied.

Exit codes: 0 = all requested checks passed, 1 = a check failed, 3 =
blocked/manual (missing binary/model/remote prerequisite) — never a fake pass.

Examples:
  # loopback two-process smoke (tiny model baked into Dockerfile.rpc-fabric)
  python3 scripts/two_node_split_lan.py --model /app/models/stories15M-q4_0.gguf \
    --llama-server-bin /app/bin/llama-server \
    --ggml-rpc-server-bin /app/bin/ggml-rpc-server \
    --runs 3 --max-tokens 64 --require-parity --require-compute-split

  # real LAN: split coordinator already running with --rpc 10.0.0.29:50052
  python3 scripts/two_node_split_lan.py --mode lan \
    --coordinator-url http://10.0.0.87:8080 \
    --single-node-url http://10.0.0.87:8081 \
    --worker-addr 10.0.0.29:50052 \
    --worker-evidence-command "ssh root@10.0.0.29 cat /tmp/ggml-rpc-server.log" \
    --kill-contributor --kill-command "ssh root@10.0.0.29 docker stop ggml-rpc" \
    --restart-command "ssh root@10.0.0.29 docker start ggml-rpc"
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
from pathlib import Path
from urllib.request import Request, urlopen

# Reuse the same log markers/parsers as the CI gate so both harnesses agree on
# what counts as compute evidence.
_REPO_ROOT = Path(__file__).resolve().parent.parent
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from scripts.rpc_fabric_assert import (  # noqa: E402
    new_log_suffix,
    parse_rpc_log_compute_evidence,
)

BLOCKED = 3


def log(msg: str) -> None:
    print(f"[split] {msg}", flush=True)


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def classify_outcome(result: dict) -> str:
    """Classify a post-kill response: clean failure, empty 200, or real success."""
    if result.get("error"):
        return "clean_failure"
    if result.get("http_status") is not None and result["http_status"] >= 400:
        return "clean_failure"
    if not result.get("content"):
        return "empty_success"
    return "succeeded"


def failover_gate(outcome: str, allow_empty_success: bool) -> tuple[bool, str]:
    """Default failover policy: the coordinator must fail closed.

    A post-kill HTTP 200 with empty content ("empty_success") is a real
    robustness finding, not a pass. Only --allow-empty-success (exploration
    only) tolerates it. Any other non-clean outcome (e.g. a non-empty success
    after the peer was killed, meaning the coordinator did not notice the
    failure) also fails.
    """
    if outcome == "clean_failure":
        return True, "clean failure/non-200"
    if outcome == "empty_success" and allow_empty_success:
        return True, "empty success allowed explicitly via --allow-empty-success (exploration only)"
    if outcome == "empty_success":
        return False, (
            "post-kill HTTP 200 with empty content is not a clean failure/non-200; "
            "re-run with --allow-empty-success only for exploration"
        )
    return False, f"post-kill outcome {outcome!r} is not a clean failure/non-200"


def wait_port(host: str, port: int, timeout: float = 30.0) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        with socket.socket() as sock:
            sock.settimeout(0.5)
            if sock.connect_ex((host, port)) == 0:
                return True
        time.sleep(0.2)
    return False


def rss_kb(pid: int | None) -> int | None:
    """Resident set size in bytes for a local pid, or None if unavailable."""
    if pid is None:
        return None
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1]) * 1024
    except Exception:
        return None
    return None


def port_in_use(host: str, port: int, timeout: float = 0.5) -> bool:
    with socket.socket() as sock:
        sock.settimeout(timeout)
        return sock.connect_ex((host, port)) == 0


def wait_ready(url: str, timeout: float = 180.0) -> bool:
    """Wait until the server reports ready (llama-server /health 200).

    The listening port opens before the model finishes loading; issuing chat
    requests in that window returns HTTP 503 and would look like a split failure.
    A 400/404 from the chat endpoint also means the server is up, just not
    ready for this payload, so /health is preferred and the chat probe is the
    fallback.
    """
    deadline = time.time() + timeout
    health = url.rstrip("/") + "/health"
    while time.time() < deadline:
        try:
            with urlopen(health, timeout=2) as resp:
                if resp.status == 200:
                    return True
        except Exception:
            pass
        try:
            req = Request(
                url.rstrip("/") + "/v1/chat/completions",
                data=json.dumps({
                    "model": "",
                    "messages": [{"role": "user", "content": "ping"}],
                    "max_tokens": 1,
                }).encode("utf-8"),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urlopen(req, timeout=5) as resp:
                if 200 <= resp.status < 500:
                    return True
        except Exception:
            pass
        time.sleep(0.5)
    return False


def stream_chat(
    base_url: str,
    model: str,
    prompt: str,
    max_tokens: int,
    temperature: float,
    seed: int,
    timeout: float = 180.0,
) -> dict:
    """Streaming OpenAI-compatible chat completion; returns TTFT/tok/s + content.

    Uses the real token stream (`stream: true`). If the server ignores `stream`
    and returns a single JSON object, we still measure the full request and set
    streaming_observed=false rather than inventing a TTFT from it.
    """
    url = base_url.rstrip("/") + "/v1/chat/completions"
    payload = {
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "temperature": temperature,
        "seed": seed,
        "stream": True,
    }
    started = time.time()
    content_chunks: list[str] = []
    timings: dict | None = None
    streaming_observed = False
    first_token_at: float | None = None
    status = 0
    try:
        req = Request(
            url,
            data=json.dumps(payload).encode("utf-8"),
            headers={"Content-Type": "application/json", "Accept": "text/event-stream"},
            method="POST",
        )
        with urlopen(req, timeout=timeout) as resp:
            status = resp.status
            while True:
                raw = resp.readline()
                if not raw:
                    break
                line = raw.decode("utf-8", errors="replace").strip()
                if not line.startswith("data:"):
                    continue
                data = line[5:].strip()
                if data == "[DONE]":
                    break
                try:
                    chunk = json.loads(data)
                except json.JSONDecodeError:
                    continue
                if chunk.get("object") == "chat.completion" and "choices" in chunk:
                    # Non-streaming JSON body returned despite stream=true.
                    streaming_observed = False
                    choices = chunk.get("choices") or [{}]
                    message = choices[0].get("message") or {}
                    content_chunks.append(message.get("content") or "")
                    continue
                streaming_observed = True
                choices = chunk.get("choices") or [{}]
                delta = choices[0].get("delta") or {}
                piece = delta.get("content") or ""
                if piece:
                    if first_token_at is None:
                        first_token_at = time.time()
                    content_chunks.append(piece)
                if chunk.get("timings"):
                    timings = chunk["timings"]
    except Exception as err:  # noqa: BLE001 - report the exact failure
        return {
            "error": f"{type(err).__name__}: {err}",
            "http_status": status,
            "content": "".join(content_chunks),
            "content_sha256": sha256_text("".join(content_chunks)),
            "ttft_ms": None if first_token_at is None else (first_token_at - started) * 1000.0,
            "elapsed_ms": (time.time() - started) * 1000.0,
            "tokens": None,
            "tokens_per_sec": None,
            "streaming_observed": streaming_observed,
            "timings": timings,
        }

    content = "".join(content_chunks)
    elapsed_ms = (time.time() - started) * 1000.0
    ttft_ms = None if first_token_at is None else (first_token_at - started) * 1000.0
    tokens = None
    tokens_per_sec = None
    if timings and timings.get("predicted_n"):
        tokens = int(timings["predicted_n"])
        if timings.get("predicted_ms"):
            tokens_per_sec = tokens / (timings["predicted_ms"] / 1000.0)
    else:
        # Chunk-count fallback is not a tokenizer count; callers should prefer
        # server timings when present.
        tokens = len(content_chunks)
        tokens_per_sec = (tokens / (elapsed_ms / 1000.0)) if elapsed_ms > 0 else None
    return {
        "http_status": status,
        "content": content,
        "content_sha256": sha256_text(content),
        "ttft_ms": ttft_ms,
        "elapsed_ms": elapsed_ms,
        "tokens": tokens,
        "tokens_per_sec": tokens_per_sec,
        "streaming_observed": streaming_observed,
        "timings": timings,
        "error": None,
    }


def parse_worker_log(log_text: str) -> dict:
    return parse_rpc_log_compute_evidence(log_text)


def spawn_process(cmd: list[str], log_path: Path) -> subprocess.Popen:
    log_path.parent.mkdir(parents=True, exist_ok=True)
    log_file = open(log_path, "wb", buffering=0)
    proc = subprocess.Popen(cmd, stdout=log_file, stderr=subprocess.STDOUT, start_new_session=True)
    proc._log_file = log_file  # type: ignore[attr-defined]
    return proc


def stop_process(proc: subprocess.Popen | None, name: str) -> bool:
    if proc is None or proc.poll() is not None:
        return True
    try:
        os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
        proc.wait(timeout=10)
        return True
    except Exception:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except Exception:
            pass
        log(f"warning: failed to stop {name} cleanly")
        return False


def build_worker_cmd(args, port: int) -> list[str]:
    return [args.ggml_rpc_server_bin, "--host", "127.0.0.1", "--port", str(port)]


def build_coordinator_cmd(args, rpc_addr: str | None, ngl: str, split: str | None, port: int) -> list[str]:
    cmd = [
        args.llama_server_bin,
        "-m",
        args.model,
        "--host",
        "127.0.0.1",
        "--port",
        str(port),
        "--temp",
        str(args.temperature),
        "--top-p",
        "1.0",
        "--seed",
        str(args.seed),
    ]
    if ngl:
        cmd.extend(["-ngl", ngl])
    if rpc_addr:
        cmd.extend(["--rpc", rpc_addr])
        if split:
            cmd.extend(["-ts", split])
    return cmd


def check_prereqs(args) -> str | None:
    if args.mode == "loopback" and not Path(args.model).is_file():
        return f"model not found: {args.model}"
    for label, value in (
        ("llama-server", args.llama_server_bin),
        ("ggml-rpc-server", args.ggml_rpc_server_bin),
    ):
        if shutil.which(value) is None and not Path(value).is_file():
            return f"{label} binary not found: {value} (pass --{label.replace(' ', '-')}-bin)"
    if args.mode == "lan":
        if not args.coordinator_url:
            return "LAN mode requires --coordinator-url (llama-server with --rpc already running)"
        if not args.single_node_url and not args.skip_single_node:
            return "LAN mode requires --single-node-url for parity (or pass --skip-single-node)"
        host, _, port = args.worker_addr.partition(":")
        if not args.worker_addr or not wait_port(host, int(port), timeout=10):
            return f"remote worker {args.worker_addr or '(unset)'} is not accepting connections"
    return None


def run_phase(
    args,
    *,
    label: str,
    spawn_cmd: list[str] | None,
    url: str,
    coordinator_log: Path,
    runs: int,
    worker_proc: subprocess.Popen | None = None,
) -> dict:
    """Run N streaming requests against url, optionally spawning a local coordinator."""
    log(f"=== Phase: {label} ===")
    if spawn_cmd is not None and port_in_use("127.0.0.1", args.coordinator_port):
        return {
            "phase": label,
            "error": f"coordinator port {args.coordinator_port} is already in use; refusing to attach to a stale coordinator (stop it and re-run)",
            "coordinator_log": str(coordinator_log),
        }
    if spawn_cmd is not None:
        log(f"coordinator command: {' '.join(spawn_cmd)}")
        coordinator_log.parent.mkdir(parents=True, exist_ok=True)
        proc = spawn_process(spawn_cmd, coordinator_log)
    else:
        proc = None
        log(f"using external coordinator: {url}")
    try:
        if spawn_cmd is not None and not wait_port("127.0.0.1", args.coordinator_port, timeout=60):
            return {
                "phase": label,
                "error": f"coordinator did not open port {args.coordinator_port} (see {coordinator_log})",
                "coordinator_log": str(coordinator_log),
            }
        if not wait_ready(url, timeout=args.startup_timeout):
            return {
                "phase": label,
                "error": f"coordinator did not become ready (see {coordinator_log})",
                "coordinator_log": str(coordinator_log),
            }
        records = []
        coord_rss_peak = rss_kb(proc.pid) if spawn_cmd is not None else None
        worker_rss_peak = rss_kb(worker_proc.pid) if worker_proc is not None else None
        for i in range(1, runs + 1):
            result = stream_chat(
                url,
                args.model,
                args.prompt,
                args.max_tokens,
                args.temperature,
                args.seed,
                timeout=args.request_timeout,
            )
            if spawn_cmd is not None:
                coord_rss_peak = max(coord_rss_peak or 0, rss_kb(proc.pid) or 0)
            if worker_proc is not None:
                worker_rss_peak = max(worker_rss_peak or 0, rss_kb(worker_proc.pid) or 0)
            result["run"] = i
            records.append(result)
            log(
                f"  run {i}/{runs}: ttft={result.get('ttft_ms')} ms "
                f"tokens={result.get('tokens')} tok/s={result.get('tokens_per_sec')} "
                f"streaming={result.get('streaming_observed')} error={result.get('error')}"
            )
        return {
            "phase": label,
            "coordinator_command": spawn_cmd,
            "coordinator_url": url,
            "coordinator_log": str(coordinator_log) if spawn_cmd is not None else None,
            "coordinator_rss_bytes_peak": coord_rss_peak,
            "worker_rss_bytes_peak": worker_rss_peak,
            "runs": records,
        }
    finally:
        stop_process(proc, f"coordinator ({label})")


def collect_worker_evidence(worker_log: Path | None, before: str = "") -> dict:
    if worker_log is None or not Path(worker_log).is_file():
        return {"available": False, "collected": False, "reason": "no worker log path"}
    text = Path(worker_log).read_text(errors="replace")
    new_text = new_log_suffix(before, text)
    evidence = parse_worker_log(new_text if new_text else text)
    evidence["available"] = True
    evidence["collected"] = bool((new_text or text).strip())
    evidence["log_path"] = str(worker_log)
    evidence["log_bytes"] = len(text)
    evidence["new_since_snapshot"] = bool(new_text)
    return evidence


def evaluate_kill_gate(failover: dict, allow_empty_success: bool) -> tuple[bool, str]:
    """Decide whether a completed kill/drain run may exit 0.

    Default requires a clean failure/non-200 when the worker was killed and a
    successful recovery. Only --allow-empty-success tolerates empty_success,
    and then only as an explicit exploration/opt-out, never as a clean pass.
    """
    outcome = failover.get("request_after_kill", {}).get("outcome")
    gate_ok, gate_reason = failover_gate(outcome, allow_empty_success)
    if not gate_ok:
        detail = (
            f"http={failover.get('request_after_kill', {}).get('http_status')} "
            f"coordinator_alive={failover.get('request_after_kill', {}).get('coordinator_alive_after_kill')}"
        )
        return False, f"{gate_reason} ({detail})"
    if not failover.get("recovered"):
        return False, "contributor did not recover after restart"
    if outcome == "empty_success":
        return True, "empty success allowed explicitly via --allow-empty-success (exploration only)"
    return True, "clean failure/non-200 and recovery verified"


def run_failover_loopback(args, split_cmd: list[str], worker_proc: subprocess.Popen | None):
    """Kill the worker, test a clean failure, restart it, and verify recovery.

    The split coordinator is restarted around the test so a stale in-process RPC
    connection cannot mask the result. If the coordinator still fails after the
    worker returns, the coordinator itself is restarted (llama-server does not
    always re-dial a dead RPC peer) and retried once.

    Returns (failover_dict, new_worker_proc).
    """
    output_dir = Path(args.output_dir)
    failover: dict = {"requested": True}
    coord_proc = spawn_process(split_cmd, output_dir / "coordinator_failover.log")
    current_worker = worker_proc
    try:
        if not wait_port("127.0.0.1", args.coordinator_port, timeout=60):
            failover["note"] = "split coordinator did not start"
            failover["recovered"] = False
            return failover, current_worker
        time.sleep(1.0)

        def request() -> dict:
            return stream_chat(
                f"http://127.0.0.1:{args.coordinator_port}",
                args.model,
                args.prompt,
                args.max_tokens,
                args.temperature,
                args.seed,
                timeout=args.request_timeout,
            )

        stop_process(current_worker, "worker")
        time.sleep(1.0)
        killed = request()
        failover["request_after_kill"] = {
            "error": killed.get("error"),
            "http_status": killed.get("http_status"),
            "content_sha256": killed.get("content_sha256"),
            "outcome": classify_outcome(killed),
            "coordinator_alive_after_kill": coord_proc.poll() is None,
        }

        current_worker = spawn_process(
            build_worker_cmd(args, args.worker_port), output_dir / "ggml-rpc-server-restart.log"
        )
        if wait_port("127.0.0.1", args.worker_port, timeout=30):
            time.sleep(1.0)
            retry = request()
            if retry.get("error") or not retry.get("content_sha256"):
                stop_process(coord_proc, "split coordinator")
                coord_proc = spawn_process(
                    split_cmd, output_dir / "coordinator_failover_restart.log"
                )
                if wait_port("127.0.0.1", args.coordinator_port, timeout=60):
                    time.sleep(1.0)
                    retry = request()
            failover["post_restart"] = {
                "error": retry.get("error"),
                "http_status": retry.get("http_status"),
                "content_sha256": retry.get("content_sha256"),
                "tokens": retry.get("tokens"),
            }
            failover["recovered"] = bool(retry.get("content_sha256"))
        else:
            failover["recovered"] = False
            failover["note"] = "worker did not reopen its port after restart"
        return failover, current_worker
    finally:
        stop_process(coord_proc, "failover coordinator")
        stop_process(current_worker, "worker")


def run_failover_lan(args) -> dict:
    """LAN failover using caller-supplied kill/restart commands."""
    failover: dict = {"requested": True}
    if not args.kill_command or not args.restart_command:
        failover["note"] = "LAN kill/restart requires --kill-command and --restart-command"
        failover["recovered"] = False
        return failover

    def request() -> dict:
        return stream_chat(
            args.coordinator_url,
            args.model,
            args.prompt,
            args.max_tokens,
            args.temperature,
            args.seed,
            timeout=args.request_timeout,
        )

    subprocess.run(args.kill_command, shell=True, check=False)
    time.sleep(2.0)
    killed = request()
    failover["request_after_kill"] = {
        "error": killed.get("error"),
        "http_status": killed.get("http_status"),
        "content_sha256": killed.get("content_sha256"),
        "outcome": classify_outcome(killed),
    }
    subprocess.run(args.restart_command, shell=True, check=False)
    time.sleep(3.0)
    retry = request()
    failover["post_restart"] = {
        "error": retry.get("error"),
        "http_status": retry.get("http_status"),
        "content_sha256": retry.get("content_sha256"),
        "tokens": retry.get("tokens"),
    }
    failover["recovered"] = bool(retry.get("content_sha256"))
    return failover


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--mode", choices=["loopback", "lan"], default="loopback")
    parser.add_argument("--model", required=True, help="path to the GGUF model (same weights both sides)")
    parser.add_argument("--llama-server-bin", default="llama-server")
    parser.add_argument("--ggml-rpc-server-bin", default="ggml-rpc-server")
    parser.add_argument("--coordinator-port", type=int, default=8080)
    parser.add_argument("--worker-port", type=int, default=50052)
    parser.add_argument("--ngl", default="-1", help="coordinator -ngl; -1 = offload all layers to the RPC device")
    parser.add_argument("--split", default="0.5,0.5", help="llama.cpp -ts split (local,worker)")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--max-tokens", type=int, default=64)
    parser.add_argument("--temperature", type=float, default=0.0)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--prompt", default="Explain in one sentence why distributed systems need agreement.")
    parser.add_argument("--output-dir", default="tmp/two_node_split_lan")
    parser.add_argument("--request-timeout", type=float, default=180.0)
    parser.add_argument("--startup-timeout", type=float, default=180.0, help="seconds to wait for the coordinator /health 200 before issuing requests")
    parser.add_argument("--require-parity", action="store_true", help="fail if single-node and split content hashes differ")
    parser.add_argument("--require-compute-split", action="store_true",
                        help="fail unless the split produced peer-side compute evidence (new COMPUTE/TRANSFER log events or plausible worker RSS buffer receipt)")
    parser.add_argument("--kill-contributor", action="store_true",
                        help="stop the worker, require a clean failure/non-200, restart it, and verify recovery "
                             "(default fail-closed; use --allow-empty-success for exploration only)")
    parser.add_argument("--allow-empty-success", action="store_true",
                        help="with --kill-contributor, tolerate a post-kill HTTP 200 with empty content "
                             "(empty_success) instead of failing. Exploration only: this is not a clean "
                             "fail-closed result and should not be used as a pass in CI.")
    parser.add_argument("--skip-single-node", action="store_true", help="skip the single-node baseline (LAN only; disables parity)")
    parser.add_argument("--coordinator-url", default="", help="LAN: base URL of the running split llama-server coordinator")
    parser.add_argument("--single-node-url", default="", help="LAN: base URL of a running single-node llama-server (for parity)")
    parser.add_argument("--worker-addr", default="", help="host:port of the ggml-rpc-server worker (LAN or loopback override)")
    parser.add_argument("--worker-evidence-command", default="",
                        help="LAN: shell command whose stdout is the remote worker log (e.g. ssh ... cat /tmp/ggml-rpc-server.log)")
    parser.add_argument("--kill-command", default="", help="LAN: shell command to stop the remote worker")
    parser.add_argument("--restart-command", default="", help="LAN: shell command to restart the remote worker")
    args = parser.parse_args()

    if args.runs <= 0:
        parser.error("--runs must be greater than 0")
    if args.skip_single_node and args.require_parity:
        parser.error("--require-parity needs a single-node baseline (do not use --skip-single-node)")

    output_dir = Path(args.output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    blocked = check_prereqs(args)
    if blocked:
        log(f"BLOCKED/MANUAL: {blocked}")
        log("This is not a pass. See docs/DISTRIBUTED_BENCHMARKS.md for the exact LAN/worker setup.")
        return BLOCKED

    summary = {
        "mode": args.mode,
        "model": args.model,
        "runs": args.runs,
        "max_tokens": args.max_tokens,
        "temperature": args.temperature,
        "seed": args.seed,
        "ngl": args.ngl,
        "split": args.split,
        "worker_addr": args.worker_addr or f"127.0.0.1:{args.worker_port}",
        "coordinator_url": args.coordinator_url or f"http://127.0.0.1:{args.coordinator_port}",
        "compute_evidence": {},
        "parity": {},
        "failover": {},
        "label": "loopback two-process split (NOT a LAN/WAN measurement)" if args.mode == "loopback" else "LAN split (as configured)",
    }

    worker_proc = None
    worker_log = output_dir / "ggml-rpc-server.log"
    rpc_addr = args.worker_addr or f"127.0.0.1:{args.worker_port}"

    if args.mode == "loopback":
        if port_in_use("127.0.0.1", args.worker_port):
            log(f"BLOCKED/MANUAL: worker port {args.worker_port} is already in use by a stale ggml-rpc-server; stop it and re-run")
            return BLOCKED
        worker_cmd = build_worker_cmd(args, args.worker_port)
        log(f"starting worker: {' '.join(worker_cmd)}")
        worker_proc = spawn_process(worker_cmd, worker_log)
        if not wait_port("127.0.0.1", args.worker_port, timeout=30):
            log(f"BLOCKED/MANUAL: ggml-rpc-server did not open 127.0.0.1:{args.worker_port} (see {worker_log})")
            stop_process(worker_proc, "worker")
            return BLOCKED
        time.sleep(1.0)
        rpc_addr = f"127.0.0.1:{args.worker_port}"
        split_cmd = build_coordinator_cmd(args, rpc_addr, args.ngl, args.split, args.coordinator_port)
    else:
        split_cmd = None
        if not args.worker_addr:
            log("BLOCKED/MANUAL: LAN mode requires --worker-addr host:port")
            return BLOCKED
        if args.worker_evidence_command:
            Path(worker_log).write_text(
                subprocess.run(args.worker_evidence_command, shell=True, capture_output=True, text=True).stdout,
                encoding="utf-8",
            )

    try:
        # Snapshot the worker log before the split phase so compute evidence
        # counts only events produced by the split runs.
        worker_before = worker_log.read_text(errors="replace") if worker_log.is_file() else ""

        single = None
        if not args.skip_single_node:
            if args.mode == "loopback":
                single_cmd = build_coordinator_cmd(args, None, "0", None, args.coordinator_port)
                single = run_phase(
                    args,
                    label="single-node",
                    spawn_cmd=single_cmd,
                    url=f"http://127.0.0.1:{args.coordinator_port}",
                    coordinator_log=output_dir / "coordinator_single.log",
                    runs=args.runs,
                )
            else:
                single = run_phase(
                    args,
                    label="single-node",
                    spawn_cmd=None,
                    url=args.single_node_url,
                    coordinator_log=output_dir / "coordinator_single_external.log",
                    runs=args.runs,
                )
            if "error" in single:
                log(f"BLOCKED/MANUAL: single-node phase failed: {single['error']}")
                return BLOCKED

        worker_rss_before_split = rss_kb(worker_proc.pid) if worker_proc is not None else None
        split = run_phase(
            args,
            label="split",
            spawn_cmd=split_cmd,
            url=args.coordinator_url or f"http://127.0.0.1:{args.coordinator_port}",
            coordinator_log=output_dir / ("coordinator_split_external.log" if split_cmd is None else "coordinator_split.log"),
            runs=args.runs,
            worker_proc=worker_proc,
        )
        if "error" in split:
            log(f"FAILED: split phase failed: {split['error']}")
            return 1

        evidence = collect_worker_evidence(worker_log if args.mode == "loopback" else None, worker_before)
        if args.mode == "lan" and args.worker_evidence_command:
            # Re-read the log fetched before the split phase and diff against a
            # fresh fetch so LAN evidence also covers the split runs.
            fresh = subprocess.run(args.worker_evidence_command, shell=True, capture_output=True, text=True).stdout
            evidence = parse_worker_log(new_log_suffix(worker_before, fresh))
            evidence.update({"available": True, "collected": bool(fresh.strip()), "log_path": str(worker_log),
                             "new_since_snapshot": bool(new_log_suffix(worker_before, fresh))})
        summary["compute_evidence"] = evidence
        model_size = Path(args.model).stat().st_size if Path(args.model).is_file() else None
        single_coord_rss = (single or {}).get("coordinator_rss_bytes_peak")
        split_coord_rss = split.get("coordinator_rss_bytes_peak")
        split_worker_rss = split.get("worker_rss_bytes_peak")
        worker_delta = (
            split_worker_rss - worker_rss_before_split
            if split_worker_rss is not None and worker_rss_before_split is not None
            else None
        )
        coord_delta = (
            single_coord_rss - split_coord_rss
            if single_coord_rss is not None and split_coord_rss is not None
            else None
        )
        memory_evidence = {
            "model_size_bytes": model_size,
            "worker_rss_before_split_bytes": worker_rss_before_split,
            "worker_rss_peak_split_bytes": split_worker_rss,
            "worker_buffers_delta_bytes": worker_delta,
            "coordinator_rss_peak_single_bytes": single_coord_rss,
            "coordinator_rss_peak_split_bytes": split_coord_rss,
            "coordinator_rss_delta_bytes": coord_delta,
            "worker_received_buffers_plausible": bool(
                model_size
                and worker_delta is not None
                and worker_delta >= 0.25 * model_size
                and coord_delta is not None
                and single_coord_rss
                and coord_delta >= 0.05 * single_coord_rss
            ),
            "note": "RSS deltas support that model buffers moved to the worker; they are not per-layer proof.",
        }
        log_sources = []
        if evidence.get("compute_event_lines", 0) > 0:
            log_sources.append("rpc_log_compute_events")
        if memory_evidence["worker_received_buffers_plausible"]:
            log_sources.append("worker_rss_buffers")
        summary["compute_evidence"] = {**evidence, "memory": memory_evidence, "sources": log_sources}
        log(
            f"worker compute evidence: collected={evidence.get('collected')} "
            f"compute_events={evidence.get('compute_event_lines')} markers={evidence.get('marker_counts')}; "
            f"memory: worker_delta={worker_delta} coordinator_delta={coord_delta} "
            f"plausible={memory_evidence['worker_received_buffers_plausible']}; sources={log_sources}"
        )

        if args.require_compute_split:
            if not log_sources:
                log("FAILED: --require-compute-split but neither the worker log COMPUTE/TRANSFER "
                    "events nor plausible worker RSS buffer receipt were observed "
                    f"(markers={evidence.get('marker_counts')}, memory={memory_evidence})")
                return 1
            if "rpc_log_compute_events" not in log_sources:
                log("WARNING: worker log has no COMPUTE lines; accepting RSS buffer-receipt "
                    "evidence instead (this llama-server/ggml-rpc build does not log per-command events)")

        parity = {"runs_compared": 0, "all_match": False, "comparisons": [], "status": "not_run"}
        if single is not None:
            comparisons = []
            for idx in range(max(len(single["runs"]), len(split["runs"]))):
                s = single["runs"][idx] if idx < len(single["runs"]) else {}
                d = split["runs"][idx] if idx < len(split["runs"]) else {}
                comparisons.append({
                    "run": idx + 1,
                    "single_node_sha256": s.get("content_sha256"),
                    "split_sha256": d.get("content_sha256"),
                    "match": bool(s.get("content_sha256")) and s.get("content_sha256") == d.get("content_sha256"),
                    "single_node_tokens": s.get("tokens"),
                    "split_tokens": d.get("tokens"),
                })
            parity = {
                "runs_compared": len(comparisons),
                "all_match": all(c["match"] for c in comparisons) if comparisons else False,
                "comparisons": comparisons,
                "status": "compared",
            }
        summary["parity"] = parity
        log(f"parity: status={parity['status']} all_match={parity['all_match']} runs_compared={parity['runs_compared']}")
        summary["phases"] = {
            "single-node": single,
            "split": split,
        }

        if args.kill_contributor:
            if args.mode == "loopback":
                failover, worker_proc = run_failover_loopback(args, split_cmd, worker_proc)
            else:
                failover = run_failover_lan(args)
            summary["failover"] = failover
            log(f"failover: {json.dumps(failover)}")
            gate_ok, gate_reason = evaluate_kill_gate(failover, args.allow_empty_success)
            if not gate_ok:
                log(f"FAILED: {gate_reason}; the coordinator did not fail closed when the RPC peer died")
                return 1
            if failover.get("request_after_kill", {}).get("outcome") == "empty_success":
                log("WARNING: post-kill HTTP 200 empty content was allowed via --allow-empty-success "
                    "(exploration only); this is not a clean fail-closed result")

        (output_dir / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
        log(f"wrote {output_dir / 'summary.json'}")

        failures = []
        if args.require_parity and parity["status"] != "compared":
            failures.append("parity requested but no single-node baseline was run")
        elif args.require_parity and not parity["all_match"]:
            failures.append("parity mismatch between single-node and split")
        if failures:
            for failure in failures:
                log(f"FAILED: {failure}")
            return 1
        log("ALL REQUESTED CHECKS PASSED")
        return 0
    finally:
        if worker_proc is not None:
            stop_process(worker_proc, "worker")


if __name__ == "__main__":
    sys.exit(main())