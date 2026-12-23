"""Tests for the launcher memory preflight decision logic.

launch.sh is sourceable without running main (see the guard at the bottom), so
these exercise memory_preflight_calc directly instead of booting services.
"""

import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
LAUNCH = ROOT / "launch.sh"

KIB = 1024
MIB = 1024 * KIB
GIB = 1024 * MIB


def run_calc(model_bytes, avail_kb, cg_max_kb=0, hermes=0, force=0):
    """Run memory_preflight_calc with explicit inputs (no /proc, no pgrep)."""
    script = (
        f'source "{LAUNCH}" >/dev/null || exit 99\n'
        'memory_preflight_calc "/models/model.gguf" "$2" "$3" "$4" "$5" "$6"'
    )
    return subprocess.run(
        ["bash", "-c", script, "bash", str(LAUNCH), str(model_bytes), str(avail_kb), str(cg_max_kb), str(hermes), str(force)],
        capture_output=True,
        text=True,
        timeout=10,
    )


@pytest.mark.parametrize(
    "model_gb, avail_gb, cg_gb, hermes, force, should_pass",
    [
        # Comfortable fit.
        (4, 32, 0, 0, 0, True),
        # 12 GB model + 1 GB runtime vs 13 GB available: needs 13, has 12 after headroom.
        (12, 13, 0, 0, 0, False),
        # Boundary: 14 GB available leaves exactly 13 GB after headroom.
        (12, 14, 0, 0, 0, True),
        # Hermes adds 2 GB headroom, so the same box now refuses.
        (12, 14, 0, 1, 0, False),
        # Cgroup cap is a hard ceiling even when host RAM is plentiful.
        (16, 64, 16, 0, 0, False),
        (12, 64, 16, 0, 0, True),
        # Escape hatch.
        (12, 13, 0, 0, 1, True),
    ],
)
def test_memory_preflight_boundaries(model_gb, avail_gb, cg_gb, hermes, force, should_pass):
    proc = run_calc(
        model_gb * GIB,
        avail_gb * MIB,
        cg_gb * MIB if cg_gb else 0,
        hermes,
        force,
    )
    assert (proc.returncode == 0) is should_pass, proc.stderr


def test_failure_message_explains_and_offers_override():
    proc = run_calc(12 * GIB, 13 * MIB)
    assert proc.returncode == 1
    assert "Not enough memory" in proc.stderr
    assert "model.gguf" in proc.stderr
    assert "GHOSTLINK_FORCE_LARGE_MODEL=1" in proc.stderr


def test_source_does_not_run_main():
    proc = subprocess.run(
        ["bash", "-c", f'source "{LAUNCH}" >/dev/null && echo sourced'],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert proc.returncode == 0
    assert proc.stdout.strip() == "sourced"