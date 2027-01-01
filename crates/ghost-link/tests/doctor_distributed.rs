//! CLI-level tests for `ghost-link doctor --distributed` wiring, JSON, and exit
//! codes using peer fixtures (no GPU, no model file). Model-dependent logic
//! (fits/infeasible/-ngl 0/build mismatch) is covered by unit tests in
//! `placement_policy` with a synthetic metadata override; these tests verify
//! the CLI plumbing and that failures exit nonzero and write the JSON report.

use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

struct Doctor {
    dir: TempDir,
}

impl Doctor {
    fn new() -> Self {
        Self {
            dir: TempDir::new().expect("temp dir"),
        }
    }

    fn run(&self, extra: &[&str]) -> (bool, Value) {
        let out = self.dir.path().join("doctor.json");
        let _ = std::fs::remove_file(&out);
        let output = Command::new(env!("CARGO_BIN_EXE_ghost-link"))
            .arg("doctor")
            .arg("--distributed")
            .arg("--json")
            .arg(&out)
            .args(extra)
            .output()
            .expect("run ghost-link doctor");
        let json = match std::fs::read_to_string(&out) {
            Ok(text) => serde_json::from_str::<Value>(&text).expect("valid doctor json"),
            Err(err) => panic!(
                "no/invalid doctor json ({err}); stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
        };
        (output.status.success(), json)
    }

    fn check<'a>(&'a self, json: &'a Value, name: &str) -> &'a str {
        json["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .find(|check| check["name"] == name)
            .unwrap_or_else(|| panic!("missing check {name}: {json}"))
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("MISSING")
    }
}

#[test]
fn distributed_no_model_auto_with_peer_is_readiness_pass() {
    let doctor = Doctor::new();
    let (ok, json) = doctor.run(&[
        "--peer",
        "gpu-b:24,64:build1",
        "--local-build-id",
        "build1",
        "--local-vram",
        "24",
        "--local-ram",
        "64",
        "--distribution-mode",
        "auto",
        "--ngl",
        "30",
    ]);
    assert!(ok, "expected readiness-only pass");
    assert_eq!(
        json["distributed"]["recommendation"]["action"],
        "cluster-readiness-only"
    );
    assert_eq!(doctor.check(&json, "peer-discovery"), "PASS");
    assert_eq!(doctor.check(&json, "split-plan"), "SKIP");
    assert_eq!(doctor.check(&json, "no-op"), "SKIP");
    let limitations = json["distributed"]["limitations"]
        .as_array()
        .expect("limitations");
    assert!(limitations
        .iter()
        .any(|limit| limit.as_str().unwrap_or("").contains("--model")));
}

#[test]
fn distributed_forced_without_peers_fails() {
    let doctor = Doctor::new();
    let (ok, json) = doctor.run(&[
        "--local-vram",
        "24",
        "--local-ram",
        "64",
        "--distribution-mode",
        "forced",
        "--ngl",
        "30",
    ]);
    assert!(!ok, "expected nonzero exit for forced without peers");
    assert_eq!(json["distributed"]["recommendation"]["action"], "fail");
    assert_eq!(doctor.check(&json, "peer-discovery"), "FAIL");
}

#[test]
fn distributed_tls_missing_fails() {
    let doctor = Doctor::new();
    let settings = doctor.dir.path().join("settings.json");
    std::fs::write(
        &settings,
        r#"{"enable_rpc_tls": true, "rpc_require_admission": true}"#,
    )
    .expect("write settings");
    let (ok, json) = doctor.run(&[
        "--settings",
        settings.to_str().unwrap(),
        "--local-vram",
        "24",
        "--local-ram",
        "64",
        "--distribution-mode",
        "auto",
        "--ngl",
        "30",
    ]);
    assert!(!ok, "expected nonzero exit for missing TLS secret");
    assert_eq!(json["distributed"]["recommendation"]["action"], "fail");
    assert_eq!(doctor.check(&json, "tls-admission"), "FAIL");
}

#[test]
fn distributed_build_mismatch_fails_forced_without_usable_peer() {
    let doctor = Doctor::new();
    let (ok, json) = doctor.run(&[
        "--peer",
        "gpu-b:24,64:buildabc",
        "--local-build-id",
        "buildxyz",
        "--local-vram",
        "24",
        "--local-ram",
        "64",
        "--distribution-mode",
        "forced",
        "--ngl",
        "30",
    ]);
    assert!(!ok, "expected nonzero exit for build mismatch");
    assert_eq!(json["distributed"]["recommendation"]["action"], "fail");
    assert_eq!(doctor.check(&json, "peer-discovery"), "FAIL");
}
