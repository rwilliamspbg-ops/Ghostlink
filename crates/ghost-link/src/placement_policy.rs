//! Runtime placement policy: `off` / `auto` / `forced` distribution modes.
//!
//! This module owns the *decision* only. It never launches a model, writes
//! config, or claims a speedup. The actual llama.cpp invocation stays where it
//! is (`handle_gui_model_load` + `rpc_cluster`); this module answers "should
//! this request be single-node or distributed, and what makes that unsafe?".
//!
//! # Precedence (highest first)
//!
//! 1. `distribution_mode` present in settings (`off` | `auto` | `forced`).
//!    - `off`: never distribute. `require_cluster_offload` is recorded as
//!      ignored (an explicit `off` is the stronger placement statement).
//!    - `auto`: single-node when the model fits locally *and* offload is not
//!      explicitly required. Otherwise distribute when a valid split exists.
//!      It never guesses that splitting a fitting model is faster.
//!    - `forced`: distribute always; fail closed when there are no usable
//!      peers, the build/admission policy rejects every peer, `-ngl` is 0, the
//!      remote share is below threshold, or the tensor-class planner routes no
//!      class remotely.
//! 2. `distribution_mode` absent (legacy): the old
//!    `distributed_inference` / `require_cluster_offload` semantics, unchanged.
//!    `distributed_inference=false` means single-node; `true` attempts
//!    distribution, auto-disables when the model fits locally and
//!    `require_cluster_offload` is false, and hard-fails when offload is
//!    required but invalid.
//!
//! `require_cluster_offload` interacts with the new mode as follows:
//! - `forced`: equivalent to requiring offload (the mode is the stronger,
//!   explicit form).
//! - `auto`: an explicit requirement overrides the fit heuristic, so a model
//!   that fits locally is still distributed.
//! - `off`: ignored, and reported in `ignored_settings`.
//! - absent: unchanged legacy behavior.
//!
//! # Safety rules (v1)
//!
//! - A peer must advertise an RPC port, be active, have a matching (or
//!   explicitly allowed unknown) build fingerprint, and complete admission.
//!   The caller supplies those verdicts; this module does not do network I/O.
//! - A split is valid only if `-ngl != 0` and the remote share is at least
//!   `rpc_cluster::MIN_REMOTE_SHARE_THRESHOLD` (1%).
//! - `auto` distributes only when the model does not fit locally or offload
//!   is explicitly required. It never assumes a split is faster for a fitting
//!   model.
//! - Nothing here measures throughput. A split is a capacity/latency plan, not
//!   a benchmark claim.
//!
//! # Not implemented here
//!
//! Continuous rebalancing, mid-token/mid-request migration, speculative
//! decoding, and GUI auto-placement. Those are out of scope for v1.

use serde::{Deserialize, Serialize};

use crate::placement_plan::{self, KvDtype, NodeSpec, PlanError, PlanOptions};
use crate::rpc_cluster::{self, RpcPeer};
use crate::tensor_plan::{self, LatencyProfile, Placement};

/// Stable identifier for the placement policy schema these reports use.
pub const POLICY_SCHEMA_VERSION: u32 = 1;

/// Distribution mode for inference placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DistributionMode {
    /// Never distribute; single-node only.
    Off,
    /// Single-node when the model fits locally (unless offload is explicitly
    /// required); otherwise distribute when a valid split exists.
    Auto,
    /// Distribute always; fail closed when a valid split is impossible.
    Forced,
}

impl DistributionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Forced => "forced",
        }
    }

    /// Parse `off`/`auto`/`forced` (case-insensitive, trimmed). Unknown values
    /// are an error rather than a silent fallback to single-node: a typo like
    /// `force` must not quietly disable distribution.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "forced" => Ok(Self::Forced),
            other => Err(format!(
                "invalid distribution_mode '{other}': expected one of off, auto, forced"
            )),
        }
    }

    #[allow(dead_code)]
    pub const ALL: [DistributionMode; 3] = [
        DistributionMode::Off,
        DistributionMode::Auto,
        DistributionMode::Forced,
    ];
}

impl std::fmt::Display for DistributionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A peer known to the coordinator, with the admission verdicts already
/// computed by `rpc_cluster::evaluate_peer` / the secret handshake.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacementPeer {
    pub node_id: String,
    pub vram_gb: f32,
    pub system_memory_gb: f32,
    pub rpc_port: Option<u16>,
    /// Build fingerprint matches the coordinator, or is unknown and
    /// `rpc_allow_unknown_build_id` is enabled. False = confirmed mismatch or
    /// unknown-not-allowed.
    pub build_ok: bool,
    /// The peer completed the `rpc_shared_secret` handshake (or no secret is
    /// configured). False = missing/mismatch/admission rejected.
    pub admitted: bool,
}

impl PlacementPeer {
    pub fn usable(&self) -> bool {
        self.rpc_port.is_some() && self.build_ok && self.admitted
    }

    pub fn exclusion_reason(&self) -> Option<&'static str> {
        if self.rpc_port.is_none() {
            Some("contribute_compute off / no rpc_port advertised")
        } else if !self.build_ok {
            Some("RPC build fingerprint missing or mismatched")
        } else if !self.admitted {
            Some("rpc_shared_secret missing, mismatched, or admission rejected")
        } else {
            None
        }
    }

    /// Capacity used by `compute_tensor_split`: VRAM when present, else
    /// 0.5 * system RAM (the same haircut the runtime and W3a plan use).
    pub fn capacity_gb(&self) -> f32 {
        if self.vram_gb > 0.0 {
            self.vram_gb
        } else {
            self.system_memory_gb * rpc_cluster::CPU_RAM_HAIRCUT
        }
    }
}

/// Inputs to [`decide_placement`]. All values are snapshots taken by the
/// caller (runtime request path or `ghost-link doctor`); this function is
/// synchronous and side-effect free.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacementInput {
    /// `None` means the setting was absent: use legacy
    /// `distributed_inference` / `require_cluster_offload` semantics.
    pub mode: Option<DistributionMode>,
    pub distributed_inference: bool,
    pub require_cluster_offload: bool,
    /// Weights size in GB (GGUF file size / 2^30). KV cache is estimated from
    /// `ctx_tokens` by `rpc_cluster::model_fits_locally`.
    pub model_size_gb: f32,
    pub local_vram_gb: f32,
    pub local_system_memory_gb: f32,
    pub ctx_tokens: u32,
    pub ngl: i32,
    /// All known peers, including unusable ones (for exclusion reporting).
    pub peers: Vec<PlacementPeer>,
}

/// Outcome of a placement decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementOutcome {
    SingleNode,
    Distributed,
    Fail,
}

impl PlacementOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SingleNode => "single-node",
            Self::Distributed => "distributed",
            Self::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PeerExclusion {
    pub node_id: String,
    pub reason: String,
}

/// Result of evaluating a proposed split with the same primitives the runtime
/// loader uses.
#[derive(Debug, Clone, PartialEq)]
pub struct OffloadEvaluation {
    /// Capacity-weighted split weights (local first, then peers in order),
    /// exactly what `--tensor-split` expects (not normalized shares).
    pub tensor_split: Vec<f32>,
    /// Remote share of the total weight (0.0..1.0).
    pub remote_share: f32,
    /// `-ngl != 0` and remote share >= `MIN_REMOTE_SHARE_THRESHOLD`.
    pub valid: bool,
    pub error: Option<String>,
    /// Whether `tensor_plan::plan_tensor_classes` routes at least one class
    /// remotely. False means the runtime would send no `-ot` override and
    /// therefore offload nothing even when the split is arithmetically valid.
    pub planner_wants_remote: bool,
    pub remote_tensor_classes: Vec<String>,
}

impl OffloadEvaluation {
    /// True when the runtime would actually send layers/weights to a peer.
    #[allow(dead_code)]
    pub fn is_no_op(&self) -> bool {
        !self.valid || !self.planner_wants_remote
    }
}

