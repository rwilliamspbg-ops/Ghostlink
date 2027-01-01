import importlib.util
import pathlib
import subprocess
import sys
import unittest

repo_root = pathlib.Path(__file__).resolve().parent.parent
script = repo_root / "scripts" / "two_node_split_lan.py"
spec = importlib.util.spec_from_file_location("two_node_split_lan", script)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


def failover(outcome, recovered=True, http_status=200, alive=True):
    return {
        "request_after_kill": {
            "outcome": outcome,
            "http_status": http_status,
            "coordinator_alive_after_kill": alive,
        },
        "recovered": recovered,
    }


class TestKillGateDefaults(unittest.TestCase):
    def test_clean_failure_and_recovery_passes(self):
        ok, reason = module.evaluate_kill_gate(failover("clean_failure", http_status=500), False)
        self.assertTrue(ok, reason)
        self.assertIn("clean failure", reason)

    def test_empty_success_fails_by_default(self):
        ok, reason = module.evaluate_kill_gate(failover("empty_success", http_status=200), False)
        self.assertFalse(ok)
        self.assertIn("not a clean failure", reason)

    def test_empty_success_passes_only_with_allow_flag(self):
        ok, reason = module.evaluate_kill_gate(failover("empty_success", http_status=200), True)
        self.assertTrue(ok, reason)
        self.assertIn("exploration only", reason)

    def test_nonempty_success_after_kill_is_not_clean(self):
        # A 200 with content after the peer was killed means the coordinator did
        # not fail closed; it must not pass the default kill gate.
        ok, reason = module.evaluate_kill_gate(failover("succeeded", http_status=200), False)
        self.assertFalse(ok)
        self.assertIn("not a clean failure", reason)

    def test_clean_failure_without_recovery_fails(self):
        ok, reason = module.evaluate_kill_gate(failover("clean_failure", recovered=False), False)
        self.assertFalse(ok)
        self.assertIn("did not recover", reason)

    def test_cli_exposes_allow_empty_success_and_drops_old_flag(self):
        proc = subprocess.run(
            [sys.executable, str(script), "--help"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("--allow-empty-success", proc.stdout)
        self.assertNotIn("--require-kill-clean", proc.stdout)


if __name__ == "__main__":
    unittest.main()
