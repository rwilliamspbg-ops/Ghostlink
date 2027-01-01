import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent


def service_block(text: str, service: str) -> str:
    lines = text.splitlines()
    start = None
    for i, line in enumerate(lines):
        if line == f"  {service}:":
            start = i
            break
    assert start is not None, f"service {service} not found"
    block = []
    for line in lines[start + 1:]:
        if line and not line.startswith(" ") and not line.startswith("\t"):
            break  # top-level key (e.g. networks:)
        if re.match(r"^  \S", line) and not line.startswith("    "):
            break  # next service
        block.append(line)
    return "\n".join(block)


def env_value(block: str, key: str) -> str:
    match = re.search(rf'^\s*{re.escape(key)}:\s*"?([^"\n]*)"?\s*$', block, re.M)
    assert match, f"{key} not found in service block"
    return match.group(1).strip()


def default_of(value: str) -> str:
    match = re.match(r"^\$\{[A-Za-z_][A-Za-z0-9_]*:-([^}]*)\}$", value)
    return match.group(1) if match else value


class TestComposeDefaults(unittest.TestCase):
    def test_benchmark_coordinator_defaults_to_distributed_nonzero_ngl(self):
        bench = (ROOT / "docker-compose.rpc-fabric-benchmark.yml").read_text()
        coordinator = service_block(bench, "rpc-bench-coordinator")
        self.assertEqual(default_of(env_value(coordinator, "GHOSTLINK_DISTRIBUTED_INFERENCE")), "true")
        self.assertEqual(default_of(env_value(coordinator, "GHOSTLINK_LLAMA_NGL")), "-1")

    def test_normal_coordinator_stays_cpu_safe_default_zero(self):
        normal = (ROOT / "docker-compose.rpc-fabric.yml").read_text()
        coordinator = service_block(normal, "rpc-coordinator")
        self.assertEqual(default_of(env_value(coordinator, "GHOSTLINK_LLAMA_NGL")), "0")

    def test_normal_contributor_is_not_distributed(self):
        normal = (ROOT / "docker-compose.rpc-fabric.yml").read_text()
        contributor = service_block(normal, "rpc-contributor")
        self.assertEqual(default_of(env_value(contributor, "GHOSTLINK_DISTRIBUTED_INFERENCE")), "false")


if __name__ == "__main__":
    unittest.main()