fn latency_profile() -> LatencyProfile {
    let read = |key: &str, default: f32| {
        std::env::var(key)
            .ok()
            .and_then(|value| value.trim().parse::<f32>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(default)
    };
    LatencyProfile {
        peer_rtt_ms: read(
            "GHOSTLINK_RPC_RTT_MS",
            LatencyProfile::default().peer_rtt_ms,
        ),
        local_cpu_penalty_ms: read(
            "GHOSTLINK_CPU_OFFLOAD_PENALTY_MS",
            LatencyProfile::default().local_cpu_penalty_ms,
        ),
    }
}

/// Evaluate a split for `peers` (already admission-filtered by the caller).
///
/// This mirrors the runtime's load path: capacity-weighted split, `-ngl`/remote
/// share validation, and the tensor-class planner's `Remote` decision. It does
/// not choose peers; callers pass the usable set.
pub fn evaluate_offload(
    model_size_gb: f32,
    local_vram_gb: f32,
    local_system_memory_gb: f32,
    peers: &[PlacementPeer],
    ngl: i32,
    model_fits_locally: bool,
    latency: LatencyProfile,
) -> OffloadEvaluation {
    let rpc_peers: Vec<RpcPeer> = peers
        .iter()
        .map(|peer| RpcPeer {
            node_id: peer.node_id.clone(),
            // Addresses are not used by the split/class planner; the caller
            // uses the real addresses when building the `--rpc` flag.
            addr: "127.0.0.1:0"
                .parse()
                .expect("127.0.0.1:0 is a valid SocketAddr"),
            vram_gb: peer.vram_gb,
            system_memory_gb: peer.system_memory_gb,
        })
        .collect();

    let tensor_split =
        rpc_cluster::compute_tensor_split(local_vram_gb, local_system_memory_gb, &rpc_peers);
    let validation = rpc_cluster::validate_distributed_offload(ngl, &tensor_split);
    let total_weight: f32 = tensor_split.iter().sum();
    let remote_weight: f32 = tensor_split.iter().skip(1).sum();
    let remote_share = if total_weight > 0.0 {
        remote_weight / total_weight
    } else {
        0.0
    };

    let peer_capacity: f32 = peers.iter().map(PlacementPeer::capacity_gb).sum();
    // The class planner assumes the model does not fit locally. Asking it for a
    // fitting model produces nonsensical (negative/huge) layer counts, so only
    // call it when distribution is actually required. For a deliberate split
    // of a fitting model (forced/required), the arithmetic split above is what
    // validates; `planner_wants_remote` is treated as satisfied.
    let (remote_tensor_classes, planner_wants_remote) = if model_fits_locally {
        (Vec::new(), true)
    } else if validation.is_ok() {
        let classes =
            tensor_plan::plan_tensor_classes(local_vram_gb, model_size_gb, peer_capacity, latency);
        let remote: Vec<String> = classes
            .iter()
            .filter(|(_, placement)| *placement == Placement::Remote)
            .map(|(class, _)| class.llama_key().to_string())
            .collect();
        (remote.clone(), !remote.is_empty())
    } else {
        // An invalid split (e.g. a degenerate tiny peer) is not a valid input
        // for the class planner; the decision will fail on the arithmetic
        // validation instead of asking the planner about it.
        (Vec::new(), false)
    };

    OffloadEvaluation {
        valid: validation.is_ok(),
        error: validation.err(),
        tensor_split,
        remote_share,
        planner_wants_remote,
        remote_tensor_classes,
    }
}

fn shortfall_gb(model_size_gb: f32, local_vram_gb: f32, ctx_tokens: u32) -> f32 {
    let kv_gb = (ctx_tokens as f32 / 32_768.0) * 1.0;
    let needed = model_size_gb + kv_gb + rpc_cluster::KV_HEADROOM_GB;
    (needed - local_vram_gb).max(0.0)
}

/// Apply the precedence rules and return a decision.
///
/// The decision is deterministic for a given input; no clock or network
/// participates (the latency knobs only affect `planner_wants_remote`).
pub fn decide_placement(input: &PlacementInput) -> PlacementDecision {
    let mode = input.mode.unwrap_or(DistributionMode::Auto);
    let mode_explicit = input.mode.is_some();
    let usable: Vec<PlacementPeer> = input
        .peers
        .iter()
        .filter(|peer| peer.usable())
        .cloned()
        .collect();
    let excluded: Vec<PeerExclusion> = input
        .peers
        .iter()
        .filter(|peer| !peer.usable())
        .map(|peer| PeerExclusion {
            node_id: peer.node_id.clone(),
            reason: peer.exclusion_reason().unwrap_or("not usable").to_string(),
        })
        .collect();

    let fits =
        rpc_cluster::model_fits_locally(input.model_size_gb, input.local_vram_gb, input.ctx_tokens);
    let offload = evaluate_offload(
        input.model_size_gb,
        input.local_vram_gb,
        input.local_system_memory_gb,
        &usable,
        input.ngl,
        fits,
        latency_profile(),
    );
    let shortfall = shortfall_gb(input.model_size_gb, input.local_vram_gb, input.ctx_tokens);

    let mut notes: Vec<String> = Vec::new();
    let mut ignored_settings: Vec<String> = Vec::new();

    let (outcome, reason, detail, offload_used) = match (
        input.mode,
        input.distributed_inference,
        input.require_cluster_offload,
    ) {
        // ---- explicit off wins, including over require_cluster_offload ----
        (Some(DistributionMode::Off), _, _) => {
            if input.require_cluster_offload {
                ignored_settings.push("require_cluster_offload".to_string());
                notes.push(
                    "require_cluster_offload is ignored because distribution_mode=off is explicit"
                        .to_string(),
                );
            }
            (
                PlacementOutcome::SingleNode,
                "mode-off",
                "distribution_mode=off: single-node only; no peer is used".to_string(),
                false,
            )
        }

        // ---- forced: distribute or fail closed ----
        (Some(DistributionMode::Forced), _, _) => {
            if usable.is_empty() {
                (
                    PlacementOutcome::Fail,
                    "forced-no-peers",
                    "forced distribution requires at least one usable RPC peer \
                     (advertise contribute_compute/rpc_port, active heartbeat, \
                     matching build, and admission); none is usable"
                        .to_string(),
                    false,
                )
            } else if !offload.valid {
                (
                    PlacementOutcome::Fail,
                    "forced-no-offload",
                    format!(
                        "forced distribution but the split is invalid: {}",
                        offload
                            .error
                            .as_deref()
                            .unwrap_or("unknown validation error")
                    ),
                    false,
                )
            } else if !offload.planner_wants_remote {
                (
                    PlacementOutcome::Fail,
                    "forced-planner-noop",
                    "forced distribution but the tensor-class planner routes no class \
                     remotely (model fits locally or latency makes remote placement \
                     not worthwhile); refusing to run a no-op split"
                        .to_string(),
                    false,
                )
            } else {
                (
                    PlacementOutcome::Distributed,
                    "forced-split",
                    format!(
                        "forced distribution across {} peer(s); remote share {:.2}%, -ngl {}",
                        usable.len(),
                        offload.remote_share * 100.0,
                        input.ngl
                    ),
                    true,
                )
            }
        }

        // ---- auto: single-node if it fits and offload is not explicitly required ----
        (Some(DistributionMode::Auto), _, require_offload) => {
            if fits && !require_offload {
                (
                    PlacementOutcome::SingleNode,
                    "fits-local",
                    format!(
                        "model ({:.2} GB) plus KV estimate fits locally in {:.2} GB VRAM; \
                         auto keeps it single-node (no unmeasured speedup assumed)",
                        input.model_size_gb, input.local_vram_gb
                    ),
                    false,
                )
            } else if usable.is_empty() {
                if fits && require_offload {
                    (
                        PlacementOutcome::Fail,
                        "auto-no-peers-explicit",
                        "offload is explicitly required (require_cluster_offload) but no \
                         usable RPC peer is available"
                            .to_string(),
                        false,
                    )
                } else {
                    (
                        PlacementOutcome::Fail,
                        "auto-no-peers",
                        format!(
                            "model does not fit locally (short by {:.2} GB) and no usable \
                             RPC peer is available; cannot place the model",
                            shortfall
                        ),
                        false,
                    )
                }
            } else if !offload.valid {
                (
                    PlacementOutcome::Fail,
                    "auto-no-offload",
                    format!(
                        "model does not fit locally and the distributed split is invalid: {}",
                        offload
                            .error
                            .as_deref()
                            .unwrap_or("unknown validation error")
                    ),
                    false,
                )
            } else if !offload.planner_wants_remote {
                (
                    PlacementOutcome::Fail,
                    "auto-planner-noop",
                    "model does not fit locally but the tensor-class planner routes no \
                     class remotely; refusing to run a no-op split"
                        .to_string(),
                    false,
                )
            } else if fits {
                (
                    PlacementOutcome::Distributed,
                    "auto-required-split",
                    format!(
                        "model fits locally but offload is explicitly required; distributing \
                         across {} peer(s) (remote share {:.2}%)",
                        usable.len(),
                        offload.remote_share * 100.0
                    ),
                    true,
                )
            } else {
                (
                    PlacementOutcome::Distributed,
                    "auto-split-required",
                    format!(
                        "model does not fit locally (short by {:.2} GB); distributing across \
                         {} peer(s) (remote share {:.2}%)",
                        shortfall,
                        usable.len(),
                        offload.remote_share * 100.0
                    ),
                    true,
                )
            }
        }

        // ---- legacy: absent distribution_mode, old semantics unchanged ----
        (None, false, _) => (
            PlacementOutcome::SingleNode,
            "legacy-disabled",
            "distribution_mode absent and distributed_inference=false: single-node (unchanged)"
                .to_string(),
            false,
        ),
        (None, true, false) => {
            if fits {
                (
                    PlacementOutcome::SingleNode,
                    "legacy-fit-auto-disable",
                    "distribution_mode absent, distributed_inference=true, model fits \
                     locally and require_cluster_offload=false: auto-disabled to avoid \
                     unnecessary RPC (unchanged)"
                        .to_string(),
                    false,
                )
            } else if usable.is_empty() {
                (
                    PlacementOutcome::SingleNode,
                    "legacy-no-peers-fallback",
                    "distribution_mode absent and require_cluster_offload=false: no usable \
                     peers, so single-node; the load will fail if the model does not fit \
                     locally (unchanged, not hard-failed here)"
                        .to_string(),
                    false,
                )
            } else if !offload.valid {
                (
                    PlacementOutcome::SingleNode,
                    "legacy-offload-invalid-fallback",
                    "distribution_mode absent, require_cluster_offload=false, and the \
                     distributed split is invalid: falling back to single-node (unchanged) \
                     rather than failing"
                        .to_string(),
                    false,
                )
            } else if !offload.planner_wants_remote {
                (
                    PlacementOutcome::SingleNode,
                    "legacy-planner-noop-fallback",
                    "distribution_mode absent, require_cluster_offload=false, and the \
                     tensor-class planner routes no class remotely: single-node (unchanged)"
                        .to_string(),
                    false,
                )
            } else {
                (
                    PlacementOutcome::Distributed,
                    "legacy-split",
                    "distribution_mode absent, distributed_inference=true, model does not \
                     fit locally, and a valid split exists: distributed (unchanged)"
                        .to_string(),
                    true,
                )
            }
        }
        (None, true, true) => {
            if usable.is_empty() {
                (
                    PlacementOutcome::Fail,
                    "legacy-no-peers",
                    "require_cluster_offload=true but no usable RPC peer is available".to_string(),
                    false,
                )
            } else if !offload.valid {
                (
                    PlacementOutcome::Fail,
                    "legacy-no-offload",
                    format!(
                        "require_cluster_offload=true but the distributed split is invalid: {}",
                        offload
                            .error
                            .as_deref()
                            .unwrap_or("unknown validation error")
                    ),
                    false,
                )
            } else if !offload.planner_wants_remote {
                (
                    PlacementOutcome::Fail,
                    "legacy-planner-noop",
                    "require_cluster_offload=true but the tensor-class planner routes no \
                     class remotely; refusing a no-op split (unchanged fail-closed)"
                        .to_string(),
                    false,
                )
            } else {
                (
                    PlacementOutcome::Distributed,
                    "legacy-split-required",
                    "require_cluster_offload=true with a valid split: distributed (unchanged)"
                        .to_string(),
                    true,
                )
            }
        }
    };

    // Only report a split when there is something to split; with zero usable
    // peers the evaluation is a local-only placeholder.
    let (tensor_split, remote_share, offload_valid, offload_error, planner_wants_remote, classes) =
        if usable.is_empty() {
            (
                None,
                None,
                false,
                Some("no usable RPC peers".to_string()),
                false,
                Vec::new(),
            )
        } else {
            (
                Some(offload.tensor_split.clone()),
                Some(offload.remote_share),
                offload.valid,
                offload.error.clone(),
                offload.planner_wants_remote,
                offload.remote_tensor_classes,
            )
        };

    PlacementDecision {
        mode,
        mode_explicit,
        outcome,
        reason: reason.to_string(),
        detail,
        model_fits_locally: fits,
        model_size_gb: input.model_size_gb,
        ctx_tokens: input.ctx_tokens,
        ngl: input.ngl,
        usable_peer_ids: usable.iter().map(|peer| peer.node_id.clone()).collect(),
        excluded_peers: excluded,
        tensor_split,
        remote_share,
        offload_valid,
        offload_error,
        planner_wants_remote,
        remote_tensor_classes: classes,
        offload_used,
        shortfall_gb: (!fits).then_some(shortfall),
        notes,
        ignored_settings,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlacementDecision {
    /// Effective mode: the requested mode, or `Auto` when the setting was
    /// absent (`mode_explicit=false` means legacy semantics).
    pub mode: DistributionMode,
    pub mode_explicit: bool,
    pub outcome: PlacementOutcome,
    pub reason: String,
    pub detail: String,
    pub model_fits_locally: bool,
    pub model_size_gb: f32,
    pub ctx_tokens: u32,
    pub ngl: i32,
    pub usable_peer_ids: Vec<String>,
    pub excluded_peers: Vec<PeerExclusion>,
    /// `None` when there are no usable peers (nothing to split).
    pub tensor_split: Option<Vec<f32>>,
    pub remote_share: Option<f32>,
    pub offload_valid: bool,
    pub offload_error: Option<String>,
    pub planner_wants_remote: bool,
    pub remote_tensor_classes: Vec<String>,
    /// True only when the decision actually routes layers remotely.
    pub offload_used: bool,
    pub shortfall_gb: Option<f32>,
    pub notes: Vec<String>,
    pub ignored_settings: Vec<String>,
}

impl PlacementDecision {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "schema_version": POLICY_SCHEMA_VERSION,
            "mode": self.mode.as_str(),
            "mode_explicit": self.mode_explicit,
            "outcome": self.outcome.as_str(),
            "reason": self.reason,
            "detail": self.detail,
            "model": {
                "size_gb": self.model_size_gb,
                "ctx_tokens": self.ctx_tokens,
                "fits_locally": self.model_fits_locally,
                "shortfall_gb": self.shortfall_gb,
            },
            "ngl": self.ngl,
            "peers": {
                "usable": self.usable_peer_ids,
                "excluded": self.excluded_peers,
            },
            "offload": {
                "used": self.offload_used,
                "valid": self.offload_valid,
                "error": self.offload_error,
                "tensor_split": self.tensor_split,
                "remote_share": self.remote_share,
                "planner_wants_remote": self.planner_wants_remote,
                "remote_tensor_classes": self.remote_tensor_classes,
            },
            "notes": self.notes,
            "ignored_settings": self.ignored_settings,
        })
    }
}

