import json
import pathlib
import sys
import unittest

repo_root = pathlib.Path(__file__).resolve().parent.parent
if str(repo_root) not in sys.path:
    sys.path.insert(0, str(repo_root))

from scripts.rpc_fabric_assert import (  # noqa: E402
    check_compute_split_evidence,
    check_log_evidence_for_mode,
    check_real_inference_api_chat,
    new_log_suffix,
    parse_ghostlink_launch_evidence,
    parse_rpc_log_compute_evidence,
    preflight_compute_split,
    topology_compute_split,
)
from scripts.rpc_fabric_benchmark import compare_parity  # noqa: E402

TESTDATA = repo_root / "scripts" / "testdata"


def read(name):
    return (TESTDATA / name).read_text()


class TestLaunchEvidenceParsing(unittest.TestCase):
    def test_split_launch_extracts_ngl_rpc_and_ts(self):
        ev = parse_ghostlink_launch_evidence(read("coordinator_split_launch.log"))
        self.assertEqual(ev["ngl"], -1)
        self.assertEqual(ev["rpc_servers"], "172.31.0.11:50052")
        self.assertEqual(ev["tensor_split"], "0.5000,0.5000")

    def test_ngl0_launch_is_detected_as_no_offload(self):
        ev = parse_ghostlink_launch_evidence(read("coordinator_ngl0_launch.log"))
        self.assertEqual(ev["ngl"], 0)


class TestRpcLogComputeEvidence(unittest.TestCase):
    def test_compute_log_has_events(self):
        ev = parse_rpc_log_compute_evidence(read("compute_rpc.log"))
        self.assertGreater(ev["compute_event_lines"], 0)
        self.assertIn("rpc command received: compute", ev["marker_counts"])

    def test_connection_only_log_has_no_compute_events(self):
        ev = parse_rpc_log_compute_evidence(read("connection_only_rpc.log"))
        self.assertEqual(ev["compute_event_lines"], 0)

    def test_existing_good_rpc_fixture_is_connection_only(self):
        # The pre-existing fixture proves a connection, not compute; the new gate
        # must reject it when --require-compute-split is set.
        ev = parse_rpc_log_compute_evidence(read("good_rpc.log"))
        self.assertEqual(ev["compute_event_lines"], 0)


class TestTopologySplit(unittest.TestCase):
    def test_split_topology_remote_share(self):
        topo = json.loads(read("topology_split.json"))
        parsed = topology_compute_split(topo)
        self.assertTrue(parsed["distributed_active"])
        self.assertEqual(parsed["rpc_hosts"], ["172.31.0.11:50052"])
        self.assertAlmostEqual(parsed["remote_share"], 0.5)

    def test_single_node_topology_has_no_remote_share(self):
        topo = json.loads(read("topology_single_node.json"))
        parsed = topology_compute_split(topo)
        self.assertFalse(parsed["distributed_active"])
        self.assertEqual(parsed["remote_share"], 0.0)

    def test_legacy_active_rpc_targets_fallback(self):
        topo = json.loads(read("topology_gpu.json"))
        parsed = topology_compute_split(topo)
        self.assertEqual(parsed["rpc_hosts"], ["172.30.0.11:50052"])
        # No tensor_splits in the legacy fixture: share is unknown/0, which the
        # legacy path tolerates but the strict compute gate must not.
        self.assertEqual(parsed["remote_share"], 0.0)


class TestComputeSplitGate(unittest.TestCase):
    def _gate(self, launch_log, rpc_log, topology_json):
        return check_compute_split_evidence(
            json.loads(topology_json),
            {"ngl": 0},
            launch_log,
            rpc_log,
            min_remote_share=0.01,
        )

    def test_accepts_real_split(self):
        label, evidence = self._gate(
            read("coordinator_split_launch.log"),
            read("compute_rpc.log"),
            read("topology_split.json"),
        )
        self.assertIn("compute-split", label)
        self.assertEqual(evidence["topology"]["remote_share"], 0.5)
        self.assertEqual(evidence["rpc_log"]["compute_event_lines"] > 0, True)

    def test_rejects_ngl0_no_offload(self):
        with self.assertRaises(ValueError) as ctx:
            self._gate(
                read("coordinator_ngl0_launch.log"),
                read("compute_rpc.log"),
                read("topology_split.json"),
            )
        self.assertIn("effective -ngl 0", str(ctx.exception))

    def test_rejects_connection_only_rpc_log_in_strict_mode(self):
        with self.assertRaises(ValueError) as ctx:
            check_compute_split_evidence(
                json.loads(read("topology_split.json")),
                {"ngl": 0},
                read("coordinator_split_launch.log"),
                read("connection_only_rpc.log"),
                require_rpc_log=True,
            )
        self.assertIn("strict mode", str(ctx.exception))

    def test_default_gate_accepts_topology_plus_launch_without_rpc_log(self):
        # This llama.cpp build does not log per-command RPC events; topology
        # share + the real -ngl/--rpc/-ts launch line are still positive
        # evidence, and connection-only logs are not the *only* evidence.
        label, evidence = self._gate(
            read("coordinator_split_launch.log"),
            read("connection_only_rpc.log"),
            read("topology_split.json"),
        )
        self.assertIn("compute-split", label)
        self.assertEqual(evidence["log_sources"], [])

    def test_memory_evidence_fallback_accepts_split(self):
        label, evidence = check_compute_split_evidence(
            json.loads(read("topology_split.json")),
            {"ngl": 0},
            read("coordinator_split_launch.log"),
            read("connection_only_rpc.log"),
            memory_evidence={"worker_received_buffers_plausible": True},
        )
        self.assertIn("compute-split", label)
        self.assertEqual(evidence["log_sources"], ["memory_buffers"])

    def test_strict_mode_rejects_connection_only_log_even_with_memory(self):
        with self.assertRaises(ValueError) as ctx:
            check_compute_split_evidence(
                json.loads(read("topology_split.json")),
                {"ngl": 0},
                read("coordinator_split_launch.log"),
                read("connection_only_rpc.log"),
                require_rpc_log=True,
                memory_evidence={"worker_received_buffers_plausible": True},
            )
        self.assertIn("strict mode", str(ctx.exception))

    def test_rejects_single_node_topology(self):
        with self.assertRaises(ValueError) as ctx:
            self._gate(
                read("coordinator_split_launch.log"),
                read("compute_rpc.log"),
                read("topology_single_node.json"),
            )
        self.assertIn("distributed_active=false", str(ctx.exception))

    def test_rejects_zero_remote_share(self):
        topo = json.loads(read("topology_split.json"))
        topo["placement_plan"]["tensor_splits"][1]["weight"] = 0.0
        topo["placement_plan"]["tensor_splits"][0]["weight"] = 1.0
        with self.assertRaises(ValueError) as ctx:
            self._gate(
                read("coordinator_split_launch.log"),
                read("compute_rpc.log"),
                json.dumps(topo),
            )
        self.assertIn("below the required", str(ctx.exception))