// ---------------------------------------------------------------- doctor

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DoctorCheck {
    pub area: &'static str,
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
    pub fix: Option<String>,
    pub context: Option<serde_json::Value>,
}

impl DoctorCheck {
    fn new(
        area: &'static str,
        name: &'static str,
        status: CheckStatus,
        detail: impl Into<String>,
        fix: Option<String>,
    ) -> Self {
        Self {
            area,
            name,
            status,
            detail: detail.into(),
            fix,
            context: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DoctorPeer {
    pub node_id: String,
    pub addr: Option<String>,
    pub vram_gb: f32,
    pub system_memory_gb: f32,
    pub rpc_port: Option<u16>,
    /// "match" | "mismatch" | "unknown" (as reported by the coordinator).
    pub build_id_status: String,
    pub secret_status: String,
    pub allowlist_status: String,
    pub active: bool,
    pub contribute_compute: bool,
    pub excluded_reason: Option<String>,
}

impl DoctorPeer {
    /// True when this peer can carry layers under the coordinator's policy.
    /// Mirrors `rpc_cluster::discover_rpc_peers`: rpc_port + active + build
    /// match/allowed + secret + allowlist.
    pub fn usable(&self, allow_unknown_build_id: bool) -> bool {
        if self.rpc_port.is_none() || !self.active {
            return false;
        }
        match self.build_id_status.as_str() {
            "match" => {}
            "mismatch" => return false,
            "unknown" => {
                if !allow_unknown_build_id {
                    return false;
                }
            }
            other => {
                // An unrecognized status is not evidence of a match.
                let _ = other;
                return false;
            }
        }
        if self.secret_status == "missing/mismatch" || self.allowlist_status == "blocked" {
            return false;
        }
        self.excluded_reason.is_none()
    }

    pub fn exclusion_reason(&self, allow_unknown_build_id: bool) -> Option<String> {
        if self.rpc_port.is_none() {
            return Some("contribute_compute off / no rpc_port advertised".to_string());
        }
        if !self.active {
            return Some("unhealthy / stale heartbeat".to_string());
        }
        match self.build_id_status.as_str() {
            "mismatch" => return Some("RPC build does not match coordinator".to_string()),
            "unknown" if !allow_unknown_build_id => {
                return Some("RPC build fingerprint missing".to_string())
            }
            _ => {}
        }
        if self.secret_status == "missing/mismatch" {
            return Some("rpc_shared_secret missing or handshake mismatch".to_string());
        }
        if self.allowlist_status == "blocked" {
            return Some("peer IP not in coordinator rpc_allowed_peers".to_string());
        }
        self.excluded_reason.clone()
    }
}

#[derive(Debug, Clone)]
pub struct TlsDoctorInput {
    pub enable_rpc_tls: bool,
    pub rpc_shared_secret_configured: bool,
    pub rpc_require_admission: bool,
    pub rpc_allowed_peers_empty: bool,
    pub rpc_allow_unknown_build_id: bool,
    pub local_build_id: Option<String>,
    pub local_rpc_port: Option<u16>,
    /// None = doctor is not the running backend, so local contribution health
    /// is unknown (pass `--backend-url` to observe it).
    pub local_contributing_healthy: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ModelDoctorInput {
    pub path: std::path::PathBuf,
    /// File size in GB (weights). Used when metadata parsing is unavailable;
    /// the plan check then fails closed rather than trusting the estimate.
    pub size_gb: f32,
    /// Explicit parsed metadata override (tests/diagnostics). `None` (the
    /// CLI path) means "parse the file". When set, the doctor uses it instead
    /// of reading the file and skips the W3a plan build, which needs a real
    /// GGUF on disk.
    pub parsed_override: Option<placement_plan::ModelInfo>,
}

#[derive(Debug, Clone)]
pub struct DistributedDoctorInput {
    /// CLI override (`--distribution-mode`); wins over settings.
    pub mode: Option<DistributionMode>,
    /// Mode from settings/backend, if any. `None` = absent/legacy.
    pub settings_mode: Option<DistributionMode>,
    pub distributed_inference: bool,
    pub require_cluster_offload: bool,
    pub ngl: i32,
    pub ctx_tokens: u32,
    pub kv_dtype: KvDtype,
    pub model: Option<ModelDoctorInput>,
    pub local_vram_gb: f32,
    pub local_system_memory_gb: f32,
    pub peers: Vec<DoctorPeer>,
    pub tls: TlsDoctorInput,
    pub backend_reachable: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DistributedDoctorReport {
    pub schema_version: u32,
    pub mode_requested: Option<DistributionMode>,
    pub mode_settings: Option<DistributionMode>,
    pub mode_resolved: DistributionMode,
    pub mode_explicit: bool,
    pub model: Option<ModelDoctorJson>,
    pub peers: PeersJson,
    pub tls_admission: TlsJson,
    pub plan: PlanJson,
    pub no_op: NoOpJson,
    pub recommendation: RecommendationJson,
    pub limitations: Vec<String>,
    pub checks: Vec<DoctorCheck>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelDoctorJson {
    pub path: String,
    pub size_gb: f32,
    pub parsed: bool,
    pub n_layer: Option<u32>,
    pub ctx_default: Option<u32>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PeersJson {
    pub total: usize,
    pub usable: usize,
    pub aggregate_vram_gb: f32,
    pub aggregate_system_memory_gb: f32,
    pub aggregate_usable_capacity_gb: f64,
    pub items: Vec<PeerJson>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PeerJson {
    pub node_id: String,
    pub addr: Option<String>,
    pub vram_gb: f32,
    pub system_memory_gb: f32,
    pub rpc_port: Option<u16>,
    pub contribute_compute: bool,
    pub build_id_status: String,
    pub secret_status: String,
    pub allowlist_status: String,
    pub active: bool,
    pub usable: bool,
    pub excluded_reason: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TlsJson {
    pub enable_rpc_tls: bool,
    pub rpc_shared_secret_configured: bool,
    pub rpc_require_admission: bool,
    pub rpc_allowed_peers_empty: bool,
    pub rpc_allow_unknown_build_id: bool,
    pub local_build_id: Option<String>,
    pub local_rpc_port: Option<u16>,
    pub local_contributing_healthy: Option<bool>,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PlanJson {
    pub available: bool,
    pub allocation: Option<String>,
    pub example_command: Option<String>,
    pub local_layers: Option<u32>,
    pub peer_layers: Vec<(String, u32)>,
    pub ngl: Option<u32>,
    pub tensor_split: Option<Vec<f64>>,
    pub single_node_plausible: Option<bool>,
    pub shortfall_gb: Option<f64>,
    pub warnings: Vec<PlanWarningJson>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PlanWarningJson {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct NoOpJson {
    pub status: CheckStatus,
    pub ngl: i32,
    pub remote_share: Option<f32>,
    pub detail: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RecommendationJson {
    /// `single-node` | `distributed` | `fail` | `cluster-readiness-only`
    pub action: &'static str,
    pub reason: String,
    pub detail: String,
    pub commands: Vec<String>,
}

impl DistributedDoctorReport {
    pub fn fail_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == CheckStatus::Fail)
            .count()
    }

    pub fn warn_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == CheckStatus::Warn)
            .count()
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "schema_version": self.schema_version,
            "mode": {
                "requested": self.mode_requested.map(|mode| mode.as_str()),
                "settings": self.mode_settings.map(|mode| mode.as_str()),
                "resolved": self.mode_resolved.as_str(),
                "explicit": self.mode_explicit,
            },
            "model": self.model,
            "peers": self.peers,
            "tls_admission": self.tls_admission,
            "plan": self.plan,
            "no_op": self.no_op,
            "recommendation": self.recommendation,
            "limitations": self.limitations,
            "checks": self.checks.iter().map(|check| serde_json::json!({
                "area": check.area,
                "name": check.name,
                "status": check.status.as_str(),
                "detail": check.detail,
                "fix": check.fix,
                "context": check.context,
            })).collect::<Vec<_>>(),
        })
    }
}

/// Build the doctor report from already-collected values. Pure and testable.
pub fn run_distributed_doctor(input: &DistributedDoctorInput) -> DistributedDoctorReport {
    let mut checks: Vec<DoctorCheck> = Vec::new();
    let mut limitations: Vec<String> = input.notes.clone();

    let mode_settings = input.settings_mode;
    let mode_requested = input.mode;
    let resolved_mode = mode_requested
        .or(mode_settings)
        .unwrap_or(DistributionMode::Auto);
    let mode_explicit = mode_requested.is_some() || mode_settings.is_some();

    let synthetic_model = input
        .model
        .as_ref()
        .map(|model| model.parsed_override.is_some())
        .unwrap_or(false);
    let described_result: Option<Result<placement_plan::ModelInfo, String>> = input
        .model
        .as_ref()
        .map(|model| match &model.parsed_override {
            Some(info) => Ok(info.clone()),
            None => placement_plan::describe_model(&model.path, input.kv_dtype),
        });
    let described: Option<&placement_plan::ModelInfo> = described_result
        .as_ref()
        .and_then(|result| result.as_ref().ok());

    let model_json = match (&input.model, described_result.as_ref()) {
        (Some(model), Some(Ok(info))) => Some(ModelDoctorJson {
            path: model.path.display().to_string(),
            size_gb: model.size_gb,
            parsed: true,
            n_layer: Some(info.n_layer),
            ctx_default: Some(info.ctx_default),
            error: None,
        }),
        (Some(model), Some(Err(err))) => Some(ModelDoctorJson {
            path: model.path.display().to_string(),
            size_gb: model.size_gb,
            parsed: false,
            n_layer: None,
            ctx_default: None,
            error: Some(err.clone()),
        }),
        (None, _) | (Some(_), None) => None,
    };

    let allow_unknown = input.tls.rpc_allow_unknown_build_id;
    let placement_peers: Vec<PlacementPeer> = input
        .peers
        .iter()
        .map(|peer| PlacementPeer {
            node_id: peer.node_id.clone(),
            vram_gb: peer.vram_gb,
            system_memory_gb: peer.system_memory_gb,
            rpc_port: peer.rpc_port,
            build_ok: peer.build_id_status == "match"
                || (peer.build_id_status == "unknown" && allow_unknown),
            admitted: peer.secret_status != "missing/mismatch"
                && peer.allowlist_status != "blocked",
        })
        .collect();

    let model_size_gb = described
        .map(|info| info.file_gb as f32)
        .or_else(|| input.model.as_ref().map(|model| model.size_gb))
        .unwrap_or(0.0);

    let decision = if input.model.is_none() {
        // No model: readiness only. Forced still requires at least one usable
        // peer; auto/legacy cannot know whether a model would need one.
        let usable_count = placement_peers.iter().filter(|peer| peer.usable()).count();
        let forced = matches!(mode_requested, Some(DistributionMode::Forced))
            || matches!(mode_settings, Some(DistributionMode::Forced));
        if forced && usable_count == 0 {
            PlacementDecision {
                mode: DistributionMode::Forced,
                mode_explicit: true,
                outcome: PlacementOutcome::Fail,
                reason: "forced-no-peers".to_string(),
                detail: "forced distribution requires at least one usable RPC peer; none is usable"
                    .to_string(),
                model_fits_locally: false,
                model_size_gb: 0.0,
                ctx_tokens: input.ctx_tokens,
                ngl: input.ngl,
                usable_peer_ids: Vec::new(),
                excluded_peers: input
                    .peers
                    .iter()
                    .map(|peer| PeerExclusion {
                        node_id: peer.node_id.clone(),
                        reason: peer
                            .exclusion_reason(allow_unknown)
                            .unwrap_or_else(|| "not usable".to_string()),
                    })
                    .collect(),
                tensor_split: None,
                remote_share: None,
                offload_valid: false,
                offload_error: Some("no usable RPC peers".to_string()),
                planner_wants_remote: false,
                remote_tensor_classes: Vec::new(),
                offload_used: false,
                shortfall_gb: None,
                notes: Vec::new(),
                ignored_settings: Vec::new(),
            }
        } else {
            PlacementDecision {
                mode: if forced {
                    DistributionMode::Forced
                } else {
                    DistributionMode::Auto
                },
                mode_explicit,
                outcome: PlacementOutcome::SingleNode,
                reason: "no-model-readiness".to_string(),
                detail: if forced {
                    format!(
                        "{usable_count} usable RPC peer(s) for a future forced distributed load"
                    )
                } else {
                    "no --model supplied: cluster readiness only; pass --model for a model-specific plan"
                        .to_string()
                },
                model_fits_locally: false,
                model_size_gb: 0.0,
                ctx_tokens: input.ctx_tokens,
                ngl: input.ngl,
                usable_peer_ids: placement_peers
                    .iter()
                    .filter(|peer| peer.usable())
                    .map(|peer| peer.node_id.clone())
                    .collect(),
                excluded_peers: Vec::new(),
                tensor_split: None,
                remote_share: None,
                offload_valid: false,
                offload_error: None,
                planner_wants_remote: false,
                remote_tensor_classes: Vec::new(),
                offload_used: false,
                shortfall_gb: None,
                notes: vec!["no --model supplied: split/no-op checks need a model".to_string()],
                ignored_settings: Vec::new(),
            }
        }
    } else {
        let placement_input = PlacementInput {
            mode: mode_requested.or(mode_settings),
            distributed_inference: input.distributed_inference,
            require_cluster_offload: input.require_cluster_offload,
            model_size_gb,
            local_vram_gb: input.local_vram_gb,
            local_system_memory_gb: input.local_system_memory_gb,
            ctx_tokens: input.ctx_tokens,
            ngl: input.ngl,
            peers: placement_peers.clone(),
        };
        let mut decision = decide_placement(&placement_input);
        if let Some(Err(err)) = described_result.as_ref() {
            // --model given but not a parseable GGUF: fail closed rather than
            // guessing a fit from file size alone.
            decision.outcome = PlacementOutcome::Fail;
            decision.reason = "model-metadata".to_string();
            decision.detail = format!(
                "cannot plan {}: {err}",
                input
                    .model
                    .as_ref()
                    .map(|model| model.path.display().to_string())
                    .unwrap_or_default()
            );
            decision.offload_used = false;
            decision.tensor_split = None;
            decision.remote_share = None;
            decision.offload_valid = false;
            decision.planner_wants_remote = false;
            decision.notes.push(
                "model metadata unavailable; fit/split estimates are not trustworthy".to_string(),
            );
        }
        decision
    };

    let uses_peers_in_plan = matches!(decision.outcome, PlacementOutcome::Distributed)
        || (matches!(decision.outcome, PlacementOutcome::Fail) && decision.tensor_split.is_some());

    // ---- peer check ----
    let usable_peers: Vec<&DoctorPeer> = input
        .peers
        .iter()
        .filter(|peer| peer.usable(allow_unknown))
        .collect();
    let excluded_peers: Vec<&DoctorPeer> = input
        .peers
        .iter()
        .filter(|peer| !peer.usable(allow_unknown))
        .collect();

    let auto_infeasible = mode_explicit
        && matches!(resolved_mode, DistributionMode::Auto)
        && input.model.is_some()
        && !decision.model_fits_locally;
    let peer_status = match (input.peers.is_empty(), usable_peers.is_empty()) {
        (true, _) | (false, true) => match resolved_mode {
            DistributionMode::Forced => CheckStatus::Fail,
            DistributionMode::Off => CheckStatus::Pass,
            DistributionMode::Auto => {
                if auto_infeasible || (input.require_cluster_offload && !mode_explicit) {
                    CheckStatus::Fail
                } else {
                    CheckStatus::Warn
                }
            }
        },
        (false, false) => CheckStatus::Pass,
    };

    let peer_detail = if input.peers.is_empty() {
        "no peers discovered (start the backend or pass --peer fixtures)".to_string()
    } else if usable_peers.is_empty() {
        format!(
            "{} peer(s) discovered but none usable: {}",
            input.peers.len(),
            excluded_peers
                .iter()
                .map(|peer| {
                    format!(
                        "{}={}",
                        peer.node_id,
                        peer.exclusion_reason(allow_unknown)
                            .unwrap_or_else(|| "not usable".to_string())
                    )
                })
                .collect::<Vec<_>>()
                .join("; ")
        )
    } else {
        format!(
            "{} usable / {} peer(s); excluded: {}",
            usable_peers.len(),
            input.peers.len(),
            if excluded_peers.is_empty() {
                "none".to_string()
            } else {
                excluded_peers
                    .iter()
                    .map(|peer| {
                        format!(
                            "{}={}",
                            peer.node_id,
                            peer.exclusion_reason(allow_unknown)
                                .unwrap_or_else(|| "not usable".to_string())
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            }
        )
    };
    let peer_fix = if peer_status == CheckStatus::Fail {
        Some(
            "Enable contribute_compute/rpc on peers, rebuild at the same llama.cpp commit, \
             distribute rpc_shared_secret, or narrow rpc_allowed_peers; re-run \
             `ghost-link doctor --distributed --model <gguf>` after fixing them"
                .to_string(),
        )
    } else {
        None
    };
    let mut peer_check = DoctorCheck::new(
        "distributed",
        "peer-discovery",
        peer_status,
        peer_detail,
        peer_fix,
    );
    peer_check.context = Some(serde_json::json!({
        "total": input.peers.len(),
        "usable": usable_peers.len(),
        "backend_reachable": input.backend_reachable,
        "items": input.peers.iter().map(|peer| serde_json::json!({
            "node_id": peer.node_id,
            "addr": peer.addr,
            "vram_gb": peer.vram_gb,
            "system_memory_gb": peer.system_memory_gb,
            "rpc_port": peer.rpc_port,
            "contribute_compute": peer.contribute_compute,
            "build_id_status": peer.build_id_status,
            "secret_status": peer.secret_status,
            "allowlist_status": peer.allowlist_status,
            "active": peer.active,
            "usable": peer.usable(allow_unknown),
            "excluded_reason": peer.exclusion_reason(allow_unknown),
        })).collect::<Vec<_>>(),
    }));
    checks.push(peer_check);

    // ---- TLS / admission check ----
    let tls_status = if !input.tls.enable_rpc_tls {
        if input.tls.rpc_shared_secret_configured {
            CheckStatus::Warn
        } else {
            CheckStatus::Pass
        }
    } else if !input.tls.rpc_shared_secret_configured {
        CheckStatus::Fail
    } else if !input.tls.rpc_require_admission || input.tls.rpc_allowed_peers_empty {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };

    let mut tls_detail = if !input.tls.enable_rpc_tls {
        if input.tls.rpc_shared_secret_configured {
            "RPC TLS disabled while rpc_shared_secret is set: admission applies but the RPC byte stream is plaintext (trusted network only)".to_string()
        } else {
            "RPC TLS disabled (plaintext RPC on a trusted network or loopback)".to_string()
        }
    } else if !input.tls.rpc_shared_secret_configured {
        "RPC TLS enabled but rpc_shared_secret is unset: v3 mutual admission/pinning cannot run, so peers would be excluded or the load refused (fail closed)".to_string()
    } else if !input.tls.rpc_require_admission {
        "RPC TLS enabled with rpc_shared_secret but rpc_require_admission=false: admission is not mandatory (only for orchestrated raw --rpc paths)".to_string()
    } else if input.tls.rpc_allowed_peers_empty {
        "RPC TLS + secret + admission enabled, but rpc_allowed_peers is empty (allow all peer IPs)"
            .to_string()
    } else {
        "RPC TLS + shared secret + admission + allowlist configured".to_string()
    };
    if input.tls.local_rpc_port.is_some() {
        match input.tls.local_contributing_healthy {
            Some(true) => {}
            Some(false) => tls_detail.push_str("; local ggml-rpc supervisor is unhealthy"),
            None => tls_detail.push_str("; local contribution health unknown (pass --backend-url to observe the live backend)"),
        }
    }
    let tls_fix = match tls_status {
        CheckStatus::Fail => Some(
            "Set rpc_shared_secret on every node (and enable RPC TLS if you require wire \
             encryption), or set enable_rpc_tls=false on a trusted network; do not leave \
             TLS enabled without the secret"
                .to_string(),
        ),
        CheckStatus::Warn => Some(
            "Restrict rpc_allowed_peers, keep rpc_require_admission=true unless orchestrating \
             raw --rpc, and confirm the local ggml-rpc supervisor is healthy"
                .to_string(),
        ),
        _ => None,
    };
    let mut tls_check = DoctorCheck::new(
        "distributed",
        "tls-admission",
        tls_status,
        tls_detail.clone(),
        tls_fix,
    );
    tls_check.context = Some(serde_json::json!({
        "enable_rpc_tls": input.tls.enable_rpc_tls,
        "rpc_shared_secret_configured": input.tls.rpc_shared_secret_configured,
        "rpc_require_admission": input.tls.rpc_require_admission,
        "rpc_allowed_peers_empty": input.tls.rpc_allowed_peers_empty,
        "rpc_allow_unknown_build_id": input.tls.rpc_allow_unknown_build_id,
        "local_build_id": input.tls.local_build_id,
        "local_rpc_port": input.tls.local_rpc_port,
        "local_contributing_healthy": input.tls.local_contributing_healthy,
    }));
    checks.push(tls_check);

    // ---- capacity / W3a split plan ----
    let mut plan_json = PlanJson {
        available: false,
        allocation: None,
        example_command: None,
        local_layers: None,
        peer_layers: Vec::new(),
        ngl: None,
        tensor_split: None,
        single_node_plausible: None,
        shortfall_gb: None,
        warnings: Vec::new(),
        error: None,
    };

    if synthetic_model {
        // Test/diagnostic synthetic metadata: no file to parse, so the W3a
        // plan build is skipped; the decision/no-op checks still run.
        plan_json.available = false;
        plan_json.error = Some("synthetic model override: W3a plan skipped".to_string());
        checks.push(DoctorCheck::new(
            "distributed",
            "split-plan",
            CheckStatus::Skip,
            "skipped: synthetic model metadata (test/diagnostic override); pass a real GGUF to build the W3a split plan",
            None,
        ));
    } else if described.is_some() {
        let plan_local = NodeSpec {
            id: "local".to_string(),
            vram_gb: input.local_vram_gb,
            system_memory_gb: input.local_system_memory_gb,
            rpc_build_id: None,
        };
        // Include peers only when the policy is actually distributing (or is
        // failing because a split was intended but invalid, e.g. -ngl 0).
        let plan_peers: Vec<NodeSpec> = if uses_peers_in_plan {
            placement_peers
                .iter()
                .filter(|peer| peer.usable())
                .map(|peer| NodeSpec {
                    id: peer.node_id.clone(),
                    vram_gb: peer.vram_gb,
                    system_memory_gb: peer.system_memory_gb,
                    rpc_build_id: None,
                })
                .collect()
        } else {
            Vec::new()
        };
        let options = PlanOptions {
            model: input
                .model
                .as_ref()
                .map(|model| model.path.clone())
                .unwrap_or_default(),
            ctx_tokens: input.ctx_tokens,
            kv_dtype: input.kv_dtype,
            local: plan_local,
            peers: plan_peers,
            logical_cores: 1,
        };

        match placement_plan::build_plan(&options) {
            Ok(plan) => {
                plan_json.available = true;
                plan_json.allocation = Some(plan.allocation.clone());
                plan_json.example_command = Some(plan.example_command.clone());
                plan_json.local_layers = Some(
                    plan.nodes
                        .iter()
                        .find(|node| node.is_local)
                        .map(|node| node.layers)
                        .unwrap_or(0),
                );
                plan_json.peer_layers = plan
                    .nodes
                    .iter()
                    .filter(|node| !node.is_local)
                    .map(|node| (node.id.clone(), node.layers))
                    .collect();
                plan_json.ngl = Some(plan.ngl);
                plan_json.tensor_split = Some(plan.tensor_split.clone());
                plan_json.single_node_plausible = Some(plan.single_node.plausible);
                plan_json.shortfall_gb = Some(plan.single_node.shortfall_gb);
                plan_json.warnings = plan
                    .warnings
                    .iter()
                    .map(|warning| PlanWarningJson {
                        code: warning.code.to_string(),
                        message: warning.message.clone(),
                    })
                    .collect();

                let plan_status = if !plan.single_node.plausible && !uses_peers_in_plan {
                    CheckStatus::Fail
                } else if plan.allocation.contains("greedy") {
                    CheckStatus::Warn
                } else {
                    CheckStatus::Pass
                };
                let plan_detail = if plan_status == CheckStatus::Pass {
                    format!(
                        "W3a plan: allocation {}, local {} layer(s), peer layer(s) {}, -ngl {}, single-node plausible {}",
                        plan.allocation,
                        plan_json.local_layers.unwrap_or(0),
                        if plan_json.peer_layers.is_empty() {
                            "none".to_string()
                        } else {
                            plan_json
                                .peer_layers
                                .iter()
                                .map(|(id, layers)| format!("{id}={layers}"))
                                .collect::<Vec<_>>()
                                .join(",")
                        },
                        plan.ngl,
                        plan.single_node.plausible
                    )
                } else {
                    format!(
                        "W3a plan: single-node not plausible (short by {:.3} GB) and distribution is not selected; allocation {}",
                        plan.single_node.shortfall_gb, plan.allocation
                    )
                };
                let plan_fix = if plan_status == CheckStatus::Fail {
                    Some(
                        "Provide a model that fits locally, enable a valid distributed split, or \
                         add capacity/build-matched peers; `ghost-link plan <model> --peer ...` \
                         shows the same arithmetic"
                            .to_string(),
                    )
                } else {
                    None
                };
                let mut plan_check = DoctorCheck::new(
                    "distributed",
                    "split-plan",
                    plan_status,
                    plan_detail,
                    plan_fix,
                );
                plan_check.context = Some(serde_json::json!({
                    "allocation": plan.allocation,
                    "ngl": plan.ngl,
                    "tensor_split": plan.tensor_split,
                    "single_node_plausible": plan.single_node.plausible,
                    "shortfall_gb": plan.single_node.shortfall_gb,
                    "warnings": plan.warnings.iter().map(|warning| serde_json::json!({
                        "code": warning.code,
                        "message": warning.message,
                    })).collect::<Vec<_>>(),
                }));
                checks.push(plan_check);
            }
            Err(err) => {
                plan_json.available = false;
                plan_json.error = Some(err.to_string());
                let (status, detail, fix) = match &err {
                    PlanError::InsufficientCapacity { shortfall_gb, .. } => (
                        CheckStatus::Fail,
                        format!("W3a plan: insufficient aggregate capacity (short by {shortfall_gb:.3} GB)"),
                        Some("Add usable peer capacity or use a smaller/quantized model; distribution cannot fix a total-capacity shortfall".to_string()),
                    ),
                    PlanError::InvalidMetadata(_) | PlanError::MissingModel(_) | PlanError::InvalidSettings(_) => (
                        CheckStatus::Fail,
                        format!("W3a plan failed: {err}"),
                        Some("Provide a readable GGUF with architecture/layer metadata and a valid --ctx/--kv-dtype".to_string()),
                    ),
                };
                checks.push(DoctorCheck::new(
                    "distributed",
                    "split-plan",
                    status,
                    detail,
                    fix,
                ));
            }
        }
    } else if input.model.is_some() {
        // A model was supplied but its metadata could not be read: fail
        // closed instead of pretending there is nothing to plan.
        let metadata_error = described_result
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .cloned()
            .unwrap_or_else(|| "metadata unavailable".to_string());
        plan_json.available = false;
        plan_json.error = Some(metadata_error.clone());
        checks.push(DoctorCheck::new(
            "distributed",
            "split-plan",
            CheckStatus::Fail,
            format!("W3a plan skipped: model metadata unavailable ({metadata_error})"),
            Some("Provide a readable GGUF with architecture/layer metadata, or omit --model for cluster readiness only".to_string()),
        ));
    } else {
        limitations.push(
            "no --model supplied: a model-specific split/fit needs `ghost-link doctor --distributed --model <gguf>`".to_string(),
        );
        checks.push(DoctorCheck::new(
            "distributed",
            "split-plan",
            CheckStatus::Skip,
            "skipped: pass --model <gguf> to build the W3a split plan",
            None,
        ));
    }

    // ---- no-op check (-ngl 0 / remote share / planner) ----
    let no_op = if input.model.is_none() {
        NoOpJson {
            status: CheckStatus::Skip,
            ngl: input.ngl,
            remote_share: decision.remote_share,
            detail: "skipped: pass --model <gguf> to evaluate a distributed no-op".to_string(),
        }
    } else if decision.reason == "model-metadata" {
        NoOpJson {
            status: CheckStatus::Skip,
            ngl: input.ngl,
            remote_share: decision.remote_share,
            detail: "skipped: model metadata is unavailable, so there is no trustworthy split to validate".to_string(),
        }
    } else if matches!(decision.outcome, PlacementOutcome::SingleNode)
        && !decision.model_fits_locally
        && !mode_explicit
    {
        // Legacy/auto fallback chose single-node without requiring offload; the
        // model may not fit, so report the risk rather than a clean PASS.
        NoOpJson {
            status: CheckStatus::Warn,
            ngl: input.ngl,
            remote_share: decision.remote_share,
            detail: "single-node selected but the model does not fit locally and offload was not required; the load may fail".to_string(),
        }
    } else if matches!(decision.outcome, PlacementOutcome::SingleNode) {
        NoOpJson {
            status: CheckStatus::Pass,
            ngl: input.ngl,
            remote_share: decision.remote_share,
            detail: "single-node selected; distributed offload is not used, so -ngl is not a no-op for distribution".to_string(),
        }
    } else if usable_peers.is_empty() {
        NoOpJson {
            status: CheckStatus::Skip,
            ngl: input.ngl,
            remote_share: decision.remote_share,
            detail:
                "skipped: no usable peers, so there is no split to validate (peer check failed)"
                    .to_string(),
        }
    } else {
        // Reuse the W3a plan split when available; otherwise the policy split.
        let split_f32: Vec<f32> = plan_json
            .tensor_split
            .as_ref()
            .map(|shares| shares.iter().map(|share| *share as f32).collect())
            .or_else(|| decision.tensor_split.clone())
            .unwrap_or_else(|| vec![1.0]);
        let validation = rpc_cluster::validate_distributed_offload(input.ngl, &split_f32);
        let (status, detail) = match &validation {
            Ok(()) if input.ngl == 0 => (
                CheckStatus::Fail,
                "effective -ngl is 0 (CPU-only): no layers leave the coordinator, so this is not a distributed offload".to_string(),
            ),
            Ok(()) if !decision.planner_wants_remote => (
                CheckStatus::Fail,
                "the tensor-class planner routes no class remotely (local not tight or latency), so the split would offload nothing".to_string(),
            ),
            Ok(()) => (
                CheckStatus::Pass,
                format!(
                    "no-op check passed: -ngl {}, remote share {:.2}%, classes: {}",
                    input.ngl,
                    decision.remote_share.unwrap_or_default(),
                    if decision.remote_tensor_classes.is_empty() {
                        "aggregate split valid".to_string()
                    } else {
                        decision.remote_tensor_classes.join(",")
                    }
                ),
            ),
            Err(err) => (CheckStatus::Fail, format!("distributed offload is a no-op: {err}")),
        };
        NoOpJson {
            status,
            ngl: input.ngl,
            remote_share: decision.remote_share,
            detail,
        }
    };
    checks.push(DoctorCheck::new(
        "distributed",
        "no-op",
        no_op.status,
        no_op.detail.clone(),
        if no_op.status == CheckStatus::Fail {
            Some(
                "Set -ngl > 0 with layers on the coordinator and ensure the split has >=1% \
                 remote share; verify the tensor-class planner routes classes remotely \
                 (model does not fit locally and a peer has capacity)"
                    .to_string(),
            )
        } else {
            None
        },
    ));

    // ---- recommendation ----
    let recommendation = build_recommendation(
        input,
        &decision,
        &model_json,
        &plan_json,
        &no_op,
        &checks,
        &mut limitations,
    );

    DistributedDoctorReport {
        schema_version: POLICY_SCHEMA_VERSION,
        mode_requested,
        mode_settings,
        mode_resolved: resolved_mode,
        mode_explicit,
        model: model_json,
        peers: PeersJson {
            total: input.peers.len(),
            usable: usable_peers.len(),
            aggregate_vram_gb: input.peers.iter().map(|peer| peer.vram_gb).sum(),
            aggregate_system_memory_gb: input.peers.iter().map(|peer| peer.system_memory_gb).sum(),
            aggregate_usable_capacity_gb: input
                .peers
                .iter()
                .map(|peer| {
                    if peer.vram_gb > 0.0 {
                        peer.vram_gb as f64
                    } else {
                        peer.system_memory_gb as f64 * 0.9
                    }
                })
                .sum(),
            items: input
                .peers
                .iter()
                .map(|peer| PeerJson {
                    node_id: peer.node_id.clone(),
                    addr: peer.addr.clone(),
                    vram_gb: peer.vram_gb,
                    system_memory_gb: peer.system_memory_gb,
                    rpc_port: peer.rpc_port,
                    contribute_compute: peer.contribute_compute,
                    build_id_status: peer.build_id_status.clone(),
                    secret_status: peer.secret_status.clone(),
                    allowlist_status: peer.allowlist_status.clone(),
                    active: peer.active,
                    usable: peer.usable(allow_unknown),
                    excluded_reason: peer.exclusion_reason(allow_unknown),
                })
                .collect(),
        },
        tls_admission: TlsJson {
            enable_rpc_tls: input.tls.enable_rpc_tls,
            rpc_shared_secret_configured: input.tls.rpc_shared_secret_configured,
            rpc_require_admission: input.tls.rpc_require_admission,
            rpc_allowed_peers_empty: input.tls.rpc_allowed_peers_empty,
            rpc_allow_unknown_build_id: input.tls.rpc_allow_unknown_build_id,
            local_build_id: input.tls.local_build_id.clone(),
            local_rpc_port: input.tls.local_rpc_port,
            local_contributing_healthy: input.tls.local_contributing_healthy,
            status: tls_status,
            detail: tls_detail,
        },
        plan: plan_json,
        no_op,
        recommendation,
        limitations,
        checks,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_recommendation(
    input: &DistributedDoctorInput,
    decision: &PlacementDecision,
    model: &Option<ModelDoctorJson>,
    plan: &PlanJson,
    no_op: &NoOpJson,
    checks: &[DoctorCheck],
    limitations: &mut Vec<String>,
) -> RecommendationJson {
    let fail_checks: Vec<&DoctorCheck> = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Fail)
        .collect();
    let model_known = model.as_ref().map(|model| model.parsed).unwrap_or(false);

    let (action, reason, detail) = if model.is_none() {
        if matches!(decision.outcome, PlacementOutcome::Fail) {
            (
                "fail",
                "forced distribution cannot be satisfied".to_string(),
                decision.detail.clone(),
            )
        } else {
            (
                "cluster-readiness-only",
                "cluster readiness assessed; no model-specific placement".to_string(),
                "Pass --model <gguf> to get a split/fit recommendation for a specific model."
                    .to_string(),
            )
        }
    } else if !model_known {
        (
            "fail",
            "model metadata unavailable".to_string(),
            model
                .as_ref()
                .and_then(|model| model.error.clone())
                .unwrap_or_else(|| "the GGUF could not be parsed".to_string()),
        )
    } else if matches!(decision.outcome, PlacementOutcome::Fail) {
        ("fail", decision.reason.clone(), decision.detail.clone())
    } else if matches!(decision.outcome, PlacementOutcome::SingleNode) {
        if decision.model_fits_locally {
            (
                "single-node",
                "model fits locally; auto/legacy does not split a fitting model".to_string(),
                decision.detail.clone(),
            )
        } else if decision.reason == "mode-off" {
            (
                "fail",
                "mode=off but the model does not fit locally".to_string(),
                decision.detail.clone(),
            )
        } else {
            (
                "fail",
                "single-node selected but the model does not fit locally".to_string(),
                decision.detail.clone(),
            )
        }
    } else {
        (
            "distributed",
            decision.reason.clone(),
            decision.detail.clone(),
        )
    };

    let blocking_fail = if action == "fail" {
        None
    } else {
        fail_checks.iter().find(|check| {
            check.name == "tls-admission"
                || check.name == "no-op"
                || (check.name == "peer-discovery"
                    && matches!(decision.mode, DistributionMode::Forced))
        })
    };
    let (action, reason, detail) = match blocking_fail {
        Some(check) => (
            "fail",
            format!("blocking check failed: {}", check.name),
            format!("{detail} [blocking: {}]", check.detail),
        ),
        None => (action, reason, detail),
    };

    let mut commands: Vec<String> = Vec::new();
    if let Some(model) = model {
        if model.parsed {
            commands.push(format!(
                "ghost-link tune --model {} --ctx {} --runs 2",
                shell_quote(&model.path),
                input.ctx_tokens
            ));
            if plan.available {
                if let Some(example) = plan.example_command.clone() {
                    if !commands.iter().any(|command| command == &example) {
                        commands.push(example);
                    }
                }
            }
        }
    }
    if action == "fail" {
        for check in &fail_checks {
            if let Some(fix) = &check.fix {
                if !commands.iter().any(|command| command == fix) {
                    commands.push(fix.clone());
                }
            }
        }
    }

    let mut detail = detail;
    if no_op.status == CheckStatus::Fail {
        detail.push_str(&format!(" [no-op: {}]", no_op.detail));
    }
    if let Some(error) = model.as_ref().and_then(|model| model.error.clone()) {
        detail.push_str(&format!(" [model: {error}]"));
    }
    if limitations.is_empty() && action != "fail" {
        limitations.push(
            "no throughput/latency measurement was performed; treat the recommendation as a placement choice, not a benchmark".to_string(),
        );
    }

    RecommendationJson {
        action,
        reason,
        detail,
        commands,
    }
}

fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | ':' | '=' | ','))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

// ---------------------------------------------------------------- tests

/// Builds the load-path decision from effective settings/peers. This is the
/// single entry point used by `handle_gui_model_load` so the precedence rules
/// and fail-closed behavior are unit-tested against the same code the runtime
/// calls (explicit `off` beats `require_cluster_offload`, `auto` keeps a
/// fitting model single-node, `forced` fails closed on a no-op).
#[allow(clippy::too_many_arguments)] // mirrors the load path's settings/peers fields
pub fn decide_load_policy(
    mode: DistributionMode,
    distributed_inference: bool,
    require_cluster_offload: bool,
    model_size_gb: f32,
    local_vram_gb: f32,
    local_system_memory_gb: f32,
    ctx_tokens: u32,
    ngl: i32,
    peers: Vec<PlacementPeer>,
) -> PlacementDecision {
    let input = PlacementInput {
        mode: Some(mode),
        distributed_inference,
        require_cluster_offload,
        model_size_gb,
        local_vram_gb,
        local_system_memory_gb,
        ctx_tokens,
        ngl,
        peers,
    };
    decide_placement(&input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn peer(id: &str, vram_gb: f32, ram_gb: f32) -> PlacementPeer {
        PlacementPeer {
            node_id: id.to_string(),
            vram_gb,
            system_memory_gb: ram_gb,
            rpc_port: Some(50052),
            build_ok: true,
            admitted: true,
        }
    }

    fn input(
        mode: Option<DistributionMode>,
        model_gb: f32,
        vram_gb: f32,
        peers: Vec<PlacementPeer>,
    ) -> PlacementInput {
        PlacementInput {
            mode,
            distributed_inference: false,
            require_cluster_offload: false,
            model_size_gb: model_gb,
            local_vram_gb: vram_gb,
            local_system_memory_gb: 32.0,
            ctx_tokens: 4096,
            ngl: 30,
            peers,
        }
    }

    fn doctor_peer(id: &str, vram_gb: f32, ram_gb: f32, build_status: &str) -> DoctorPeer {
        DoctorPeer {
            node_id: id.to_string(),
            addr: Some("127.0.0.1:50052".to_string()),
            vram_gb,
            system_memory_gb: ram_gb,
            rpc_port: Some(50052),
            build_id_status: build_status.to_string(),
            secret_status: "n/a".to_string(),
            allowlist_status: "n/a".to_string(),
            active: true,
            contribute_compute: true,
            excluded_reason: None,
        }
    }

    fn doctor_input(
        mode: Option<DistributionMode>,
        settings_mode: Option<DistributionMode>,
        model: Option<ModelDoctorInput>,
        peers: Vec<DoctorPeer>,
        ngl: i32,
    ) -> DistributedDoctorInput {
        DistributedDoctorInput {
            mode,
            settings_mode,
            distributed_inference: false,
            require_cluster_offload: false,
            ngl,
            ctx_tokens: 4096,
            kv_dtype: KvDtype::F16,
            model,
            local_vram_gb: 24.0,
            local_system_memory_gb: 64.0,
            peers,
            tls: TlsDoctorInput {
                enable_rpc_tls: false,
                rpc_shared_secret_configured: false,
                rpc_require_admission: true,
                rpc_allowed_peers_empty: true,
                rpc_allow_unknown_build_id: false,
                local_build_id: Some("local-build".to_string()),
                local_rpc_port: None,
                local_contributing_healthy: None,
            },
            backend_reachable: false,
            notes: Vec::new(),
        }
    }

    /// Synthetic model metadata for doctor logic tests: no GGUF file is read
    /// (the plan build is skipped for overrides), so tests stay fast and do
    /// not depend on fixture parsing. The CLI path always sets None.
    fn synthetic_model(size_gb: f32, n_layer: u32) -> ModelDoctorInput {
        let path = std::env::temp_dir().join(format!(
            "ghostlink-synthetic-{}-{}.gguf",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let path_str = path.display().to_string();
        ModelDoctorInput {
            path,
            size_gb,
            parsed_override: Some(placement_plan::ModelInfo {
                path: path_str,
                file_bytes: (size_gb * 1024.0 * 1024.0 * 1024.0) as u64,
                file_gb: size_gb as f64,
                arch: "llama".to_string(),
                n_layer,
                n_embd: 64,
                n_head: 4,
                n_head_kv: 2,
                head_dim: 16,
                head_dim_derived: false,
                ctx_default: 2048,
                ctx_from_metadata: true,
                quant: "Q4_K".to_string(),
                tensor_count: 0,
                kv_bytes_per_token: 0.0,
                weight_bytes_per_layer: 0,
            }),
        }
    }

    fn tiny_model() -> ModelDoctorInput {
        synthetic_model(0.001, 8)
    }

    #[test]
    fn distribution_mode_parses_and_rejects_typos() {
        assert_eq!(
            DistributionMode::parse("off").unwrap(),
            DistributionMode::Off
        );
        assert_eq!(
            DistributionMode::parse(" AUTO ").unwrap(),
            DistributionMode::Auto
        );
        assert_eq!(
            DistributionMode::parse("forced").unwrap(),
            DistributionMode::Forced
        );
        assert!(DistributionMode::parse("force").is_err());
        assert!(DistributionMode::parse("").is_err());
    }

    #[test]
    fn auto_fits_model_is_single_node_and_does_not_guess_split_speed() {
        let decision = decide_placement(&input(
            Some(DistributionMode::Auto),
            8.0,
            24.0,
            vec![peer("remote-a", 24.0, 64.0)],
        ));
        assert_eq!(decision.outcome, PlacementOutcome::SingleNode);
        assert_eq!(decision.reason, "fits-local");
        assert!(decision.model_fits_locally);
        assert!(!decision.offload_used);
        // A valid split exists, but auto must not use it for a fitting model.
        assert!(decision.tensor_split.is_some());
        assert!(decision.offload_valid);
        assert_eq!(decision.usable_peer_ids, vec!["remote-a"]);
    }

    #[test]
    fn auto_infeasible_model_is_distributed() {
        let decision = decide_placement(&input(
            Some(DistributionMode::Auto),
            20.0,
            16.0,
            vec![peer("remote-a", 24.0, 64.0), peer("remote-b", 24.0, 64.0)],
        ));
        assert_eq!(decision.outcome, PlacementOutcome::Distributed);
        assert_eq!(decision.reason, "auto-split-required");
        assert!(decision.offload_used);
        assert!(decision.offload_valid);
        assert!(decision.planner_wants_remote);
        assert!(decision.remote_share.unwrap() > 0.0);
        assert_eq!(decision.usable_peer_ids.len(), 2);
    }

    #[test]
    fn forced_with_no_peers_fails_closed() {
        let decision = decide_placement(&input(Some(DistributionMode::Forced), 8.0, 24.0, vec![]));
        assert_eq!(decision.outcome, PlacementOutcome::Fail);
        assert_eq!(decision.reason, "forced-no-peers");
    }

    #[test]
    fn forced_with_ngl_zero_fails_closed() {
        let mut placement = input(
            Some(DistributionMode::Forced),
            20.0,
            16.0,
            vec![peer("remote-a", 24.0, 64.0)],
        );
        placement.ngl = 0;
        let decision = decide_placement(&placement);
        assert_eq!(decision.outcome, PlacementOutcome::Fail);
        assert_eq!(decision.reason, "forced-no-offload");
        assert!(decision
            .offload_error
            .as_deref()
            .unwrap_or("")
            .contains("-ngl is 0"));
    }

    #[test]
    fn forced_with_tiny_remote_share_fails_closed() {
        let placement = input(
            Some(DistributionMode::Forced),
            20.0,
            100.0,
            vec![peer("tiny", 0.001, 0.001)],
        );
        let decision = decide_placement(&placement);
        assert_eq!(decision.outcome, PlacementOutcome::Fail);
        assert_eq!(decision.reason, "forced-no-offload");
    }

    #[test]
    fn auto_require_offload_distributes_a_fitting_model() {
        let mut placement = input(
            Some(DistributionMode::Auto),
            8.0,
            24.0,
            vec![peer("remote-a", 24.0, 64.0)],
        );
        placement.require_cluster_offload = true;
        let decision = decide_placement(&placement);
        assert_eq!(decision.outcome, PlacementOutcome::Distributed);
        assert_eq!(decision.reason, "auto-required-split");
    }

    #[test]
    fn off_wins_over_require_offload_and_records_it() {
        let mut placement = input(Some(DistributionMode::Off), 8.0, 24.0, vec![]);
        placement.require_cluster_offload = true;
        let decision = decide_placement(&placement);
        assert_eq!(decision.outcome, PlacementOutcome::SingleNode);
        assert_eq!(decision.reason, "mode-off");
        assert!(decision
            .ignored_settings
            .contains(&"require_cluster_offload".to_string()));
        assert!(decision
            .notes
            .iter()
            .any(|note| note.contains("require_cluster_offload is ignored")));
    }

    #[test]
    fn absent_mode_preserves_legacy_semantics() {
        let disabled =
            decide_placement(&input(None, 8.0, 24.0, vec![peer("remote-a", 24.0, 64.0)]));
        assert_eq!(disabled.outcome, PlacementOutcome::SingleNode);
        assert_eq!(disabled.reason, "legacy-disabled");

        let fits_input = input(None, 8.0, 24.0, vec![peer("remote-a", 24.0, 64.0)]);
        let fits = decide_placement(&fits_input);
        assert_eq!(fits.outcome, PlacementOutcome::SingleNode);
        assert_eq!(fits.reason, "legacy-disabled");

        let mut fits_distributed = input(None, 8.0, 24.0, vec![peer("remote-a", 24.0, 64.0)]);
        fits_distributed.distributed_inference = true;
        let fits_distributed = decide_placement(&fits_distributed);
        assert_eq!(fits_distributed.outcome, PlacementOutcome::SingleNode);
        assert_eq!(fits_distributed.reason, "legacy-fit-auto-disable");

        let mut split_input = input(None, 20.0, 16.0, vec![peer("remote-a", 24.0, 64.0)]);
        split_input.distributed_inference = true;
        let split = decide_placement(&split_input);
        assert_eq!(split.outcome, PlacementOutcome::Distributed);
        assert_eq!(split.reason, "legacy-split");

        let mut required_input = input(None, 20.0, 16.0, vec![peer("remote-a", 24.0, 64.0)]);
        required_input.distributed_inference = true;
        required_input.require_cluster_offload = true;
        let required = decide_placement(&required_input);
        assert_eq!(required.outcome, PlacementOutcome::Distributed);
        assert_eq!(required.reason, "legacy-split-required");

        let mut stranded_input = input(None, 20.0, 16.0, vec![]);
        stranded_input.distributed_inference = true;
        stranded_input.require_cluster_offload = true;
        let stranded = decide_placement(&stranded_input);
        assert_eq!(stranded.outcome, PlacementOutcome::Fail);
        assert_eq!(stranded.reason, "legacy-no-peers");
    }

    #[test]
    fn legacy_require_offload_invalid_split_fails_closed() {
        let mut placement = input(None, 200.0, 100.0, vec![peer("tiny", 0.001, 0.001)]);
        placement.distributed_inference = true;
        placement.require_cluster_offload = true;
        let decision = decide_placement(&placement);
        assert_eq!(decision.outcome, PlacementOutcome::Fail);
        assert_eq!(decision.reason, "legacy-no-offload");
    }

    #[test]
    fn load_policy_explicit_off_beats_require_offload() {
        // Explicit off wins over require_cluster_offload: an infeasible model
        // must fail closed as off-infeasible, not silently distribute.
        let decision = decide_load_policy(
            DistributionMode::Off,
            true,
            true,
            20.0,
            8.0,
            32.0,
            2048,
            30,
            vec![peer("remote", 24.0, 64.0)],
        );
        assert_eq!(decision.outcome, PlacementOutcome::SingleNode);
        assert!(
            decision.reason.contains("off"),
            "reason: {}",
            decision.reason
        );
    }

    #[test]
    fn load_policy_auto_keeps_fitting_model_single_node() {
        // auto never splits a fitting model, even with require_cluster_offload.
        let decision = decide_load_policy(
            DistributionMode::Auto,
            true,
            false,
            8.0,
            24.0,
            64.0,
            2048,
            30,
            vec![peer("remote", 24.0, 64.0)],
        );
        assert_eq!(decision.outcome, PlacementOutcome::SingleNode);
        assert!(
            decision.reason.contains("fit") || decision.reason.contains("single"),
            "reason: {}",
            decision.reason
        );
    }

    #[test]
    fn load_policy_forced_no_offload_fails_closed() {
        // forced + -ngl 0 must fail closed, not fall back to single-node.
        let decision = decide_load_policy(
            DistributionMode::Forced,
            true,
            true,
            20.0,
            8.0,
            32.0,
            2048,
            0,
            vec![peer("remote", 24.0, 64.0)],
        );
        assert_eq!(decision.outcome, PlacementOutcome::Fail);
        assert_eq!(decision.reason, "forced-no-offload");
    }

    #[test]
    fn legacy_not_required_invalid_split_falls_back_single_node() {
        let mut placement = input(None, 200.0, 100.0, vec![peer("tiny", 0.001, 0.001)]);
        placement.distributed_inference = true;
        let decision = decide_placement(&placement);
        assert_eq!(decision.outcome, PlacementOutcome::SingleNode);
        assert_eq!(decision.reason, "legacy-offload-invalid-fallback");
    }

    #[test]
    fn decision_json_is_stable_and_includes_reason() {
        let decision = decide_placement(&input(
            Some(DistributionMode::Auto),
            20.0,
            16.0,
            vec![peer("remote-a", 24.0, 64.0)],
        ));
        let json: serde_json::Value =
            serde_json::from_str(&decision.to_json().to_string()).expect("valid json");
        assert_eq!(json["mode"], "auto");
        assert_eq!(json["mode_explicit"], true);
        assert_eq!(json["outcome"], "distributed");
        assert_eq!(json["reason"], "auto-split-required");
        assert_eq!(json["offload"]["used"], true);
        assert_eq!(json["offload"]["valid"], true);
    }

    // ---- doctor fixtures ----

    #[test]
    fn doctor_no_model_reports_readiness_and_requires_model_for_plan() {
        let report = run_distributed_doctor(&doctor_input(
            None,
            None,
            None,
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            30,
        ));
        assert_eq!(report.recommendation.action, "cluster-readiness-only");
        assert!(report
            .limitations
            .iter()
            .any(|limit| limit.contains("--model")));
        assert!(report
            .checks
            .iter()
            .any(|check| check.name == "split-plan" && check.status == CheckStatus::Skip));
        assert!(report
            .checks
            .iter()
            .any(|check| check.name == "no-op" && check.status == CheckStatus::Skip));
        let peer = report
            .checks
            .iter()
            .find(|check| check.name == "peer-discovery")
            .unwrap();
        assert_eq!(peer.status, CheckStatus::Pass);
    }

    #[test]
    fn doctor_forced_without_peers_fails() {
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Forced),
            None,
            Some(tiny_model()),
            vec![],
            30,
        ));
        assert_eq!(report.recommendation.action, "fail");
        let peer = report
            .checks
            .iter()
            .find(|check| check.name == "peer-discovery")
            .unwrap();
        assert_eq!(peer.status, CheckStatus::Fail);
        assert!(peer.detail.contains("no peers discovered"));
    }

    #[test]
    fn doctor_build_mismatch_fails_forced() {
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Forced),
            None,
            Some(tiny_model()),
            vec![doctor_peer("remote-bad", 24.0, 64.0, "mismatch")],
            30,
        ));
        assert_eq!(report.recommendation.action, "fail");
        let peer = report
            .checks
            .iter()
            .find(|check| check.name == "peer-discovery")
            .unwrap();
        assert_eq!(peer.status, CheckStatus::Fail);
        assert!(peer.detail.contains("remote-bad"));
    }

    #[test]
    fn doctor_build_mismatch_warns_when_another_peer_is_usable() {
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Forced),
            None,
            Some(tiny_model()),
            vec![
                doctor_peer("remote-good", 24.0, 64.0, "match"),
                doctor_peer("remote-bad", 24.0, 64.0, "mismatch"),
            ],
            30,
        ));
        assert_eq!(report.recommendation.action, "distributed");
        let peer = report
            .checks
            .iter()
            .find(|check| check.name == "peer-discovery")
            .unwrap();
        assert_eq!(peer.status, CheckStatus::Pass);
        assert!(peer.detail.contains("remote-bad"));
    }

    #[test]
    fn doctor_tls_missing_fails() {
        let mut input = doctor_input(
            Some(DistributionMode::Auto),
            None,
            Some(tiny_model()),
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            30,
        );
        input.tls.enable_rpc_tls = true;
        input.tls.rpc_shared_secret_configured = false;
        input.model = Some(synthetic_model(24.0, 8));
        let report = run_distributed_doctor(&input);
        assert_eq!(report.recommendation.action, "fail");
        let tls = report
            .checks
            .iter()
            .find(|check| check.name == "tls-admission")
            .unwrap();
        assert_eq!(tls.status, CheckStatus::Fail);
        assert!(report.fail_count() >= 1);
    }

    #[test]
    fn doctor_ngl_zero_fails_noop() {
        // 24 GiB model, 24 GiB local: infeasible locally, feasible distributed,
        // but -ngl 0 makes the offload a no-op.
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Auto),
            None,
            Some(synthetic_model(24.0, 8)),
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            0,
        ));
        assert_eq!(report.recommendation.action, "fail");
        let no_op = report
            .checks
            .iter()
            .find(|check| check.name == "no-op")
            .unwrap();
        assert_eq!(no_op.status, CheckStatus::Fail);
        assert!(no_op.detail.contains("-ngl is 0"));
        assert_eq!(report.no_op.status, CheckStatus::Fail);
    }