class TestLogSuffixAndApiChat(unittest.TestCase):
    def test_new_log_suffix_returns_only_appended_lines(self):
        before = "line1\nline2\n"
        after = before + "line3\n"
        self.assertEqual(new_log_suffix(before, after), "line3\n")

    def test_new_log_suffix_empty_when_unchanged(self):
        self.assertEqual(new_log_suffix("same", "same"), "")

    def test_new_log_suffix_rotation_falls_back_to_full_text(self):
        self.assertEqual(new_log_suffix("old", "brand new"), "brand new")

    def test_api_chat_accepts_real_inference(self):
        ok, content = check_real_inference_api_chat(
            {"real_inference": True, "response": "Paris"}
        )
        self.assertTrue(ok)
        self.assertEqual(content, "Paris")

    def test_api_chat_rejects_missing_real_inference(self):
        with self.assertRaises(ValueError) as ctx:
            check_real_inference_api_chat({"real_inference": False, "response": "x"})
        self.assertIn("real_inference=true", str(ctx.exception))


class TestParityComparator(unittest.TestCase):
    def _phase(self, *hashes):
        return {
            "run_records": [
                {"run": i + 1, "content_sha256": h} for i, h in enumerate(hashes)
            ]
        }

    def test_parity_match(self):
        result = compare_parity(self._phase("aaa"), self._phase("aaa"))
        self.assertTrue(result["all_match"])
        self.assertEqual(result["runs_compared"], 1)

    def test_parity_mismatch_fails(self):
        result = compare_parity(self._phase("aaa"), self._phase("bbb"))
        self.assertFalse(result["all_match"])
        self.assertFalse(result["comparisons"][0]["match"])

    def test_parity_length_mismatch_fails(self):
        result = compare_parity(self._phase("aaa", "bbb"), self._phase("aaa"))
        self.assertFalse(result["all_match"])

    def test_parity_empty_phases_fail(self):
        result = compare_parity(self._phase(), self._phase())
        self.assertFalse(result["all_match"])


if __name__ == "__main__":
    unittest.main()


class TestLogEvidenceMode(unittest.TestCase):
    def test_default_connectivity_only_does_not_require_markers(self):
        # Default connectivity-only must pass with a connection-only log:
        # this ggml-rpc-server build may not emit markers to the log file.
        evidence = check_log_evidence_for_mode(
            read("connection_only_rpc.log"), read("connection_only_rpc.log"), False
        )
        self.assertFalse(evidence["required"])
        self.assertEqual(evidence["compute_event_lines"], 0)

    def test_compute_mode_still_requires_compute_events(self):
        with self.assertRaises(ValueError) as ctx:
            check_log_evidence_for_mode(
                read("connection_only_rpc.log"), read("connection_only_rpc.log"), True
            )
        self.assertIn("no new COMPUTE/TRANSFER events", str(ctx.exception))

    def test_compute_mode_passes_with_compute_events(self):
        evidence = check_log_evidence_for_mode(
            read("compute_rpc.log"), read("compute_rpc.log"), True
        )
        self.assertTrue(evidence["required"])
        self.assertGreater(evidence["compute_event_lines"], 0)


class TestComputeSplitPreflight(unittest.TestCase):
    def test_split_launch_with_rpc_passes(self):
        launch, topo = preflight_compute_split(
            {"distributed_inference": True},
            json.loads(read("topology_split.json")),
            read("coordinator_split_launch.log"),
            0.01,
        )
        self.assertEqual(launch["ngl"], -1)
        self.assertEqual(launch["rpc_servers"], "172.31.0.11:50052")
        self.assertTrue(topo["distributed_active"])

    def test_missing_rpc_launch_fails_with_blocker(self):
        no_rpc_log = (
            "[perf-tier] effective: -c 4096 -ngl -1 -t 4 (model 1.04 GB)\n"
            "[model-load] Preparing to load model: models/stories15M-q4_0.gguf\n"
        )
        with self.assertRaises(ValueError) as ctx:
            preflight_compute_split(
                {"distributed_inference": True},
                json.loads(read("topology_split.json")),
                no_rpc_log,
                0.01,
            )
        message = str(ctx.exception)
        self.assertIn("not running a distributed launch", message)
        self.assertIn("--rpc", message)
        self.assertIn("blocker", message.lower())