    #[test]
    fn doctor_auto_fit_with_peers_recommends_single_node() {
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Auto),
            None,
            Some(synthetic_model(8.0, 8)),
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            30,
        ));
        assert_eq!(report.recommendation.action, "single-node");
        assert_eq!(report.no_op.status, CheckStatus::Pass);
        // Synthetic metadata: the W3a plan build is skipped (it needs a real
        // GGUF); the decision and no-op checks still prove single-node.
        assert!(!report.plan.available);
        assert!(report
            .checks
            .iter()
            .any(|check| { check.name == "split-plan" && check.status == CheckStatus::Skip }));
    }

    #[test]
    fn doctor_auto_infeasible_recommends_distributed_with_w3a_plan() {
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Auto),
            None,
            Some(synthetic_model(24.0, 8)),
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            30,
        ));
        assert_eq!(report.recommendation.action, "distributed");
        assert_eq!(report.peers.usable, 1);
        assert_eq!(report.no_op.status, CheckStatus::Pass);
        assert!(report.recommendation.detail.contains("peer(s)"));
        let json = report.to_json();
        assert_eq!(json["recommendation"]["action"], "distributed");
    }

    #[test]
    fn doctor_off_with_infeasible_model_fails_with_clear_reason() {
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Off),
            None,
            Some(synthetic_model(24.0, 8)),
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            30,
        ));
        assert_eq!(report.recommendation.action, "fail");
        assert!(report.recommendation.reason.contains("mode=off"));
    }

    #[test]
    fn doctor_cli_mode_overrides_settings() {
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Off),
            Some(DistributionMode::Forced),
            Some(tiny_model()),
            vec![],
            30,
        ));
        assert_eq!(report.mode_resolved, DistributionMode::Off);
        assert!(report.mode_explicit);
        // CLI off wins: the forced no-peer failure is not reported; the tiny
        // model fits locally, so the recommendation is single-node.
        assert_eq!(report.recommendation.action, "single-node");
    }

    #[test]
    fn doctor_settings_mode_used_without_cli_override() {
        let report = run_distributed_doctor(&doctor_input(
            None,
            Some(DistributionMode::Forced),
            Some(tiny_model()),
            vec![],
            30,
        ));
        assert_eq!(report.mode_resolved, DistributionMode::Forced);
        assert!(report.mode_explicit);
        assert_eq!(report.recommendation.action, "fail");
    }

    #[test]
    fn doctor_model_parse_failure_fails_closed() {
        let path = std::env::temp_dir().join(format!(
            "ghostlink-policy-test-bad-{}.gguf",
            std::process::id()
        ));
        std::fs::write(&path, b"NOTGGUF").expect("write bad fixture");
        let report = run_distributed_doctor(&doctor_input(
            Some(DistributionMode::Auto),
            None,
            Some(ModelDoctorInput {
                path: path.clone(),
                size_gb: 1.0,
                parsed_override: None,
            }),
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            30,
        ));
        assert_eq!(report.recommendation.action, "fail");
        assert!(report
            .checks
            .iter()
            .any(|check| check.name == "split-plan" && check.status == CheckStatus::Fail));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn doctor_legacy_default_does_not_distribute_a_fitting_model() {
        let input = doctor_input(
            None,
            None,
            Some(synthetic_model(8.0, 8)),
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            30,
        );
        let report = run_distributed_doctor(&input);
        assert_eq!(report.mode_resolved, DistributionMode::Auto);
        assert!(!report.mode_explicit);
        assert_eq!(report.recommendation.action, "single-node");
    }

    #[test]
    fn doctor_legacy_required_distributes_when_infeasible() {
        let mut input = doctor_input(
            None,
            None,
            Some(synthetic_model(24.0, 8)),
            vec![doctor_peer("remote-a", 24.0, 64.0, "match")],
            30,
        );
        input.distributed_inference = true;
        input.require_cluster_offload = true;
        let report = run_distributed_doctor(&input);
        assert_eq!(report.recommendation.action, "distributed");
        assert!(!report.mode_explicit);
    }
}
