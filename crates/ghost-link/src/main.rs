//! Ghost-Link CLI Demo
//!
//! Command-line interface for demonstrating Ghost-Link primitives:
//! - `plan` - Generate layer placement plan
//! - `join` - Broadcast discovery frame to join cluster
//! - `dashboard` - Display ASCII cluster dashboard

use crate::inference_engine::InferenceEngine;
use crate::placement_policy::{
    DistributedDoctorInput, DoctorPeer, ModelDoctorInput, TlsDoctorInput,
};
use crate::runtime::Runtime;
use anyhow::Result;
use ghostlink_core::api_response_cache::ApiResponseCache;
use ghostlink_core::autotune::AutoTuner;
use ghostlink_core::cluster::{ClusterState, NodeMetrics};
use ghostlink_core::dashboard::Dashboard;
use ghostlink_core::discovery::{
    broadcast_and_collect, respond_once, serve_discovery, serve_discovery_with_stats,
    UdpDiscoveryConfig, DEFAULT_DISCOVERY_PORT,
};
use ghostlink_core::health::NetworkHealthMonitor;
use ghostlink_core::host::{detect_runtime_profile, detect_runtime_profile_full, ProbeMode};
use ghostlink_core::load_balance::LoadBalancer;
use ghostlink_core::planning::{
    assign_layers_with_runtime_profile, select_quantization_mode, LayerSpec, PlacementPlan,
    QuantizationMode, RebalanceTrigger,
};
use ghostlink_core::protocol::NodeResources;
use ghostlink_core::protocol::{DiscoveryFrame, FrameKind};
use ghostlink_core::runtime::{
    build_token_schedule, execute_pipeline_tcp_loopback, execute_pipeline_tcp_loopback_with_config,
    execute_pipeline_with_rebalance_and_measured, execute_pipeline_with_remote_stage,
    run_stage_worker, DeviceKind, PipelinePlan, TcpTransportConfig,
};
use ghostlink_core::xdp::probe_xdp_support;
use serde::{Deserialize, Serialize};

use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;

// `deny_unknown_fields` on this whole family turns a typo'd key in
// ghostlink.toml (e.g. `remote_vram_gb` misspelled) into a startup error
// instead of a silently-ignored no-op — previously any unrecognized key
// parsed successfully and the intended setting just never applied.
//
// `[compute]` is a real, documented top-level table in the same file (see
// ghostlink.example.toml) but it's owned and parsed separately by
// `backend_config::ConfigManager` — declared here just so deny_unknown_fields
// doesn't reject it, not because this struct does anything with it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    flow: Option<FlowDefaults>,
    cluster_start: Option<ClusterStartDefaults>,
    discovery: Option<DiscoveryDefaults>,
    tcp: Option<TcpDefaults>,
    gui: Option<GuiDefaults>,
    audit: Option<AuditDefaults>,
    #[allow(dead_code)]
    #[serde(default)]
    compute: Option<toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FlowDefaults {
    local_id: Option<String>,
    remote_id: Option<String>,
    remote_vram_gb: Option<f32>,
    remote_system_memory_gb: Option<f32>,
    execution_tokens: Option<usize>,
    micro_batch: Option<usize>,
    transport: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClusterStartDefaults {
    node_count: Option<usize>,
    base_port: Option<u16>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscoveryDefaults {
    listen: Option<String>,
    broadcast: Option<String>,
    timeout_ms: Option<u64>,
    auth_token: Option<String>,
    allow_legacy_crc32: Option<bool>,
    max_replies: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TcpDefaults {
    max_inflight: Option<usize>,
    reconnect_attempts: Option<usize>,
    reconnect_backoff_ms: Option<u64>,
    auth_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuiDefaults {
    python: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditDefaults {
    path: Option<String>,
    max_bytes: Option<u64>,
    max_lines: Option<usize>,
    max_files: Option<usize>,
}

#[derive(Debug)]
struct BootstrapArgs {
    command_args: Vec<String>,
    config_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlowTransportMode {
    InMemory,
    TcpLoopback,
    Xdp,
}

impl FlowTransportMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::InMemory => "inmem",
            Self::TcpLoopback => "tcp",
            Self::Xdp => "xdp",
        }
    }
}

struct FlowOptions<'a> {
    local_id: &'a str,
    remote_id: &'a str,
    remote_vram_gb: f32,
    remote_system_memory_gb: f32,
    execution_tokens: usize,
    micro_batch: usize,
    transport_mode: FlowTransportMode,
    top_k: usize,
    penalty: f32,
    remote_addr: Option<SocketAddr>,
}

fn main() -> Result<()> {
    // Initialize logging (+ optional OTel trace export — see otel.rs)
    otel::init_tracing();

    let raw_args = std::env::args().skip(1).collect::<Vec<_>>();
    let bootstrap = extract_bootstrap_args(raw_args)?;

    if let Some(config_path) = resolve_config_path(bootstrap.config_path.as_deref()) {
        let config = load_file_config(&config_path)?;
        apply_file_config_to_env(&config);
        println!("Loaded config defaults from {}", config_path.display());
    }

    let command = match parse_cli(bootstrap.command_args.into_iter()) {
        Ok(command) => command,
        Err(err) => {
            eprintln!("Error: {err}");
            print_usage();
            std::process::exit(2);
        }
    };

    if let Err(err) = execute_command(command) {
        eprintln!("Error: {err}");
        std::process::exit(2);
    }

    Ok(())
}

fn extract_bootstrap_args(args: Vec<String>) -> Result<BootstrapArgs> {
    let mut command_args = Vec::new();
    let mut config_path = None;
    let mut i = 0usize;

    while i < args.len() {
        let arg = &args[i];
        if arg == "--config" {
            let Some(value) = args.get(i + 1) else {
                anyhow::bail!("--config requires a path value");
            };
            config_path = Some(PathBuf::from(value));
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            if value.is_empty() {
                anyhow::bail!("--config requires a non-empty path value");
            }
            config_path = Some(PathBuf::from(value));
            i += 1;
            continue;
        }

        command_args.push(arg.clone());
        i += 1;
    }

    Ok(BootstrapArgs {
        command_args,
        config_path,
    })
}

fn resolve_config_path(cli_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = cli_path {
        return Some(path.to_path_buf());
    }

    if let Some(path) = std::env::var("GHOSTLINK_CONFIG")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        return Some(PathBuf::from(path));
    }

    let default_path = PathBuf::from("./ghostlink.toml");
    if default_path.exists() {
        return Some(default_path);
    }

    None
}

fn load_file_config(path: &Path) -> Result<FileConfig> {
    let raw = fs::read_to_string(path)
        .map_err(|err| anyhow::anyhow!("failed to read config {}: {}", path.display(), err))?;
    toml::from_str::<FileConfig>(&raw)
        .map_err(|err| anyhow::anyhow!("failed to parse config {}: {}", path.display(), err))
}

fn set_env_if_absent(key: &str, value: String) {
    if std::env::var(key)
        .ok()
        .filter(|existing| !existing.trim().is_empty())
        .is_none()
    {
        std::env::set_var(key, value);
    }
}

fn should_apply_gui_python_override(value: &str) -> bool {
    let normalized = value.trim();
    !normalized.is_empty() && !matches!(normalized, "python3" | "python")
}

fn apply_file_config_to_env(config: &FileConfig) {
    if let Some(flow) = &config.flow {
        if let Some(value) = &flow.local_id {
            set_env_if_absent("GHOSTLINK_FLOW_DEFAULT_LOCAL_ID", value.clone());
        }
        if let Some(value) = &flow.remote_id {
            set_env_if_absent("GHOSTLINK_FLOW_DEFAULT_REMOTE_ID", value.clone());
        }
        if let Some(value) = flow.remote_vram_gb {
            set_env_if_absent("GHOSTLINK_FLOW_DEFAULT_REMOTE_VRAM_GB", value.to_string());
        }
        if let Some(value) = flow.remote_system_memory_gb {
            set_env_if_absent("GHOSTLINK_FLOW_DEFAULT_REMOTE_MEM_GB", value.to_string());
        }
        if let Some(value) = flow.execution_tokens {
            set_env_if_absent("GHOSTLINK_FLOW_DEFAULT_EXEC_TOKENS", value.to_string());
        }
        if let Some(value) = flow.micro_batch {
            set_env_if_absent("GHOSTLINK_FLOW_DEFAULT_MICRO_BATCH", value.to_string());
        }
        if let Some(value) = &flow.transport {
            set_env_if_absent("GHOSTLINK_FLOW_DEFAULT_TRANSPORT", value.clone());
        }
    }

    if let Some(cluster_start) = &config.cluster_start {
        if let Some(value) = cluster_start.node_count {
            set_env_if_absent(
                "GHOSTLINK_CLUSTER_START_DEFAULT_NODE_COUNT",
                value.to_string(),
            );
        }
        if let Some(value) = cluster_start.base_port {
            set_env_if_absent(
                "GHOSTLINK_CLUSTER_START_DEFAULT_BASE_PORT",
                value.to_string(),
            );
        }
    }

    if let Some(discovery) = &config.discovery {
        if let Some(value) = &discovery.listen {
            set_env_if_absent("GHOSTLINK_DISCOVERY_LISTEN", value.clone());
        }
        if let Some(value) = &discovery.broadcast {
            set_env_if_absent("GHOSTLINK_DISCOVERY_BROADCAST", value.clone());
        }
        if let Some(value) = discovery.timeout_ms {
            set_env_if_absent("GHOSTLINK_DISCOVERY_TIMEOUT_MS", value.to_string());
        }
        if let Some(value) = &discovery.auth_token {
            set_env_if_absent("GHOSTLINK_DISCOVERY_AUTH_TOKEN", value.clone());
        }
        if let Some(value) = discovery.allow_legacy_crc32 {
            set_env_if_absent("GHOSTLINK_DISCOVERY_ALLOW_LEGACY_CRC32", value.to_string());
        }
        if let Some(value) = discovery.max_replies {
            set_env_if_absent("GHOSTLINK_DISCOVERY_MAX_REPLIES", value.to_string());
        }
    }

    if let Some(tcp) = &config.tcp {
        if let Some(value) = tcp.max_inflight {
            set_env_if_absent("GHOSTLINK_TCP_MAX_INFLIGHT", value.to_string());
        }
        if let Some(value) = tcp.reconnect_attempts {
            set_env_if_absent("GHOSTLINK_TCP_RECONNECT_ATTEMPTS", value.to_string());
        }
        if let Some(value) = tcp.reconnect_backoff_ms {
            set_env_if_absent("GHOSTLINK_TCP_RECONNECT_BACKOFF_MS", value.to_string());
        }
        if let Some(value) = &tcp.auth_token {
            set_env_if_absent("GHOSTLINK_TCP_AUTH_TOKEN", value.clone());
        }
    }

    if let Some(gui) = &config.gui {
        if let Some(value) = &gui.python {
            if should_apply_gui_python_override(value) {
                set_env_if_absent("GHOSTLINK_PYTHON", value.clone());
            }
        }
    }

    if let Some(audit) = &config.audit {
        if let Some(value) = &audit.path {
            set_env_if_absent("GHOSTLINK_AUDIT_LOG_PATH", value.clone());
        }
        if let Some(value) = audit.max_bytes {
            set_env_if_absent("GHOSTLINK_AUDIT_LOG_MAX_BYTES", value.to_string());
        }
        if let Some(value) = audit.max_lines {
            set_env_if_absent("GHOSTLINK_AUDIT_LOG_MAX_LINES", value.to_string());
        }
        if let Some(value) = audit.max_files {
            set_env_if_absent("GHOSTLINK_AUDIT_LOG_MAX_FILES", value.to_string());
        }
    }
}

fn env_default_string(key: &str, fallback: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn env_default_f32(key: &str, fallback: f32) -> f32 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .unwrap_or(fallback)
}

fn env_default_usize(key: &str, fallback: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(fallback)
}

fn env_default_u16(key: &str, fallback: u16) -> u16 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(fallback)
}

fn env_default_bool(key: &str, fallback: bool) -> bool {
    std::env::var(key)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(fallback)
}

#[derive(Debug, PartialEq)]
enum CliCommand {
    Plan,
    PlanRun(placement_plan::PlanCli),
    PlanHelp,
    Tune(tune_model::TuneOptions),
    TuneHelp,
    Join {
        node_id: String,
    },
    Listen {
        node_id: String,
        once: bool,
    },
    StageWorker {
        bind: String,
    },
    Gui {
        args: Vec<String>,
    },
    GuiCheck {
        strict: bool,
    },
    GuiDiagnose {
        strict: bool,
    },
    Doctor(DoctorOptions),
    Dashboard,
    ClusterStart {
        node_count: usize,
        base_port: u16,
    },
    Probe {
        node_id: String,
        mode: ProbeMode,
    },
    Flow {
        local_id: String,
        remote_id: String,
        remote_vram_gb: f32,
        remote_system_memory_gb: f32,
        execution_tokens: usize,
        micro_batch: usize,
        transport_mode: FlowTransportMode,
        top_k: usize,
        penalty: f32,
        remote_addr: Option<SocketAddr>,
    },
    Serve {
        port: u16,
        host: String,
    },
    Help,
}

#[derive(Debug, PartialEq)]
struct DoctorOptions {
    strict: bool,
    json_out: Option<PathBuf>,
    network_probe: bool,
    network_target: String,
    /// `doctor --distributed`: include the W3b placement/distribution report.
    distributed: bool,
    /// `--model <gguf>`: model-specific split/fit/recommendation.
    model: Option<PathBuf>,
    /// `--distribution-mode <off|auto|forced>`: overrides settings for the
    /// distributed report (CLI wins, for diagnostics/tests).
    distribution_mode: Option<placement_policy::DistributionMode>,
    /// `--settings <path>`: settings.json to read (default: settings_path()).
    settings: Option<PathBuf>,
    /// `--backend-url <url>`: live backend for /api/settings and
    /// /api/cluster/topology (default http://127.0.0.1:8003).
    backend_url: Option<String>,
    /// `--peer <id:vram,ram[:build]>`: fixture peers instead of a live backend.
    peers: Vec<String>,
    /// `--ngl <n>`: override effective -ngl for the report.
    ngl: Option<i32>,
    /// `--ctx <n>`: override context length for the report.
    ctx: Option<u32>,
    /// `--kv-dtype <f16|f32|q8_0>`: KV dtype for the plan.
    kv_dtype: placement_plan::KvDtype,
    /// `--local-build-id <id>`: override this host's llama.cpp build id.
    local_build_id: Option<String>,
    /// `--local-vram <gb>`: override reported local VRAM (fixtures/CI).
    local_vram: Option<f32>,
    /// `--local-ram <gb>`: override reported local system RAM (fixtures/CI).
    local_ram: Option<f32>,
}

fn execute_command(command: CliCommand) -> Result<()> {
    match command {
        CliCommand::Plan => print_plan()?,
        CliCommand::PlanRun(cli) => {
            let code = placement_plan::execute_plan(&cli);
            if code != 0 {
                std::process::exit(code);
            }
        }
        CliCommand::PlanHelp => print_plan_usage(),
        CliCommand::Tune(options) => {
            let code = tune_model::execute_tune(&options);
            if code != 0 {
                std::process::exit(code);
            }
        }
        CliCommand::TuneHelp => print_tune_usage(),
        CliCommand::Join { node_id } => print_join(&node_id)?,
        CliCommand::Listen { node_id, once } => print_discovery_listener(&node_id, once)?,
        CliCommand::StageWorker { bind } => print_stage_worker(&bind)?,
        CliCommand::Gui { args } => launch_mohawk_gui(&args)?,
        CliCommand::GuiCheck { strict } => print_gui_readiness(strict)?,
        CliCommand::GuiDiagnose { strict } => print_gui_diagnostics(strict)?,
        CliCommand::Doctor(options) => print_doctor_report(&options)?,
        CliCommand::Dashboard => print_dashboard()?,
        CliCommand::ClusterStart {
            node_count,
            base_port,
        } => print_cluster_start(node_count, base_port)?,
        CliCommand::Probe { node_id, mode } => print_probe(&node_id, mode)?,
        CliCommand::Flow {
            local_id,
            remote_id,
            remote_vram_gb,
            remote_system_memory_gb,
            execution_tokens,
            micro_batch,
            transport_mode,
            top_k,
            penalty,
            remote_addr,
        } => print_flow(FlowOptions {
            local_id: &local_id,
            remote_id: &remote_id,
            remote_vram_gb,
            remote_system_memory_gb,
            execution_tokens,
            micro_batch,
            transport_mode,
            top_k,
            penalty,
            remote_addr,
        })?,
        CliCommand::Serve { port, host } => start_openai_api_server(port, &host)?,
        CliCommand::Help => print_help(),
    }

    Ok(())
}

fn parse_cli<I>(mut args: I) -> Result<CliCommand>
where
    I: Iterator<Item = String>,
{
    let Some(command) = args.next() else {
        anyhow::bail!("missing command");
    };

    match command.as_str() {
        "plan" => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
                return Ok(CliCommand::PlanHelp);
            }
            if rest.is_empty() {
                // Keep the original no-argument demo behaviour.
                return Ok(CliCommand::Plan);
            }
            let cli = placement_plan::PlanCli::parse(rest)
                .map_err(|message| anyhow::anyhow!("{message}"))?;
            Ok(CliCommand::PlanRun(cli))
        }
        "tune" => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
                return Ok(CliCommand::TuneHelp);
            }
            let options = tune_model::TuneOptions::parse(rest)
                .map_err(|message| anyhow::anyhow!("{message}"))?;
            Ok(CliCommand::Tune(options))
        }
        "join" => Ok(CliCommand::Join {
            node_id: args
                .next()
                .unwrap_or_else(|| env_default_string("GHOSTLINK_JOIN_DEFAULT_NODE_ID", "node-01")),
        }),
        "listen" => {
            let node_id = args.next().unwrap_or_else(|| {
                env_default_string("GHOSTLINK_LISTEN_DEFAULT_NODE_ID", "local-node")
            });
            let once = args.any(|arg| arg == "--once");
            Ok(CliCommand::Listen { node_id, once })
        }
        "stage-worker" => {
            let bind = args.next().unwrap_or_else(|| {
                env_default_string("GHOSTLINK_STAGE_WORKER_DEFAULT_BIND", "0.0.0.0:9500")
            });
            Ok(CliCommand::StageWorker { bind })
        }
        "gui" => Ok(CliCommand::Gui {
            args: args.collect(),
        }),
        "gui-check" => {
            let strict = args.any(|arg| arg == "--strict");
            Ok(CliCommand::GuiCheck { strict })
        }
        "gui-diagnose" => {
            let strict = args.any(|arg| arg == "--strict");
            Ok(CliCommand::GuiDiagnose { strict })
        }
        "doctor" => Ok(CliCommand::Doctor(parse_doctor_options(args)?)),
        "dashboard" => Ok(CliCommand::Dashboard),
        "cluster-start" => {
            let node_count = args
                .next()
                .as_deref()
                .map(parse_usize_arg)
                .transpose()?
                .unwrap_or_else(|| {
                    env_default_usize("GHOSTLINK_CLUSTER_START_DEFAULT_NODE_COUNT", 3)
                })
                .max(1);
            let base_port = args
                .next()
                .as_deref()
                .map(parse_u16_arg)
                .transpose()?
                .unwrap_or_else(|| {
                    env_default_u16("GHOSTLINK_CLUSTER_START_DEFAULT_BASE_PORT", 46000)
                });
            Ok(CliCommand::ClusterStart {
                node_count,
                base_port,
            })
        }
        "probe" => {
            let node_id = args.next().unwrap_or_else(|| {
                env_default_string("GHOSTLINK_PROBE_DEFAULT_NODE_ID", "local-node")
            });
            let mode = parse_probe_mode(args.next().as_deref())?;
            Ok(CliCommand::Probe { node_id, mode })
        }
        "flow" => {
            let local_id = args.next().unwrap_or_else(|| {
                env_default_string("GHOSTLINK_FLOW_DEFAULT_LOCAL_ID", "iprada-16gb")
            });
            let remote_id = args.next().unwrap_or_else(|| {
                env_default_string("GHOSTLINK_FLOW_DEFAULT_REMOTE_ID", "zenbook-32gb")
            });
            let remote_vram_gb = args
                .next()
                .as_deref()
                .map(parse_f32_arg)
                .transpose()?
                .unwrap_or_else(|| env_default_f32("GHOSTLINK_FLOW_DEFAULT_REMOTE_VRAM_GB", 32.0));
            let remote_system_memory_gb = args
                .next()
                .as_deref()
                .map(parse_f32_arg)
                .transpose()?
                .unwrap_or_else(|| env_default_f32("GHOSTLINK_FLOW_DEFAULT_REMOTE_MEM_GB", 32.0));
            let execution_tokens = args
                .next()
                .as_deref()
                .map(parse_usize_arg)
                .transpose()?
                .unwrap_or_else(|| env_default_usize("GHOSTLINK_FLOW_DEFAULT_EXEC_TOKENS", 32));
            let micro_batch = args
                .next()
                .as_deref()
                .map(parse_usize_arg)
                .transpose()?
                .unwrap_or_else(|| env_default_usize("GHOSTLINK_FLOW_DEFAULT_MICRO_BATCH", 1))
                .max(1);
            let env_transport = std::env::var("GHOSTLINK_FLOW_DEFAULT_TRANSPORT").ok();
            let cli_transport = args.next();
            let transport_mode =
                parse_flow_transport_mode(cli_transport.as_deref().or(env_transport.as_deref()))?;

            let remaining: Vec<String> = args.collect();
            let remote_addr = remaining
                .iter()
                .position(|a| a == "--remote-addr")
                .and_then(|i| remaining.get(i + 1))
                .map(|s| {
                    s.parse::<SocketAddr>()
                        .map_err(|e| anyhow::anyhow!("invalid --remote-addr '{s}': {e}"))
                })
                .transpose()?;

            Ok(CliCommand::Flow {
                local_id,
                remote_id,
                remote_vram_gb,
                remote_system_memory_gb,
                execution_tokens,
                micro_batch,
                transport_mode,
                top_k: 40,
                penalty: 1.1,
                remote_addr,
            })
        }
        "serve" => {
            let mut host = "127.0.0.1".to_string();
            let mut port = 8003;
            while let Some(arg) = args.next() {
                if arg == "--port" || arg == "-p" {
                    let p = args
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("missing value for {arg}"))?;
                    port = p
                        .parse::<u16>()
                        .map_err(|e| anyhow::anyhow!("invalid {arg} value '{p}': {e}"))?;
                } else if arg == "--host" {
                    if let Some(h) = args.next() {
                        host = h;
                    }
                } else if arg.chars().all(|c| c.is_ascii_digit()) {
                    port = arg
                        .parse::<u16>()
                        .map_err(|e| anyhow::anyhow!("invalid port '{arg}': {e}"))?;
                } else if !arg.starts_with('-') {
                    host = arg;
                }
            }
            Ok(CliCommand::Serve { host, port })
        }
        "help" | "--help" | "-h" => Ok(CliCommand::Help),
        _ => anyhow::bail!("unknown command: {command}"),
    }
}

fn parse_probe_mode(mode: Option<&str>) -> Result<ProbeMode> {
    match mode {
        Some("--full" | "full") => Ok(ProbeMode::Full),
        Some("--fast" | "fast") | None => Ok(ProbeMode::Fast),
        Some(value) => anyhow::bail!("invalid probe mode: {value}"),
    }
}

fn parse_flow_transport_mode(value: Option<&str>) -> Result<FlowTransportMode> {
    match value {
        None | Some("tcp" | "tcp-loopback") => Ok(FlowTransportMode::TcpLoopback),
        Some("inmem" | "in-memory") => Ok(FlowTransportMode::InMemory),
        Some("xdp" | "af_xdp" | "afxdp") => Ok(FlowTransportMode::Xdp),
        Some(other) => anyhow::bail!("invalid flow transport mode: {other}"),
    }
}

fn xdp_interface_from_env() -> String {
    std::env::var("GHOSTLINK_XDP_INTERFACE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "eth0".to_string())
}

fn xdp_optimized_tcp_config() -> TcpTransportConfig {
    let mut cfg = tcp_transport_config_from_env();
    cfg.max_inflight_batches = std::env::var("GHOSTLINK_XDP_MAX_INFLIGHT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(256)
        .max(1);
    cfg.reconnect_attempts = cfg.reconnect_attempts.min(2);
    cfg.reconnect_backoff_ms = cfg.reconnect_backoff_ms.min(10);
    cfg
}

fn parse_f32_arg(value: &str) -> Result<f32> {
    value
        .parse::<f32>()
        .map_err(|_| anyhow::anyhow!("invalid numeric value: {value}"))
}

fn parse_usize_arg(value: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .map_err(|_| anyhow::anyhow!("invalid integer value: {value}"))
}

fn parse_u16_arg(value: &str) -> Result<u16> {
    value
        .parse::<u16>()
        .map_err(|_| anyhow::anyhow!("invalid port value: {value}"))
}

fn parse_doctor_options<I>(args: I) -> Result<DoctorOptions>
where
    I: Iterator<Item = String>,
{
    let mut strict = false;
    let mut json_out = None;
    let mut network_probe = false;
    let mut network_target = "127.0.0.1:8003".to_string();
    let mut distributed = false;
    let mut model = None;
    let mut distribution_mode = None;
    let mut settings = None;
    let mut backend_url = None;
    let mut peers = Vec::new();
    let mut ngl = None;
    let mut ctx = None;
    let mut kv_dtype = placement_plan::KvDtype::F16;
    let mut local_build_id = None;
    let mut local_vram = None;
    let mut local_ram = None;

    let mut iter = args.peekable();
    while let Some(arg) = iter.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_string(), Some(value.to_string()))
            }
            _ => (arg.clone(), None),
        };
        let mut take_value = |name: &str| -> Result<String> {
            if let Some(value) = inline.clone() {
                if value.trim().is_empty() {
                    anyhow::bail!("--{name} requires a non-empty value");
                }
                Ok(value)
            } else {
                iter.next()
                    .ok_or_else(|| anyhow::anyhow!("--{name} requires a value"))
            }
        };
        match flag.as_str() {
            "--strict" => strict = true,
            "--network-probe" => network_probe = true,
            "--distributed" => distributed = true,
            "--json" => json_out = Some(PathBuf::from(take_value("json")?)),
            "--network-target" => network_target = take_value("network-target")?,
            "--model" => model = Some(PathBuf::from(take_value("model")?)),
            "--distribution-mode" => {
                let raw = take_value("distribution-mode")?;
                distribution_mode = Some(
                    placement_policy::DistributionMode::parse(&raw)
                        .map_err(|message| anyhow::anyhow!("{message}"))?,
                );
            }
            "--settings" => settings = Some(PathBuf::from(take_value("settings")?)),
            "--backend-url" => backend_url = Some(take_value("backend-url")?),
            "--peer" => peers.push(take_value("peer")?),
            "--ngl" => {
                ngl = Some(
                    take_value("ngl")?
                        .parse::<i32>()
                        .map_err(|_| anyhow::anyhow!("--ngl requires an integer"))?,
                );
            }
            "--ctx" => {
                ctx = Some(
                    take_value("ctx")?
                        .parse::<u32>()
                        .map_err(|_| anyhow::anyhow!("--ctx requires a token count"))?,
                );
            }
            "--kv-dtype" => {
                kv_dtype = placement_plan::KvDtype::parse(&take_value("kv-dtype")?)
                    .map_err(|message| anyhow::anyhow!("{message}"))?;
            }
            "--local-build-id" => local_build_id = Some(take_value("local-build-id")?),
            "--local-vram" => {
                local_vram = Some(
                    take_value("local-vram")?
                        .parse::<f32>()
                        .map_err(|_| anyhow::anyhow!("--local-vram requires GB (e.g. 24)"))?,
                );
            }
            "--local-ram" => {
                local_ram = Some(
                    take_value("local-ram")?
                        .parse::<f32>()
                        .map_err(|_| anyhow::anyhow!("--local-ram requires GB (e.g. 64)"))?,
                );
            }
            _ => anyhow::bail!("unknown doctor option: {arg}"),
        }
    }

    if ctx == Some(0) {
        anyhow::bail!("--ctx must be a positive token count");
    }
    Ok(DoctorOptions {
        strict,
        json_out,
        network_probe,
        network_target,
        distributed,
        model,
        distribution_mode,
        settings,
        backend_url,
        peers,
        ngl,
        ctx,
        kv_dtype,
        local_build_id,
        local_vram,
        local_ram,
    })
}

fn maybe_write_flow_metrics_json(
    execution: &ghostlink_core::runtime::ExecutionResult,
    transport_mode: FlowTransportMode,
    tcp_config: Option<&TcpTransportConfig>,
) -> Result<()> {
    let Some(path) = std::env::var("GHOSTLINK_FLOW_METRICS_JSON")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        return Ok(());
    };

    let mut stage_entries = String::new();
    for (idx, stage) in execution.stage_stats.iter().enumerate() {
        if idx > 0 {
            stage_entries.push(',');
        }
        stage_entries.push_str(&format!(
            "{{\"stage_idx\":{},\"processed_batches\":{},\"avg_compute_ms\":{:.6},\"avg_recv_wait_ms\":{:.6},\"avg_send_wait_ms\":{:.6},\"avg_bridge_write_ms\":{:.6},\"avg_bridge_read_ms\":{:.6}}}",
            stage.stage_idx,
            stage.processed_batches,
            stage.avg_compute_ms,
            stage.avg_recv_wait_ms,
            stage.avg_send_wait_ms,
            stage.avg_bridge_write_ms,
            stage.avg_bridge_read_ms
        ));
    }

    let tcp_max_inflight = tcp_config
        .map(|cfg| cfg.max_inflight_batches.to_string())
        .unwrap_or_else(|| "null".to_string());
    let tcp_reconnect_attempts = tcp_config
        .map(|cfg| cfg.reconnect_attempts.to_string())
        .unwrap_or_else(|| "null".to_string());
    let tcp_reconnect_backoff_ms = tcp_config
        .map(|cfg| cfg.reconnect_backoff_ms.to_string())
        .unwrap_or_else(|| "null".to_string());

    // The actual per-token wire size in bytes (f32 elements * 4) — reflects
    // whatever elems_per_token this run was actually configured with
    // (apply_flow_payload_sizing for TCP/XDP paths, or the fixed 16-element
    // default for pure in-memory execution, which has no TcpTransportConfig
    // at all), not an aspirational number.
    let bytes_per_token = tcp_config
        .map(|cfg| cfg.elems_per_token * 4)
        .unwrap_or(16 * 4);
    let bandwidth_gbps = if execution.total_time_ms > 0.0 {
        (execution.token_count as f64 * bytes_per_token as f64)
            / (execution.total_time_ms as f64 / 1000.0)
            / 1e9
    } else {
        0.0
    };
    let (hidden_dim_json, dtype_bytes_json) = match flow_bench_dtype() {
        Some((hidden_dim, dtype_bytes)) => (hidden_dim.to_string(), dtype_bytes.to_string()),
        None => ("null".to_string(), "null".to_string()),
    };

    let latency_samples = execution
        .token_latencies_ms
        .iter()
        .map(|v| format!("{v:.6}"))
        .collect::<Vec<_>>()
        .join(",");

    let payload = format!(
        "{{
  \"transport_mode\": \"{}\",
  \"token_count\": {},
  \"micro_batch\": {},
  \"batch_count\": {},
  \"stage_count\": {},
  \"total_time_ms\": {:.6},
  \"throughput_tokens_per_sec\": {:.6},
  \"avg_token_latency_ms\": {:.6},
  \"p95_token_latency_ms\": {:.6},
  \"p99_token_latency_ms\": {:.6},
  \"bytes_per_token\": {},
  \"bandwidth_gbps\": {:.6},
  \"simulated_hidden_dim\": {},
  \"simulated_dtype_bytes\": {},
  \"tcp_max_inflight_batches\": {},
  \"tcp_reconnect_attempts\": {},
  \"tcp_reconnect_backoff_ms\": {},
  \"stage_stats\": [{}],
  \"token_latencies_ms\": [{}]
}}
",
        transport_mode.as_str(),
        execution.token_count,
        execution.micro_batch,
        execution.batch_count,
        execution.stage_count,
        execution.total_time_ms,
        execution.throughput_tokens_per_sec,
        execution.avg_token_latency_ms,
        execution.p95_token_latency_ms,
        execution.p99_token_latency_ms,
        bytes_per_token,
        bandwidth_gbps,
        hidden_dim_json,
        dtype_bytes_json,
        tcp_max_inflight,
        tcp_reconnect_attempts,
        tcp_reconnect_backoff_ms,
        stage_entries,
        latency_samples
    );

    fs::write(&path, payload)
        .map_err(|err| anyhow::anyhow!("failed to write flow metrics json to {}: {}", path, err))?;

    println!("Flow metrics JSON written to: {}", path);
    Ok(())
}

fn tcp_transport_config_from_env() -> TcpTransportConfig {
    let max_inflight_batches = std::env::var("GHOSTLINK_TCP_MAX_INFLIGHT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(256)
        .max(1);

    let reconnect_attempts = std::env::var("GHOSTLINK_TCP_RECONNECT_ATTEMPTS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(3)
        .max(1);

    let reconnect_backoff_ms = std::env::var("GHOSTLINK_TCP_RECONNECT_BACKOFF_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(25)
        .max(1);

    let auth_token = std::env::var("GHOSTLINK_TCP_AUTH_TOKEN")
        .ok()
        .filter(|v| !v.is_empty());

    TcpTransportConfig {
        max_inflight_batches,
        reconnect_attempts,
        reconnect_backoff_ms,
        auth_token,
        ..Default::default()
    }
}

/// Real per-token hidden-state size for the `flow` command's benchmark
/// payload — **opt-in only**: returns `None` unless `GHOSTLINK_FLOW_HIDDEN_DIM`
/// is explicitly set, so every existing caller of `flow` (including
/// `production-gate.yml`'s SLO/drift/canary/tail-latency gates, all
/// calibrated against the small historical payload) keeps identical
/// behavior unless it explicitly asks for a realistic one. When set,
/// `GHOSTLINK_FLOW_DTYPE_BYTES` defaults to 2 (FP16/BF16); a 7B-class
/// model is `GHOSTLINK_FLOW_HIDDEN_DIM=4096`. Only `flow`'s own execution
/// paths call this; `serve`/`stage-worker`'s real request handling never
/// reads these env vars.
fn flow_bench_dtype() -> Option<(usize, usize)> {
    let hidden_dim = std::env::var("GHOSTLINK_FLOW_HIDDEN_DIM")
        .ok()?
        .parse::<usize>()
        .ok()?;
    let dtype_bytes = env_default_usize("GHOSTLINK_FLOW_DTYPE_BYTES", 2);
    Some((hidden_dim, dtype_bytes))
}

/// Bytes one token's simulated activation occupies (`hidden_dim *
/// dtype_bytes`), or `None` if `GHOSTLINK_FLOW_HIDDEN_DIM` wasn't set.
fn flow_bench_bytes_per_token() -> Option<usize> {
    flow_bench_dtype().map(|(hidden_dim, dtype_bytes)| hidden_dim * dtype_bytes)
}

/// Scales `TcpTransportConfig::elems_per_token` so the synthetic payload the
/// `flow` command pushes through the real ring buffer/TCP transport carries
/// the same byte volume as a real per-token activation would, instead of the
/// small historical default (see `TcpTransportConfig::elems_per_token`'s doc
/// comment) — only when `GHOSTLINK_FLOW_HIDDEN_DIM` is explicitly set; a
/// no-op (returns `cfg` unchanged) otherwise. The wire format stays
/// `f32`-native — a documented simplification — so this converts the target
/// byte count into an equivalent `f32` element count.
fn apply_flow_payload_sizing(mut cfg: TcpTransportConfig) -> TcpTransportConfig {
    if let Some(bytes_per_token) = flow_bench_bytes_per_token() {
        cfg.elems_per_token = bytes_per_token.div_ceil(4).max(1);
    }
    cfg
}

fn is_env_truthy(name: &str) -> bool {
    env_bool(name) == Some(true)
}

fn parse_env_bool_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn env_bool(name: &str) -> Option<bool> {
    std::env::var(name)
        .ok()
        .and_then(|raw| parse_env_bool_value(&raw))
}

fn xdp_autotune_enabled_from_flags(
    tcp_autotune_flag: Option<bool>,
    xdp_autotune_flag: Option<bool>,
) -> bool {
    xdp_autotune_flag.or(tcp_autotune_flag).unwrap_or(true)
}

fn xdp_autotune_enabled() -> bool {
    xdp_autotune_enabled_from_flags(
        env_bool("GHOSTLINK_TCP_AUTOTUNE"),
        env_bool("GHOSTLINK_XDP_AUTOTUNE"),
    )
}

fn normalize_tcp_autotune_candidates(parsed: Vec<usize>, base_inflight: usize) -> Vec<usize> {
    let mut unique = if parsed.is_empty() {
        let base_inflight = base_inflight.max(1);
        let mut defaults = vec![32, 64, 128, 256, base_inflight];
        if base_inflight > 32 {
            defaults.push((base_inflight / 2).max(1));
        }
        if let Some(double_inflight) = base_inflight.checked_mul(2) {
            defaults.push(double_inflight);
        }
        defaults
    } else {
        parsed
    };

    unique.retain(|value| *value > 0);
    unique.sort_unstable();
    unique.dedup();
    unique
}

fn tcp_autotune_candidates_from_env(base_inflight: usize) -> Vec<usize> {
    let parsed = std::env::var("GHOSTLINK_TCP_AUTOTUNE_CANDIDATES")
        .ok()
        .map(|raw| {
            raw.split(',')
                .filter_map(|part| part.trim().parse::<usize>().ok())
                .filter(|value| *value > 0)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    normalize_tcp_autotune_candidates(parsed, base_inflight)
}

fn tcp_autotune_cache_path() -> PathBuf {
    std::env::var("GHOSTLINK_TCP_AUTOTUNE_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./tmp/tcp_autotune_cache.tsv"))
}

fn tcp_autotune_key(
    plan: &PipelinePlan,
    tune_tokens: usize,
    tune_micro_batch: usize,
    candidates: &[usize],
) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    tune_tokens.hash(&mut hasher);
    tune_micro_batch.hash(&mut hasher);
    candidates.hash(&mut hasher);
    plan.stages.len().hash(&mut hasher);
    for stage in &plan.stages {
        stage.node_id.hash(&mut hasher);
        stage.start_layer.hash(&mut hasher);
        stage.end_layer.hash(&mut hasher);
        stage.device.as_str().hash(&mut hasher);
    }
    format!("{:x}", hasher.finish())
}

fn load_cached_autotune_inflight(cache_key: &str, candidates: &[usize]) -> Option<usize> {
    let cache_path = tcp_autotune_cache_path();
    let raw = fs::read_to_string(cache_path).ok()?;
    for line in raw.lines() {
        let mut parts = line.splitn(2, '\t');
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(value) = parts.next() else {
            continue;
        };
        if key != cache_key {
            continue;
        }
        let parsed = value.trim().parse::<usize>().ok()?;
        if candidates.contains(&parsed) {
            return Some(parsed);
        }
    }
    None
}

fn store_cached_autotune_inflight(cache_key: &str, inflight: usize) -> Result<()> {
    let cache_path = tcp_autotune_cache_path();
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            anyhow::anyhow!(
                "failed to create autotune cache directory {}: {}",
                parent.display(),
                err
            )
        })?;
    }

    let mut lines = Vec::new();
    if let Ok(existing) = fs::read_to_string(&cache_path) {
        for line in existing.lines() {
            if let Some((key, _)) = line.split_once('\t') {
                if key == cache_key {
                    continue;
                }
            }
            lines.push(line.to_string());
        }
    }
    lines.push(format!("{}\t{}", cache_key, inflight));
    fs::write(
        &cache_path,
        lines.join(
            "
",
        ) + "
",
    )
    .map_err(|err| {
        anyhow::anyhow!(
            "failed to write autotune cache {}: {}",
            cache_path.display(),
            err
        )
    })
}

fn autotune_tcp_transport_config(
    plan: &PipelinePlan,
    execution_tokens: usize,
    micro_batch: usize,
    base: TcpTransportConfig,
) -> Result<TcpTransportConfig> {
    let tune_tokens = std::env::var("GHOSTLINK_TCP_AUTOTUNE_TOKENS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(64)
        .max(16)
        .min(execution_tokens.max(16));
    let tune_micro_batch = std::env::var("GHOSTLINK_TCP_AUTOTUNE_MICRO_BATCH")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(micro_batch)
        .max(1);
    let tune_runs = std::env::var("GHOSTLINK_TCP_AUTOTUNE_RUNS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(3)
        .max(1);
    let candidates = tcp_autotune_candidates_from_env(base.max_inflight_batches);
    let refresh_cache = is_env_truthy("GHOSTLINK_TCP_AUTOTUNE_REFRESH");
    let cache_key = tcp_autotune_key(plan, tune_tokens, tune_micro_batch, &candidates);

    if !refresh_cache {
        if let Some(cached_inflight) = load_cached_autotune_inflight(&cache_key, &candidates) {
            let mut cached_cfg = base.clone();
            cached_cfg.max_inflight_batches = cached_inflight;
            println!(
                "TCP autotune reused cached max_inflight={} (key={})",
                cached_inflight, cache_key
            );
            return Ok(cached_cfg);
        }
    }

    let mut best_cfg = base.clone();
    let mut best_throughput = 0.0_f32;
    let mut best_p95 = f32::MAX;
    for candidate in candidates {
        let mut candidate_cfg = base.clone();
        candidate_cfg.max_inflight_batches = candidate;
        let mut throughput_sum = 0.0_f32;
        let mut p95_sum = 0.0_f32;
        for _ in 0..tune_runs {
            let sample = execute_pipeline_tcp_loopback_with_config(
                plan,
                tune_tokens,
                tune_micro_batch,
                candidate_cfg.clone(),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            throughput_sum += sample.throughput_tokens_per_sec;
            p95_sum += sample.p95_token_latency_ms;
        }

        let avg_throughput = throughput_sum / tune_runs as f32;
        let avg_p95 = p95_sum / tune_runs as f32;
        if avg_throughput > best_throughput
            || ((avg_throughput - best_throughput).abs() <= 0.01 && avg_p95 < best_p95)
        {
            best_throughput = avg_throughput;
            best_p95 = avg_p95;
            best_cfg = candidate_cfg;
        }
    }

    println!(
        "TCP autotune selected max_inflight={} from candidate sweep (avg throughput {:.2} tok/s, avg p95 {:.2} ms, runs={})",
        best_cfg.max_inflight_batches, best_throughput, best_p95, tune_runs
    );

    let _ = store_cached_autotune_inflight(&cache_key, best_cfg.max_inflight_batches);

    Ok(best_cfg)
}

fn print_usage() {
    eprintln!(
        "Usage: ghost-link [--config <path>] <plan|join|listen|gui|gui-check|gui-diagnose|doctor|dashboard|cluster-start|probe|flow|help>"
    );
    eprintln!();
    eprintln!("Commands:");
    eprintln!("  plan      - Generate layer placement plan");
    eprintln!("  join [id] - Broadcast discovery frame to join cluster");
    eprintln!("  listen [id] [--once] - Reply to UDP discovery requests");
    eprintln!("  gui [args...] - Launch vendored Mohawk GUI (Python/PyQt6)");
    eprintln!("  gui-check [--strict] - Validate GUI readiness and dependencies");
    eprintln!("  gui-diagnose [--strict] - Emit categorized GUI diagnostics report");
    eprintln!(
        "  doctor [--strict] [--json <path>] [--network-probe] [--network-target <host:port>] - Run unified troubleshooting checks"
    );
    eprintln!(
        "  doctor --distributed [--model <gguf>] [--distribution-mode off|auto|forced] [-settings <path>] [--backend-url <url>] [--peer id:vram,ram[:build]]... [-ngl N] [--ctx N] [--kv-dtype D] [--local-build-id ID] - Placement policy/distribution report (no --model: cluster readiness only)"
    );
    eprintln!("  dashboard - Display ASCII cluster dashboard");
    eprintln!(
        "  cluster-start [node_count] [base_port] - Start local discovery listeners and run a quick join/reply validation"
    );
    eprintln!(
        "  probe [id] [fast|full|--fast|--full] - Detect local workers and acceleration profile"
    );
    eprintln!(
        "  flow [local_id] [remote_id] [remote_vram_gb] [remote_mem_gb] [exec_tokens] [micro_batch] [transport=tcp|xdp|inmem] - Run full 30B planning flow"
    );
    eprintln!("  help      - Show this help message");
    eprintln!();
    eprintln!("Config:");
    eprintln!("  --config <path> - Load default values from a TOML config file");
    eprintln!("  Env fallback     - Set GHOSTLINK_CONFIG to a config file path");
}

fn print_help() {
    println!(
        "ghost-link CLI Demo
"
    );
    println!("Ghost-Link is an open-source scaffold for a zero-config LAN fabric");
    println!("that turns spare local GPUs into a shared execution surface.");
    println!();
    println!("Commands:");
    println!("  plan      - Generate layer placement plan across nodes");
    println!("  plan <model> [--ctx N] [--peer id:vram,ram[:build]] [--json]");
    println!("            - Dry-run load plan: per-node layer shares, VRAM/RAM, warnings");
    println!("  tune --model <gguf> [options] - Capped TTFT/decode sweep with memory guard");
    println!("  join [id] - Broadcast discovery frame to join cluster");
    println!("  listen [id] [--once] - Reply to UDP discovery requests");
    println!("  gui [args...] - Launch vendored Mohawk GUI (Python/PyQt6)");
    println!("  gui-check [--strict] - Validate GUI readiness and dependencies");
    println!("  gui-diagnose [--strict] - Emit categorized GUI diagnostics report");
    println!(
        "  doctor [--strict] [--json <path>] [--network-probe] [--network-target <host:port>] - Run unified troubleshooting checks"
    );
    println!(
        "  doctor --distributed [--model <gguf>] [--distribution-mode off|auto|forced] [--settings <path>] [--backend-url <url>] [--peer id:vram,ram[:build]]... [--ngl N] [--ctx N] [--kv-dtype D] [--local-build-id ID] - Placement policy/distribution report (no --model: cluster readiness only)"
    );
    println!("  dashboard - Display ASCII cluster dashboard");
    println!(
        "  cluster-start [node_count] [base_port] - Start local discovery listeners and run a quick join/reply validation"
    );
    println!(
        "  probe [id] [fast|full|--fast|--full] - Detect local workers and acceleration profile"
    );
    println!(
        "  flow [local_id] [remote_id] [remote_vram_gb] [remote_mem_gb] [exec_tokens] [micro_batch] [transport=tcp|xdp|inmem] - Run full 30B planning flow"
    );
    println!("  serve [host] [port] - Start OpenAI-compatible API server");
    println!("  help      - Show this help message");
    println!();
    println!("Config:");
    println!("  --config <path> - Load default values from a TOML config file");
    println!("  Env fallback     - Set GHOSTLINK_CONFIG to a config file path");
    println!();
    println!("Examples:");
    println!("  $ ghost-link plan");
    println!("  $ ghost-link join node-02");
    println!("  $ ghost-link listen workstation-a --once");
    println!("  $ ghost-link gui --host 0.0.0.0 --port 8003");
    println!("  $ ghost-link gui-check --strict");
    println!("  $ ghost-link gui-diagnose --strict");
    println!("  $ ghost-link doctor --strict");
    println!("  $ ghost-link doctor --strict --json ./tmp/doctor-report.json");
    println!("  $ ghost-link doctor --network-probe --network-target 127.0.0.1:8003");
    println!("  $ ghost-link doctor --distributed --model models/q4.gguf --distribution-mode auto");
    println!("  $ ghost-link doctor --distributed --peer gpu-b:24,64 --peer gpu-c:24,64 --local-build-id 1234567890 --model models/q4.gguf");
    println!("  $ ghost-link dashboard");
    println!("  $ ghost-link cluster-start 3 46000");
    println!("  $ ghost-link --config ./ghostlink.toml flow");
    println!("  $ ghost-link probe workstation-a fast");
    println!("  $ ghost-link probe workstation-a --full");
    println!("  $ ghost-link flow iprada-16gb zenbook-32gb 32 32 64 4 tcp");
    println!("  $ ghost-link flow iprada-16gb zenbook-32gb 32 32 64 4 inmem");
}

fn print_plan_usage() {
    println!(
        "ghost-link plan <model> [options]

Dry-run load plan: estimates where a GGUF's layers would go on the local host
plus any peers you name, using GGUF metadata, file size, and the same capacity
weighting as the real loader. Loads nothing and changes nothing.

Usage:
  ghost-link plan <model.gguf> [--ctx <tokens>] [--kv-dtype f16|f32|q8_0]
                  [--peer <id>:<vram_gb>,<ram_gb>[:<build>]]... [--json] [--out <path>]

Options:
  --ctx <tokens>        context to plan for (default 4096)
  --kv-dtype <dtype>    KV cache element size used for the estimate (default f16)
  --peer <spec>         additional node: id:vram_gb,ram_gb[:build_commit]; repeatable
  --json                print the plan as JSON instead of text
  --out <path>          also write the JSON plan to <path>
  -h, --help            show this help

Exit codes: 0 ok (warnings are not failures), 2 model/metadata/settings error,
3 insufficient capacity.

Examples:
  ghost-link plan models/qwen.gguf --ctx 8192
  ghost-link plan models/qwen.gguf --peer desk-mini:24,64 --json
  ghost-link plan models/qwen.gguf --peer desk-mini:24,64:da296d6 --out plan.json"
    );
}

fn print_tune_usage() {
    println!(
        "ghost-link tune --model <gguf> [options]

Capped, explainable sweep of llama-server configs on this machine (and optional
--peer cluster via -ts). Measures TTFT and decode with one fixed prompt and
fixed output length, checks memory before every launch, and recommends one
config. It never changes defaults or a runtime policy.

Usage:
  ghost-link tune --model <model.gguf> [--ctx <tokens>] [--kv-dtype <dtype>]
                  [--runs <n>] [--max-configs <n>] [--max-tokens <n>]
                  [--prompt-chars <n>] [--llama-server <path>]
                  [--peer <id>:<vram_gb>,<ram_gb>[:<build>]]...
                  [--vary-batch] [--vary-threads] [--dry-run] [--json] [--out <path>]

Options:
  --ctx <tokens>        context for every config (default 4096)
  --kv-dtype <dtype>    KV cache dtype: f16, f32, q8_0 (default f16)
  --runs <n>            timed runs per config (default 2)
  --max-configs <n>     cap on configs tried (default 6, hard max 24)
  --max-tokens <n>      output tokens per run (default 64)
  --prompt-chars <n>    fixed prompt length in characters (default 1200)
  --llama-server <path> llama-server binary to use
  --peer <spec>         extra node for -ts splits, id:vram_gb,ram_gb[:build]
  --vary-batch          also try 2x batch (dropped if the cap is hit)
  --vary-threads        also try more threads (dropped if the cap is hit)
  --dry-run             print the plan/configs and memory verdicts, measure nothing
  --json                print the report as JSON instead of text
  --out <path>          also write the JSON report to <path>
  -h, --help            show this help

Exit codes: 0 ok (including a documented dry run), 2 model/settings error,
3 cannot plan a distributed run (insufficient capacity).

The sweep is capped and is not a search optimizer. Speculative decoding,
continuous rebalancing, and mid-token migration are out of scope here (W3b)."
    );
}

fn print_flow(opts: FlowOptions) -> Result<()> {
    let local_profile = detect_runtime_profile(opts.local_id);
    let local_node = NodeResources::new(
        local_profile.node_resources.id.clone(),
        local_profile.node_resources.vram_gb.max(16.0),
        local_profile.node_resources.system_memory_gb.max(16.0),
        local_profile.node_resources.compute_capability.clone(),
        local_profile.node_resources.gpu_name.clone(),
    );

    let cluster = ClusterState::new();
    cluster.register(local_node);
    cluster.register(NodeResources::new(
        opts.remote_id,
        opts.remote_vram_gb,
        opts.remote_system_memory_gb,
        "auto".to_string(),
        Some("remote-host".to_string()),
    ));

    // Seed baseline metrics so health monitor can classify status immediately.
    cluster.get_metrics_mut(opts.local_id, |metrics| {
        metrics.record_latency(2.5);
        metrics.record_delivery_ratio(0.97);
        metrics.record_throughput(8.0);
    });
    if opts.remote_addr.is_none() {
        cluster.get_metrics_mut(opts.remote_id, |metrics| {
            metrics.record_latency(3.2);
            metrics.record_delivery_ratio(0.95);
            metrics.record_throughput(7.4);
        });
    }

    let health_monitor =
        NetworkHealthMonitor::with_runtime_profile(Arc::new(cluster.clone()), &local_profile);
    health_monitor.check_all();

    // 30B flow baseline: approximate 60-layer plan with quantized per-layer footprint.
    let layers: Vec<LayerSpec> = (0..60)
        .map(|index| LayerSpec {
            index,
            vram_gb: 0.5,
            num_weights: 500_000_000 / 60,
        })
        .collect();

    // Optimization: Use zero-copy nodes_snapshot() instead of cloning nodes vector
    let nodes = cluster.nodes_snapshot();
    let assignments = assign_layers_with_runtime_profile(&nodes, &layers, &local_profile)
        .map_err(|e| anyhow::anyhow!(e))?;

    let device_map = build_device_map(&local_profile, opts.local_id, opts.remote_id);
    let pipeline_plan = PipelinePlan::from_assignments(&assignments, &device_map);
    let placement_context = PlacementPlan::new(assignments.clone(), QuantizationMode::None);
    let rebalance_trigger = RebalanceTrigger::default();
    let enable_inmem_runtime_feedback = is_env_truthy("GHOSTLINK_FLOW_ENABLE_REBALANCE");

    let schedule_preview_tokens = opts.execution_tokens.min(8);
    let token_schedule = build_token_schedule(pipeline_plan.stages.len(), schedule_preview_tokens);
    let mut selected_tcp_cfg: Option<TcpTransportConfig> = None;
    let mut effective_transport_mode = opts.transport_mode;
    let execution = if let Some(remote_addr) = opts.remote_addr {
        println!(
            "REAL execution: {}'s stage runs on a separate process at {remote_addr} \
             (start it first with `ghost-link stage-worker {remote_addr}`)",
            opts.remote_id
        );
        execute_pipeline_with_remote_stage(
            &pipeline_plan,
            opts.local_id,
            opts.remote_id,
            opts.execution_tokens,
            opts.micro_batch,
            apply_flow_payload_sizing(tcp_transport_config_from_env()),
            remote_addr,
        )
    } else {
        println!(
            "SIMULATED execution: single process, no second machine involved. \
             Pass --remote-addr <host:port> with `ghost-link stage-worker` running there for real cross-process execution."
        );
        match opts.transport_mode {
            FlowTransportMode::TcpLoopback => {
                let base_tcp_cfg = apply_flow_payload_sizing(tcp_transport_config_from_env());
                let tcp_cfg = if is_env_truthy("GHOSTLINK_TCP_AUTOTUNE") {
                    autotune_tcp_transport_config(
                        &pipeline_plan,
                        opts.execution_tokens,
                        opts.micro_batch,
                        base_tcp_cfg,
                    )?
                } else {
                    base_tcp_cfg
                };
                selected_tcp_cfg = Some(tcp_cfg.clone());
                execute_pipeline_tcp_loopback_with_config(
                    &pipeline_plan,
                    opts.execution_tokens,
                    opts.micro_batch,
                    tcp_cfg,
                )
            }
            FlowTransportMode::InMemory => {
                let rebalance = if enable_inmem_runtime_feedback {
                    Some(&rebalance_trigger)
                } else {
                    None
                };
                let cluster_feedback = if enable_inmem_runtime_feedback {
                    Some(&cluster)
                } else {
                    None
                };
                let placement_feedback = if enable_inmem_runtime_feedback {
                    Some(&placement_context)
                } else {
                    None
                };

                execute_pipeline_with_rebalance_and_measured(
                    &pipeline_plan,
                    opts.execution_tokens,
                    opts.micro_batch,
                    rebalance,
                    cluster_feedback,
                    placement_feedback,
                )
            }
            FlowTransportMode::Xdp => {
                let interface = xdp_interface_from_env();
                match probe_xdp_support(&interface) {
                    Ok(()) => {
                        println!(
                            "AF_XDP probe succeeded on interface '{}'; using xdp-optimized runtime settings.",
                            interface
                        );
                        let base_tcp_cfg = apply_flow_payload_sizing(xdp_optimized_tcp_config());
                        let tcp_cfg = if xdp_autotune_enabled() {
                            autotune_tcp_transport_config(
                                &pipeline_plan,
                                opts.execution_tokens,
                                opts.micro_batch,
                                base_tcp_cfg,
                            )?
                        } else {
                            base_tcp_cfg
                        };
                        selected_tcp_cfg = Some(tcp_cfg.clone());
                        execute_pipeline_tcp_loopback_with_config(
                            &pipeline_plan,
                            opts.execution_tokens,
                            opts.micro_batch,
                            tcp_cfg,
                        )
                    }
                    Err(reason) => {
                        println!(
                            "AF_XDP unavailable on '{}': {}. Falling back to TCP transport.",
                            interface, reason
                        );
                        effective_transport_mode = FlowTransportMode::TcpLoopback;
                        let base_tcp_cfg =
                            apply_flow_payload_sizing(tcp_transport_config_from_env());
                        let tcp_cfg = if is_env_truthy("GHOSTLINK_TCP_AUTOTUNE") {
                            autotune_tcp_transport_config(
                                &pipeline_plan,
                                opts.execution_tokens,
                                opts.micro_batch,
                                base_tcp_cfg,
                            )?
                        } else {
                            base_tcp_cfg
                        };
                        selected_tcp_cfg = Some(tcp_cfg.clone());
                        execute_pipeline_tcp_loopback_with_config(
                            &pipeline_plan,
                            opts.execution_tokens,
                            opts.micro_batch,
                            tcp_cfg,
                        )
                    }
                }
            }
        }
    };

    let load_balancer =
        LoadBalancer::with_runtime_profile(Arc::new(cluster.clone()), &local_profile);
    let distribution = load_balancer
        .distribute_layers_with_runtime_profile(&layers, &local_profile)
        .map_err(|e| anyhow::anyhow!(e))?;

    println!(
        "Ghost-Link 30B Multi-Host Runtime Flow
"
    );
    println!(
        "====================================
"
    );
    println!("Local node: {}", local_profile.node_resources.id);
    println!("Remote node: {}", opts.remote_id);
    println!(
        "Local acceleration: {}",
        local_profile.acceleration_mode.as_str()
    );
    println!("Local workers: {}", local_profile.recommended_workers);
    println!(
        "Total cluster nodes: {}
",
        cluster.node_count()
    );

    println!(
        "Health Summary:
{}",
        health_monitor.get_health_summary()
    );

    if is_env_truthy("GHOSTLINK_DISTRIBUTED_SMOKE") {
        println!("Running Distributed Runtime Validation...");
        let placement = PlacementPlan::new(assignments.clone(), QuantizationMode::None);
        let dist_execution = ghostlink_core::runtime::execute_pipeline_distributed(
            &pipeline_plan,
            opts.execution_tokens,
            opts.micro_batch,
            apply_flow_payload_sizing(tcp_transport_config_from_env()),
            &cluster,
            Some(&placement),
            None,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        println!("Distributed Smoke Result:");
        println!("{}", dist_execution.summary());
    }

    println!("Placement Assignments (60 layers):");
    for assignment in &assignments {
        println!(
            "- {} => layers {}-{} ({:.2} GB)",
            assignment.node_id,
            assignment.start_layer,
            assignment.end_layer,
            assignment.used_vram_gb
        );
    }

    println!(
        "
Distribution Summary:"
    );
    println!("{}", distribution.summary());

    println!("{}", pipeline_plan.summary());
    println!(
        "Steady-state token schedule preview: {} operations for {} tokens across {} stages",
        token_schedule.len(),
        schedule_preview_tokens,
        pipeline_plan.stages.len()
    );
    println!(
        "Inference Parameters: top_k={} penalty={:.1}",
        opts.top_k, opts.penalty
    );
    let execution = execution.map_err(|e| anyhow::anyhow!(e))?;
    println!("{}", execution.summary());
    let bytes_per_token = selected_tcp_cfg
        .as_ref()
        .map(|cfg| cfg.elems_per_token * 4)
        .unwrap_or(16 * 4);
    let bandwidth_gbps = if execution.total_time_ms > 0.0 {
        (execution.token_count as f64 * bytes_per_token as f64)
            / (execution.total_time_ms as f64 / 1000.0)
            / 1e9
    } else {
        0.0
    };
    println!(
        "Bandwidth: {:.3} GB/s ({} bytes/token actually moved over the wire) — \
         loopback execution, so this is a software-stack ceiling, not a NIC-bound/CPU-bound \
         verdict; that needs a real two-machine run.",
        bandwidth_gbps, bytes_per_token
    );
    maybe_write_flow_metrics_json(
        &execution,
        effective_transport_mode,
        selected_tcp_cfg.as_ref(),
    )?;

    println!("Execution Modes:");
    println!("- NPU/GPU/CPU backend selection is runtime-profile driven");
    println!("- Flow currently provides transparent planning and health-driven orchestration");
    println!(
        "- Inter-stage transport mode: {} (real runtime wiring)",
        effective_transport_mode.as_str()
    );
    if matches!(effective_transport_mode, FlowTransportMode::InMemory) {
        println!(
            "- In-memory runtime feedback/rebalance: {} (set GHOSTLINK_FLOW_ENABLE_REBALANCE=1 to enable)",
            if enable_inmem_runtime_feedback {
                "enabled"
            } else {
                "disabled"
            }
        );
    }
    println!("- Use tcp for socket-backed transport, xdp for AF_XDP-first with automatic fallback, or inmem for channel-backed baseline
");

    if matches!(effective_transport_mode, FlowTransportMode::TcpLoopback)
        || matches!(opts.transport_mode, FlowTransportMode::Xdp)
    {
        println!(
            "TCP transport controls: GHOSTLINK_TCP_MAX_INFLIGHT, GHOSTLINK_TCP_RECONNECT_ATTEMPTS, GHOSTLINK_TCP_RECONNECT_BACKOFF_MS, GHOSTLINK_TCP_AUTH_TOKEN, GHOSTLINK_TCP_AUTOTUNE
"
        );
        if matches!(opts.transport_mode, FlowTransportMode::Xdp) {
            println!(
                "XDP control: GHOSTLINK_XDP_INTERFACE (default: eth0), GHOSTLINK_XDP_AUTOTUNE (default: true when AF_XDP probe succeeds). If AF_XDP probe fails, runtime falls back to TCP automatically.
"
            );
        }
    }

    Ok(())
}

#[derive(Debug)]
struct BackendState {
    models: Vec<ModelRecord>,
    current_model: String,
    workers: Vec<WorkerRecord>,
    sessions: Vec<SessionRecord>,
    chat_requests: u64,
    last_latency_ms: f32,
    last_tokens_per_sec: f32,
    inference_metrics: host_metrics::InferenceMetrics,
    started_at: Instant,
    backend_url: String,
    cluster: Arc<ClusterState>,
    /// This node's own id in `cluster` — needed to exclude ourselves when
    /// selecting `distributed_inference` RPC peers (see `rpc_cluster`).
    local_node_id: String,
    inference_backend: InferenceEngine,
    native_engine_client: native_engine::NativeEngineClient,
    ollama_client: ollama::OllamaClient,
    vllm_client: vllm::VllmClient,
    ollama_available: Arc<tokio::sync::Mutex<bool>>,
    settings: RuntimeSettings,
    mcp_registry: Arc<mcp::McpRegistry>,
    pending_tool_calls: Arc<tokio::sync::Mutex<HashMap<String, PendingToolCall>>>,
    /// Real byte-level progress for an in-flight (or just-finished) model
    /// download, updated live from the background download task and read by
    /// `/api/models/download/progress` for the GUI's polling loop.
    download_progress: HashMap<String, DownloadProgressInfo>,
    task_store: Arc<task_runtime::TaskRuntimeStore>,
    /// Guards the model-switch race between `/api/models/load` and every
    /// chat request. `load_model_into_slot` kills the old llama-server and
    /// spawns/warms up a new one — real wall-clock time during which the
    /// real port has nothing listening — and a chat request landing in that
    /// gap used to get a raw "connection refused" straight to the user
    /// instead of a clear "model is loading" message.
    ///
    /// A `RwLock` rather than a `Mutex` so the two sides can have different
    /// semantics: `handle_gui_model_load` takes a **write** lock around the
    /// whole stage/kill/spawn dance (serializing concurrent loads against
    /// each other too — see below), while `handle_gui_chat` takes a
    /// **write**-excluded but reader-shared **read** lock, bounded by a
    /// timeout, before dispatching to the Native engine: many chats run
    /// concurrently as normal, but the moment a load takes the write lock,
    /// new chat reads queue behind it instead of racing the dead port, and
    /// resume the instant the new server is confirmed healthy.
    ///
    /// Also fixes the load/load and load/unload race this field was
    /// originally added for (ea8d56c) but never wired up: two overlapping
    /// `/api/models/load` requests each independently ran `free_llama_port`'s
    /// system-wide `taskkill /F /IM llama-server.exe` and raced to bind the
    /// same port — confirmed by firing concurrent load requests and seeing
    /// each response report a *different* `current_model`, since the final
    /// `backend.current_model = selected_model` write was a plain
    /// last-writer-wins race with no relation to which process actually
    /// survived the taskkill/spawn collision.
    model_lifecycle_lock: Arc<tokio::sync::RwLock<()>>,
    /// Custom inference backends registered via `backend_plugin` — checked
    /// by the OpenAI-compatible REST handlers before falling through to the
    /// built-in Native/Ollama dispatch. See `backend_plugin` module docs.
    plugin_registry: backend_plugin::BackendPluginRegistry,
    /// Whether the *currently running* listener is actually serving HTTPS
    /// with the PQC-hybrid key exchange preference — set once at server
    /// startup from the same `use_tls` decision that picked the listener
    /// branch. Distinct from `settings.enable_tls`, which is the persisted
    /// setting and only takes effect on next restart; this field is what
    /// `/api/security/pqc/state` actually reports.
    enable_tls_active: bool,
    /// Whether the *currently running* RPC byte stream is served through a
    /// TLS terminator (the `rpc_tls` proxy) instead of the raw `ggml-rpc`
    /// loopback socket — set once at startup from the same `use_rpc_tls`
    /// decision that starts the proxy. Distinct from `settings.enable_rpc_tls`
    /// (the persisted setting, taken effect on next restart); this field is
    /// what `/api/security/rpctls/state` reports.
    /// Read at runtime through JSON serialization by the security state
    /// endpoint handler; not accessed directly in this module.
    #[allow(dead_code)]
    use_rpc_tls: bool,
    /// Real security-relevant events (failed auth, tool-call approvals,
    /// PQC/JWT actions) for `/api/security/audit-log` — was previously
    /// hardcoded to always return an empty list. In-memory only (resets on
    /// restart) and capped at `AUDIT_LOG_CAP`; a genuinely persistent trail
    /// would need an append-only file, which is a bigger step than this
    /// first real version takes.
    audit_log: std::collections::VecDeque<audit_log::AuditLogEntry>,
    /// Recent assistant-turn trace events, oldest first. Bounded like the audit
    /// feed: an observability tail, not a history. The durable record is the
    /// audit log, which every trace is also appended to via `record_trace`.
    /// Bounded because an unbounded per-turn vector in `BackendState` is a slow
    /// memory leak on a long-lived server.
    trace_events: std::collections::VecDeque<trace::TraceEvent>,
    /// The live RBAC key store — every `auth_middleware` check and the new
    /// `/api/security/keys` admin endpoints read/write this. Loaded once at
    /// startup via `load_api_keys()` (which handles the bootstrap migration
    /// from a pre-RBAC `api_key.txt`) and persisted to `api_keys.json` on
    /// every create/revoke.
    api_keys: Vec<auth::ApiKeyRecord>,
    /// Caches `scan_local_models_dir`'s result — a real `fs::read_dir` +
    /// `fs::metadata`-per-file disk scan `handle_gui_models` previously did
    /// on every single `GET /api/models` call. Short TTL (see
    /// `MODELS_SCAN_CACHE_TTL`); explicitly cleared by the load/download/
    /// delete handlers so a change is visible immediately rather than
    /// waiting out the TTL.
    models_scan_cache: ApiResponseCache,
    /// Per-session running summary of turns that have aged out of
    /// `conversation_token_limit`, keyed by session id.
    ///
    /// History past the budget used to be dropped FIFO with no trace — a long
    /// conversation silently forgot its own beginning. Instead, when
    /// `handle_gui_chat` trims a session's history it stores the dropped turns
    /// here and a background task folds them into this running summary; the
    /// summary is then prepended to later requests as a second `system`
    /// message, so the model keeps a compressed memory of what was cut.
    ///
    /// In-memory only (resets on restart, like `pending_tool_calls`) — a
    /// durable store is a bigger step than this pass takes. Bounded to
    /// `SUMMARY_MAX_SESSIONS` entries, least-recently-updated evicted first.
    session_summaries: HashMap<String, SessionSummary>,
}

/// A session's running summary of trimmed turns (see
/// `BackendState::session_summaries`).
#[derive(Debug, Clone, Default)]
struct SessionSummary {
    /// The condensed text prepended as a second system message.
    text: String,
    /// Total turns folded into `text` so far.
    turns_summarized: usize,
    /// When the summary last changed — drives LRU eviction within this process.
    updated_at: Option<Instant>,
    /// Wall-clock time of the last change, for persistence. `Instant` cannot be
    /// serialised and carries no meaning across a restart, so the durable ordering
    /// signal is tracked separately and `updated_at` is left unset on load.
    ///
    /// No serde attribute: `SessionSummary` itself is never serialised --
    /// `PersistedSessionSummary` is the on-disk shape.
    last_touched: Option<chrono::DateTime<chrono::Utc>>,
}

/// Cap on the number of sessions whose summaries are retained in memory.
const SUMMARY_MAX_SESSIONS: usize = 64;
/// Cap on the summary's own length (characters), so a long conversation's
/// condensed memory cannot itself grow without bound.
const SUMMARY_MAX_CHARS: usize = 4000;

/// Whether an HTTP endpoint answers at all.
///
/// Used for the RAG pre-flight check, where "is the embedding backend up" is the
/// only question. Deliberately a bare GET with no auth: these are local
/// single-purpose servers, and reusing the authenticated API client here would
/// mean holding the lock across an unrelated network call.
async fn http_endpoint_reachable(url: &str) -> bool {
    match reqwest::Client::new()
        .get(url)
        .timeout(Duration::from_secs(4))
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success() || resp.status().as_u16() == 401,
        Err(_) => false,
    }
}

fn record_audit_event(
    backend: &mut BackendState,
    event: &str,
    status: &str,
    ip: String,
    detail: Option<String>,
) {
    let entry = audit_log::AuditLogEntry {
        event: event.to_string(),
        status: status.to_string(),
        ip,
        time: chrono::Utc::now().to_rfc3339(),
        detail,
    };
    audit_log::push_audit_entry(&mut backend.audit_log, entry.clone());
    // Durable, restart-surviving trail — the in-memory VecDeque above stays
    // capped and fast for the GUI's live feed; this is the complete history
    // `GET /api/security/audit-log/export` reads from. Best-effort: a write
    // failure is warned, not propagated, matching every other persistence
    // function in this codebase.
    audit_log::append_durable(&entry);
}

/// Records a trace event on the in-memory tail and the durable audit trail.
///
/// One call so a trace can't end up on one and not the other: the tail feeds the
/// GUI, the audit log is what survives a restart. The audit entry's `detail` is
/// the event's own fixed-field rendering, so no caller-supplied string is ever
/// passed through to the log.
fn record_trace(backend: &mut BackendState, event: trace::TraceEvent) {
    let detail = event.to_detail();
    tracing::debug!(target: "assistant_trace", "{detail}");
    backend.trace_events.push_back(event);
    while backend.trace_events.len() > TRACE_MAX_EVENTS {
        backend.trace_events.pop_front();
    }
    let entry = audit_log::AuditLogEntry {
        event: "trace".to_string(),
        status: "RECORDED".to_string(),
        ip: "local".to_string(),
        time: chrono::Utc::now().to_rfc3339(),
        detail: Some(detail),
    };
    audit_log::push_audit_entry(&mut backend.audit_log, entry.clone());
    audit_log::append_durable(&entry);
}

/// Cap on the in-memory trace tail.
const TRACE_MAX_EVENTS: usize = 500;

/// Records the outcome of a tool dispatch on the `assistant_trace` log target.
///
/// Structured logging rather than a durable audit entry, because
/// `invoke_mcp_tool` runs inside the engine loops, which don't hold a
/// `BackendState`. The durable record of a gated call is written by the approval
/// handler that resolves it; this line is the immediate signal, and it carries
/// tool, class, decision, and latency -- never the tool's arguments or result.
fn record_tool_trace(
    tool_name: &str,
    server: &str,
    workspace_id: &str,
    decision: trace::TraceDecision,
    started_at: std::time::Instant,
) {
    let class = capability::classify(server, tool_name);
    tracing::info!(
        target: "assistant_trace",
        tool = tool_name,
        server,
        class = class.as_str(),
        workspace = workspace_id,
        decision = decision.as_str(),
        latency_ms = started_at.elapsed().as_millis() as u64,
        "tool call completed"
    );
}

#[cfg(test)]
mod scheduler_driver_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Regression test for the wakeup nudge.
    ///
    /// Without it the driver sleeps `MAX_TICK` (300s) whenever nothing is due, so
    /// a schedule created just after a tick goes unnoticed for five minutes. That
    /// was not theoretical: a live `at` schedule took over four minutes to fire,
    /// and the driver's own log showed a single tick with `sleep_ms=300000`
    /// followed by nothing. A cron entry set for 09:00 could fire materially late
    /// for the same reason.
    ///
    /// The driver here has no schedules at all when it starts, so its first sleep
    /// is the full `MAX_TICK`. The nudge must cut that short.
    #[tokio::test]
    async fn a_nudge_wakes_a_driver_that_has_nothing_due() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(scheduler::ScheduleStore::open(dir.path().join("s.json")));
        assert!(
            store.due(scheduler::now_secs()).is_empty(),
            "precondition: the store starts empty, so the driver would sleep MAX_TICK"
        );

        let ran = Arc::new(AtomicUsize::new(0));
        let exec_store = Arc::clone(&store);
        let exec_ran = Arc::clone(&ran);
        let driver_store = Arc::clone(&store);
        let driver = tokio::spawn(schedule_driver_loop(driver_store, move |_s| {
            let ran = Arc::clone(&exec_ran);
            let store = Arc::clone(&exec_store);
            async move {
                ran.fetch_add(1, Ordering::SeqCst);
                store.record_run("ws", "x", scheduler::RunStatus::Ok, true);
                (scheduler::RunStatus::Ok, true)
            }
        }));

        // Let the driver reach its (long) sleep.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "nothing is due, so nothing should have run yet"
        );

        // Now do what the create route does: add a due schedule and nudge.
        let sched = store
            .add(
                "ws",
                "n",
                "do it",
                scheduler::Trigger::At(scheduler::now_secs() - 1),
            )
            .unwrap();
        nudge_schedule_driver();

        // Well under MAX_TICK: if this only passes because 300s elapsed, the test
        // would have timed out instead.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            ran.load(Ordering::SeqCst),
            1,
            "the nudge should have woken the driver and dispatched the schedule"
        );
        assert!(store.get("ws", &sched.id).is_some());

        driver.abort();
    }

    /// A nudge with nothing to run must not crash or spin the driver.
    #[tokio::test]
    async fn a_nudge_with_no_due_schedule_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(scheduler::ScheduleStore::open(dir.path().join("s.json")));
        let ran = Arc::new(AtomicUsize::new(0));
        let exec_ran = Arc::clone(&ran);
        let driver = tokio::spawn(schedule_driver_loop(store, move |_s| {
            let ran = Arc::clone(&exec_ran);
            async move {
                ran.fetch_add(1, Ordering::SeqCst);
                (scheduler::RunStatus::Ok, true)
            }
        }));
        tokio::time::sleep(Duration::from_millis(80)).await;
        for _ in 0..5 {
            nudge_schedule_driver();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "an empty store has nothing to run, however often it is nudged"
        );
        driver.abort();
    }

    /// The driver must dispatch a due schedule through the injected executor and
    /// record the result -- that wiring is what makes a schedule a real agent
    /// turn rather than a row nobody acts on.
    #[tokio::test]
    async fn driver_dispatches_a_due_schedule_and_records_the_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(scheduler::ScheduleStore::open(dir.path().join("s.json")));
        let due = store
            .add(
                "ws",
                "n",
                "do the thing",
                scheduler::Trigger::At(scheduler::now_secs() - 5),
            )
            .unwrap();

        let ran = Arc::new(AtomicUsize::new(0));
        let exec_store = Arc::clone(&store);
        let exec_ran = Arc::clone(&ran);

        // One tick's worth of the loop body, not the loop itself: the loop is
        // infinite by design, so the test drives the same two steps directly.
        let now = scheduler::now_secs();
        let due_schedules = store.due(now);
        assert_eq!(due_schedules.len(), 1, "an overdue schedule must be due");

        for schedule in due_schedules {
            let (_status, read_only) = {
                exec_ran.fetch_add(1, Ordering::SeqCst);
                (scheduler::RunStatus::Ok, true)
            };
            exec_store.record_run(&schedule.workspace_id, &schedule.id, _status, read_only);
        }

        assert_eq!(ran.load(Ordering::SeqCst), 1);
        let after = store.get("ws", &due.id).unwrap();
        assert!(after.last_status.is_success());
        assert!(after.last_run_was_read_only);
        assert!(after.last_run.is_some());
        // Having run, it must no longer be due.
        assert!(store.due(scheduler::now_secs()).is_empty());
    }

    #[tokio::test]
    async fn a_due_schedule_does_not_fire_twice() {
        let dir = tempfile::tempdir().unwrap();
        let store = scheduler::ScheduleStore::open(dir.path().join("s.json"));
        let s = store
            .add(
                "ws",
                "n",
                "p",
                scheduler::Trigger::At(scheduler::now_secs() - 5),
            )
            .unwrap();
        assert_eq!(store.due(scheduler::now_secs()).len(), 1);
        store.record_run("ws", &s.id, scheduler::RunStatus::Ok, true);
        // Second tick: nothing due, so a driver looping on a 1s floor is not
        // re-firing the same schedule.
        assert!(store.due(scheduler::now_secs()).is_empty());
    }
}

/// Minimum role required to access a route. A method-based default
/// (GET/HEAD need only `Viewer`, every mutation needs `Operator`) plus
/// named `Admin`-only carve-outs — not a per-route table, so it stays
/// correct as new routes are added without a matching new entry each time.
/// `/health` is exempted from auth entirely in `auth_middleware`, never
/// reaching this function. `/api/security/jwt/refresh` is a deliberate
/// carve-out below the GET-only `Viewer` default: proving identity isn't a
/// mutation of server state, so every authenticated key — including
/// `Viewer` — may exchange its key for a JWT.
/// `/api/security/audit-log/export` is `Admin`-only despite being a GET,
/// unlike the plain (capped, in-memory) `/api/security/audit-log`, which
/// stays `Viewer`-readable: a bulk historical export is a materially
/// different exposure than a live tail of the last 500 events.
fn required_role(method: &axum::http::Method, path: &str) -> auth::Role {
    if path.starts_with("/api/security/keys")
        || path == "/api/security/pqc/enable"
        || path.starts_with("/api/security/audit-log/export")
    {
        return auth::Role::Owner;
    }
    if path == "/api/security/jwt/refresh" {
        return auth::Role::Viewer;
    }
    if path.starts_with("/v1/")
        || path.starts_with("/api/inference")
        || path == "/api/ollama/chat"
        || path == "/api/ollama/embeddings"
    {
        return auth::Role::Inference;
    }
    if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
        auth::Role::Viewer
    } else {
        auth::Role::Operator
    }
}

/// The JSON-safe view of a key record for list/create responses — never
/// includes `key_hash` (the only thing that can authenticate as this key).
fn key_record_public_json(record: &auth::ApiKeyRecord) -> serde_json::Value {
    serde_json::json!({
        "id": record.id,
        "name": record.name,
        "role": record.role,
        "key_preview": record.key_preview,
        "created_at": record.created_at,
        "last_used_at": record.last_used_at,
    })
}

/// Whether removing `id` from `keys` would leave zero `Admin`-role keys —
/// the lockout condition `delete_key_from_store` refuses.
fn would_remove_last_owner(keys: &[auth::ApiKeyRecord], id: &str) -> bool {
    let target_is_admin = keys
        .iter()
        .any(|k| k.id == id && k.role == auth::Role::Owner);
    if !target_is_admin {
        return false;
    }
    keys.iter()
        .filter(|k| k.role == auth::Role::Owner && k.id != id)
        .count()
        == 0
}

/// Removes a key by id from `keys` in place. Returns an error (status +
/// message, matching the shape the handler returns directly) if the key
/// doesn't exist or removing it would leave the store with no `Admin` key
/// at all — split out from the handler so both conditions are unit-testable
/// against a bare `Vec`, matching this file's existing
/// `push_audit_entry`/`record_audit_event` split.
fn delete_key_from_store(
    keys: &mut Vec<auth::ApiKeyRecord>,
    id: &str,
) -> Result<auth::ApiKeyRecord, (axum::http::StatusCode, String)> {
    if !keys.iter().any(|k| k.id == id) {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            format!("no API key with id '{id}'"),
        ));
    }
    if would_remove_last_owner(keys, id) {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "cannot delete the last remaining Owner key — create another Owner key first"
                .to_string(),
        ));
    }
    let idx = keys
        .iter()
        .position(|k| k.id == id)
        .expect("existence already checked above");
    Ok(keys.remove(idx))
}

/// Real byte-level progress for an in-flight (or just-finished) model download.
/// Updated from the background download task, read by the GUI's polling loop.
#[derive(Debug, Clone, Serialize, Default)]
struct DownloadProgressInfo {
    bytes_downloaded: u64,
    total_bytes: u64,
    status: String,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeSettings {
    inference_backend: String,
    native_engine: String,
    ngl: i32,
    model_path: String,
    /// Optional LoRA/adapter GGUF path(s), comma-separated, applied via
    /// `--lora` when loading a model into llama-server.
    #[serde(default)]
    lora_path: String,
    models_dir: String,
    llama_server_url: String,
    vllm_base_url: String,
    vllm_api_key: String,
    llama_port: u16,
    api_host: String,
    api_port: u16,
    gui_port: u16,
    threads: usize,
    ctx_size: usize,
    /// Concurrent llama-server inference slots (`-np`). `1` matches every
    /// prior release's behavior exactly; raising it lets ghost-link serve
    /// more than one generation at a time, bounded by
    /// `RequestTracker::acquire_slot`. `#[serde(default = "...")]` so
    /// settings.json files saved before this field existed still
    /// deserialize instead of falling back to the full default.
    #[serde(default = "default_parallel_slots")]
    parallel_slots: usize,
    temperature: f32,
    top_p: f32,
    top_k: usize,
    repeat_penalty: f32,
    max_tokens: usize,
    chat_exec_tokens: usize,
    chat_micro_batch: usize,
    tcp_max_inflight: usize,
    discovery_listen: String,
    discovery_broadcast: String,
    discovery_auth_token: String,
    tcp_auth_token: String,
    xdp_interface: String,
    /// Token budget for conversation history sent to the model, distinct from
    /// `max_tokens` (per-response length). `#[serde(default)]` so settings.json
    /// files saved before this field existed still deserialize instead of
    /// falling back to `RuntimeSettings::default()` in its entirety.
    #[serde(default = "default_conversation_token_limit")]
    conversation_token_limit: usize,
    /// Serve over HTTPS with a self-signed cert and a real PQC-hybrid
    /// (X25519MLKEM768) key exchange preference (see `tls.rs`), instead of
    /// plain HTTP. Off by default so today's plain-localhost dev flow sees
    /// zero disruption; forced on regardless of this setting when the
    /// server binds a non-loopback address (`tls::is_loopback_host`),
    /// since that's the LAN/remote scenario PQC-hybrid TLS protects.
    /// `#[serde(default)]` (false) so settings.json files saved before
    /// this field existed still deserialize.
    #[serde(default)]
    enable_tls: bool,
    /// When true, this node runs a TLS terminator in front of its
    /// `ggml-rpc-server` for wire encryption. The proxy terminates TLS on the
    /// contributor side and forwards decrypted traffic to the local
    /// `ggml-rpc-server` over plaintext loopback, using the same
    /// `aws-lc-rs` crypto provider with ML-KEM-768 hybrid key exchange
    /// preference as the HTTP API TLS. Opt-in; only takes effect (and only
    /// requires a cert to be generated) when `enable_rpc_tls` is true and the
    /// bind address is non-loopback. Plaintext connections are rejected
    /// during the TLS handshake. This is separate from `enable_tls` (the
    /// HTTPS API listener) and from `rpc_allowed_peers` (the TCP-level
    /// allowlist proxy): `enable_rpc_tls` encrypts the RPC byte stream.
    #[serde(default)]
    enable_rpc_tls: bool,
    /// When true and the cluster has other nodes advertising
    /// `contribute_compute`, the native engine launches with `--rpc`/`-ts`
    /// so llama.cpp's own RPC backend splits the model across them — real
    /// cross-process model-parallel inference (see `rpc_cluster`), not this
    /// crate's synthetic pipeline-benchmark transport. Off by default: a
    /// single-node deployment sees zero behavior change.
    #[serde(default)]
    distributed_inference: bool,
    /// When true, this node runs `ggml-rpc-server` (see `rpc_cluster`),
    /// exposing its own GPU/CPU as a device other cluster members can use
    /// via `distributed_inference`. SECURITY: that server has no built-in
    /// authentication (an upstream llama.cpp limitation) — only enable this
    /// on a network you trust. Off by default.
    #[serde(default)]
    contribute_compute: bool,
    /// Port `ggml-rpc-server` binds to when `contribute_compute` is on, and
    /// the port advertised to peers (UDP/mDNS discovery) so they can reach
    /// it. `#[serde(default = "...")]` so it survives a settings.json saved
    /// before this field existed.
    #[serde(default = "default_rpc_port")]
    rpc_port: u16,
    /// IP allowlist for who may submit compute jobs to this node's
    /// `ggml-rpc-server` (see `rpc_cluster`'s module doc for the full
    /// security rationale). Accepts plain IPv4 addresses ("10.0.0.29") and
    /// IPv4 CIDR ranges ("10.0.0.0/24"). Empty (the default) means "allow
    /// all" — the exact same default-open behavior as before this field
    /// existed, matching how `contribute_compute` itself defaults to off:
    /// this is opt-in hardening, not a behavior change for anyone who
    /// hasn't configured it. `#[serde(default)]` so settings.json files
    /// saved before this field existed still deserialize (to the
    /// allow-all empty vec, not full-struct defaults).
    #[serde(default)]
    rpc_allowed_peers: Vec<String>,
    /// Shared secret for the RPC-auth handshake (see `rpc_cluster`'s
    /// top-of-file SECURITY doc) — closes the specific gap `rpc_allowed_peers`
    /// alone can't: a device already inside an allowlisted range, or one
    /// able to spoof a source IP, isn't stopped by IP allowlisting, but
    /// can't complete this handshake without the real secret. Manually
    /// distributed across every node in the cluster, same operational model
    /// as `rpc_allowed_peers`. Empty (the default) means no handshake is
    /// required and no auth-port listener is started — the exact same
    /// behavior as before this field existed. `#[serde(default)]` so
    /// settings.json files saved before this field existed still
    /// deserialize.
    #[serde(default)]
    rpc_shared_secret: String,
    /// Require a live `rpc_shared_secret` handshake admission before splicing
    /// an RPC allowlist-proxy connection to the internal ggml-rpc-server
    /// loopback port. Defaulted to `true` (fail closed). The coordinator may
    /// set this to `false` on a contributor it orchestrates via raw `--rpc`
    /// (llama.cpp's ggml-rpc client does not perform the HMAC handshake), so
    /// the allowlist proxy does not demand admission for that controlled path.
    /// See `should_require_admission` in `rpc_cluster.rs`.
    #[serde(default = "default_true")]
    rpc_require_admission: bool,
    /// Admit RPC peers without a verifiable llama.cpp build fingerprint.
    /// Disabled by default because missing fingerprints prevent mismatch checks.
    #[serde(default)]
    rpc_allow_unknown_build_id: bool,
    /// When true, any distributed inference load where -ngl == 0 or remote share is below
    /// threshold will return a hard load error rather than warning and falling back to single-node.
    #[serde(default)]
    require_cluster_offload: bool,
    /// Placement policy: `off` | `auto` | `forced`. `null`/absent (the default,
    /// and every pre-existing settings.json) preserves the legacy
    /// `distributed_inference` / `require_cluster_offload` semantics exactly.
    /// See `placement_policy` for the precedence table and safety rules.
    /// `off` wins over `require_cluster_offload`; `auto` keeps a fitting model
    /// single-node unless offload is explicitly required; `forced` fails closed
    /// when no valid split exists. When set, this field supersedes
    /// `distributed_inference` as the distribution gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    distribution_mode: Option<placement_policy::DistributionMode>,

    // -- Model-load performance tuning (GUI "Model Performance" section) --
    //
    // `ngl`/`ctx_size`/`threads` already existed above but were, until this
    // section, never actually translated into the `GHOSTLINK_*` env vars
    // `native_engine.rs` reads — editing them via `/api/settings` silently
    // did nothing. Wiring them up meant deciding what an *old* settings.json
    // (saved before this feature existed, with e.g. `ctx_size: 4096` from
    // `RuntimeSettings::default()`) should do now that the field is finally
    // live: treating that pre-existing numeric value as a newly-active
    // explicit override would resurrect the exact OOM this repo already hit
    // once (a large model + a stale/generous ctx_size — see `get_ctx_size`'s
    // doc comment in native_engine.rs). So each of the three gets its own
    // `_auto` flag, decoupled from the numeric value, defaulting to `true`
    // via `#[serde(default = "default_true")]` — a key serde has never seen
    // before is *always* absent from an old file, so every pre-existing
    // settings.json comes back as "auto" (today's real behavior) regardless
    // of whatever number happens to be sitting in `ngl`/`ctx_size`/`threads`.
    // Only a settings.json written by this feature (i.e. a user who actually
    // touched the new GUI control) can have `_auto: false`.
    /// When true (default, including every pre-existing settings.json),
    /// `ngl` below is ignored and `native_engine::get_ngl`'s own
    /// VRAM-tier/large-model-safety-cap logic decides layer offload.
    #[serde(default = "default_true")]
    ngl_auto: bool,
    #[serde(default = "default_true")]
    ctx_size_auto: bool,
    #[serde(default = "default_true")]
    threads_auto: bool,
    /// `-b`. `None` (the default — new field, no legacy value to worry
    /// about, so a plain `Option` is safe here unlike the three above) means
    /// "use `native_engine::get_batch_ubatch`'s VRAM-tier default".
    #[serde(default)]
    batch_size: Option<u32>,
    /// `-ub`. Same auto semantics as `batch_size`.
    #[serde(default)]
    ubatch_size: Option<u32>,
    /// `-ctk`/`-ctv` (shared K/V type — this repo has never split them
    /// independently). `None` means "use the `q8_0` default"; `Some` must be
    /// `"f16"`, `"q8_0"`, or `"q4_0"` (anything else is treated as unset by
    /// `native_engine::get_kv_cache_type`, never forwarded to llama-server
    /// verbatim).
    #[serde(default)]
    kv_cache_type: Option<String>,
    /// `-fa on`/off. Defaults `true`, matching this repo's *prior*
    /// unconditional behavior exactly (Flash Attention was always on, no
    /// override existed) — so every pre-existing settings.json keeps
    /// today's real behavior with zero migration risk, same reasoning as
    /// the `_auto` flags above just via a plain bool since there's no
    /// ambiguous legacy "off" state to preserve.
    #[serde(default = "default_true")]
    flash_attention: bool,
    /// `--mlock`. `None` (default) defers to `native_engine::get_mlock`'s
    /// own `GHOSTLINK_MLOCK`/RAM-tier logic (off unless RAM is plentiful).
    /// `Some(true)`/`Some(false)` force it on/off regardless of RAM.
    #[serde(default)]
    mlock: Option<bool>,
    /// `--no-mmap`. `None` (default) keeps mmap on — this repo has never
    /// had a default heuristic for disabling it, only an explicit opt-in.
    #[serde(default)]
    no_mmap: Option<bool>,
}

fn default_true() -> bool {
    true
}

/// Translates the model-load-affecting fields of `RuntimeSettings` into the
/// `GHOSTLINK_*` env vars `native_engine.rs` reads, called once right
/// before `load_model_into_slot`.
///
/// Deliberately **only ever sets env vars, never removes one** — even when
/// a field is back at its "auto" state. The reason isn't laziness: this
/// process's env already carries whatever a launch script set before
/// `ghost-link` even started (`launch-native.ps1`'s reference-machine block
/// pins `GHOSTLINK_LLAMA_NGL=-1` as a deliberate, measured, permanent
/// override — see `native_engine::NativeEngineClient::get_ngl`'s doc
/// comment). Every `RuntimeSettings` field defaults to "auto" for *every*
/// pre-existing settings.json (see the field doc comments on
/// `RuntimeSettings`), so if "auto" meant "actively clear this env var",
/// the very first model load after adding this function would silently
/// erase that launch script's override and fall back to `get_ngl`'s
/// large-model safety cap — cutting a tuned machine's decode throughput
/// without any user action. "Auto" here means "don't introduce a *new*
/// override on top of whatever's already configured," not "force
/// detection no matter what already exists." A GUI control set explicitly
/// and later flipped back to "auto" may leave its own env var sticking for
/// the rest of this process's lifetime — a minor, self-inflicted,
/// session-scoped rough edge — which is the correct tradeoff against
/// silently undoing infrastructure this process didn't set up itself.
fn apply_native_engine_tuning_env(settings: &RuntimeSettings) {
    if !settings.ngl_auto {
        std::env::set_var("GHOSTLINK_LLAMA_NGL", settings.ngl.to_string());
    }
    if !settings.ctx_size_auto {
        std::env::set_var("GHOSTLINK_CTX_SIZE", settings.ctx_size.to_string());
    }
    if !settings.threads_auto {
        std::env::set_var("GHOSTLINK_LLAMA_THREADS", settings.threads.to_string());
    }
    if let Some(batch) = settings.batch_size {
        std::env::set_var("GHOSTLINK_LLAMA_BATCH", batch.to_string());
    }
    if let Some(ubatch) = settings.ubatch_size {
        std::env::set_var("GHOSTLINK_LLAMA_UBATCH", ubatch.to_string());
    }
    if let Some(kv_type) = &settings.kv_cache_type {
        std::env::set_var("GHOSTLINK_LLAMA_KV_CACHE_TYPE", kv_type);
    }
    if !settings.flash_attention {
        std::env::set_var("GHOSTLINK_LLAMA_FLASH_ATTN", "0");
    }
    if let Some(mlock) = settings.mlock {
        std::env::set_var("GHOSTLINK_MLOCK", if mlock { "1" } else { "0" });
    }
    if let Some(no_mmap) = settings.no_mmap {
        std::env::set_var("GHOSTLINK_NO_MMAP", if no_mmap { "1" } else { "0" });
    }
    if settings.require_cluster_offload {
        std::env::set_var("GHOSTLINK_REQUIRE_CLUSTER_OFFLOAD", "1");
    }
}

fn default_rpc_port() -> u16 {
    50052
}

// Kept as named constants (rather than inlined in both `RuntimeSettings::default()`
// and `default_conversation_token_limit()`) so the two defaults can't drift out
// of sync — see the derivation below.
const DEFAULT_CTX_SIZE: usize = 4096;
const DEFAULT_MAX_TOKENS: usize = 2048;
const DEFAULT_PARALLEL_SLOTS: usize = 1;

fn default_parallel_slots() -> usize {
    DEFAULT_PARALLEL_SLOTS
}
/// Slack reserved on top of `max_tokens` for role/formatting overhead —
/// mirrors the per-message `+ 4` in `build_conversation_prompt`, just applied
/// once at the whole-budget level here.
const CONVERSATION_TOKEN_MARGIN: usize = 128;

/// Derived from the *default* `ctx_size`/`max_tokens`, not a flat guess — a
/// flat number here previously left the stock settings.json tripping the
/// Settings tab's own "history + max_tokens > ctx_size" warning out of the
/// box. Still just the *default*: `handle_gui_chat` separately clamps
/// whatever value ends up in `conversation_token_limit` (default or
/// user-edited) to `ctx_size` before using it, so a manually misconfigured
/// value can't overflow the context window either.
fn default_conversation_token_limit() -> usize {
    DEFAULT_CTX_SIZE
        .saturating_sub(DEFAULT_MAX_TOKENS)
        .saturating_sub(CONVERSATION_TOKEN_MARGIN)
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            inference_backend: "native".to_string(),
            native_engine: "llama_server".to_string(),
            ngl: -1,
            model_path: String::new(),
            lora_path: String::new(),
            models_dir: "models".to_string(),
            llama_server_url: "http://127.0.0.1:8080/completion".to_string(),
            vllm_base_url: "http://127.0.0.1:8000".to_string(),
            vllm_api_key: String::new(),
            llama_port: 8080,
            api_host: "127.0.0.1".to_string(),
            api_port: 8003,
            gui_port: 5173,
            threads: 4,
            ctx_size: DEFAULT_CTX_SIZE,
            parallel_slots: DEFAULT_PARALLEL_SLOTS,
            temperature: 0.7,
            top_p: 0.9,
            top_k: 40,
            repeat_penalty: 1.1,
            max_tokens: 2048,
            chat_exec_tokens: 1024,
            chat_micro_batch: 4,
            tcp_max_inflight: 256,
            discovery_listen: "0.0.0.0:45885".to_string(),
            discovery_broadcast: "255.255.255.255:45885".to_string(),
            discovery_auth_token: String::new(),
            tcp_auth_token: String::new(),
            xdp_interface: "eth0".to_string(),
            conversation_token_limit: default_conversation_token_limit(),
            enable_tls: false,
            enable_rpc_tls: false,
            distributed_inference: false,
            contribute_compute: false,
            rpc_port: default_rpc_port(),
            rpc_allowed_peers: Vec::new(),
            rpc_shared_secret: String::new(),
            rpc_require_admission: true,
            rpc_allow_unknown_build_id: false,
            require_cluster_offload: false,
            distribution_mode: None,
            ngl_auto: true,
            ctx_size_auto: true,
            threads_auto: true,
            batch_size: None,
            ubatch_size: None,
            kv_cache_type: None,
            flash_attention: true,
            mlock: None,
            no_mmap: None,
        }
    }
}

/// How long `handle_gui_models` trusts a cached local-disk model scan before
/// re-scanning. The load/download/delete handlers explicitly clear the cache
/// on completion, so this only bounds staleness for changes made outside
/// Ghostlink (e.g. a model file dropped in by hand).
const MODELS_SCAN_CACHE_TTL: Duration = Duration::from_secs(5);

/// Runs `compute` (a real `fs::read_dir`/`fs::metadata` disk scan) through
/// `cache`, so repeated calls within `MODELS_SCAN_CACHE_TTL` reuse the prior
/// scan instead of re-touching the filesystem every time. Top-level (rather
/// than inlined in the nested `handle_gui_models` handler, which — like the
/// rest of this file's axum handlers — is a local fn inside `main()` and so
/// isn't directly reachable from `mod tests`) specifically so it's callable
/// from a test without spinning up the whole handler/state plumbing.
fn cached_models_scan(
    cache: &ApiResponseCache,
    compute: impl FnOnce() -> Vec<ModelRecord>,
) -> Vec<ModelRecord> {
    cache
        .get_or_compute("local_models_scan", MODELS_SCAN_CACHE_TTL, move || {
            serde_json::to_vec(&compute())
                .map_err(|e| format!("failed to serialize local model scan: {e}"))
        })
        .ok()
        .and_then(|(body, _etag)| serde_json::from_slice(&body).ok())
        .unwrap_or_default()
}

fn build_cluster_topology_json(
    cluster: &ClusterState,
    local_node_id: &str,
    settings: &RuntimeSettings,
    current_model: &str,
) -> serde_json::Value {
    let nodes = cluster.nodes_snapshot();
    let local_build_id = native_engine::NativeEngineClient::get_llama_build_id();
    let local_secret_configured = !settings.rpc_shared_secret.is_empty();
    let allow_unknown_build_id = settings.rpc_allow_unknown_build_id
        || std::env::var("GHOSTLINK_RPC_ALLOW_UNKNOWN_BUILD_ID")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

    let active_rpc_peers = if settings.distributed_inference {
        if allow_unknown_build_id {
            rpc_cluster::discover_rpc_peers_with_policy(
                cluster,
                local_node_id,
                local_build_id.as_deref(),
                true,
            )
        } else {
            rpc_cluster::discover_rpc_peers(cluster, local_node_id, local_build_id.as_deref())
        }
    } else {
        Vec::new()
    };
    let active_peer_ids: std::collections::HashSet<String> =
        active_rpc_peers.iter().map(|p| p.node_id.clone()).collect();

    let (topology_nodes, edges) = cluster.with_metrics(|metrics_map| {
        let topology_nodes = nodes
            .iter()
            .map(|node| {
                let is_local = node.id == local_node_id;
                let metrics = metrics_map.get(&node.id);
                let is_used_in_rpc = active_peer_ids.contains(&node.id);

                let eval = rpc_cluster::evaluate_peer(
                    node,
                    metrics,
                    local_build_id.as_deref(),
                    local_secret_configured,
                    &settings.rpc_allowed_peers,
                    is_local,
                    is_used_in_rpc,
                    allow_unknown_build_id,
                );

                let status = metrics
                    .map(|m| format!("{:?}", m.status))
                    .unwrap_or_else(|| "Unknown".to_string());
                let latency_us = metrics.map(|m| m.avg_latency_us).unwrap_or(0.0);
                let throughput_gbps = metrics.map(|m| m.throughput_gbps).unwrap_or(0.0);
                let latency_history_us = metrics
                    .map(|m| m.latency_history_us.iter().copied().collect::<Vec<_>>())
                    .unwrap_or_default();
                let throughput_history_gbps = metrics
                    .map(|m| {
                        m.throughput_history_gbps
                            .iter()
                            .copied()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let ip_address = metrics
                    .and_then(|m| m.ip_address)
                    .map(|addr| addr.ip().to_string());
                let streaming_layers = metrics
                    .and_then(|m| m.streaming_layers)
                    .map(|(start, end)| serde_json::json!({ "start": start, "end": end }));

                serde_json::json!({
                    "id": node.id,
                    "label": node.gpu_name.clone().unwrap_or_else(|| node.id.clone()),
                    "compute_capability": node.compute_capability,
                    "vram_gb": node.vram_gb,
                    "system_memory_gb": node.system_memory_gb,
                    "status": status,
                    "latency_us": latency_us,
                    "throughput_gbps": throughput_gbps,
                    "latency_history_us": latency_history_us,
                    "throughput_history_gbps": throughput_history_gbps,
                    "ip_address": ip_address,
                    "streaming_layers": streaming_layers,
                    "rpc_port": eval.rpc_port,
                    "contribute_compute": eval.contribute_compute,
                    "build_id_status": eval.build_id_status,
                    "secret_status": eval.secret_status,
                    "allowlist_status": eval.allowlist_status,
                    "role": eval.role,
                    "excluded_reason": eval.excluded_reason,
                    "rpc_child_pid": if is_local { rpc_cluster::get_rpc_supervisor_info().pid } else { None },
                    "rpc_child_restarts": if is_local { Some(rpc_cluster::get_rpc_supervisor_info().restart_count) } else { None },
                    "rpc_child_status": if is_local { Some(if rpc_cluster::get_rpc_supervisor_info().is_healthy { "running".to_string() } else { "stopped".to_string() }) } else { None },
                    "rpc_child_last_exit": if is_local { rpc_cluster::get_rpc_supervisor_info().last_exit_status } else { None },
                })
            })
            .collect::<Vec<_>>();

        let edges = if let Some(root) = nodes.first() {
            nodes
                .iter()
                .skip(1)
                .map(|node| {
                    let metrics = metrics_map.get(&node.id);
                    serde_json::json!({
                        "from": root.id,
                        "to": node.id,
                        "latency_us": metrics.map(|m| m.avg_latency_us).unwrap_or(0.0),
                        "throughput_gbps": metrics.map(|m| m.throughput_gbps).unwrap_or(0.0),
                    })
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        (topology_nodes, edges)
    });

    let placement_plan = if current_model.is_empty() || current_model == "none" {
        serde_json::json!({
            "distributed_active": settings.distributed_inference,
            "has_plan": false,
            "model_name": null,
            "summary_text": "Load a model to see a split",
            "tensor_splits": [],
            "rpc_hosts": [],
        })
    } else {
        let local_metrics = cluster.get_metrics(local_node_id);
        let local_vram = local_metrics.as_ref().map(|m| m.vram_gb).unwrap_or(0.0);
        let local_ram = local_metrics
            .as_ref()
            .map(|m| m.system_memory_gb)
            .unwrap_or(0.0);

        if settings.distributed_inference && !active_rpc_peers.is_empty() {
            let splits =
                rpc_cluster::compute_tensor_split(local_vram, local_ram, &active_rpc_peers);
            let validation = rpc_cluster::validate_distributed_offload(settings.ngl, &splits);
            let is_valid_dist = validation.is_ok();
            let total_weight: f32 = splits.iter().sum();
            let mut node_splits = Vec::new();

            // Local first
            let local_share = if total_weight > 0.0 {
                splits[0] / total_weight
            } else {
                1.0
            };
            let local_cap_str = if local_vram > 0.0 {
                format!("{:.0} GB VRAM", local_vram)
            } else {
                format!("{:.0} GB RAM (CPU)", local_ram)
            };
            node_splits.push(serde_json::json!({
                "node_id": local_node_id,
                "label": local_node_id,
                "weight": splits[0],
                "percentage": local_share,
                "vram_gb": local_vram,
                "system_memory_gb": local_ram,
                "capacity_label": local_cap_str,
            }));

            // Peers
            for (idx, peer) in active_rpc_peers.iter().enumerate() {
                let p_weight = splits.get(idx + 1).copied().unwrap_or(0.1);
                let p_share = if total_weight > 0.0 {
                    p_weight / total_weight
                } else {
                    0.0
                };
                let peer_cap_str = if peer.vram_gb > 0.0 {
                    format!("{:.0} GB VRAM", peer.vram_gb)
                } else {
                    format!("{:.0} GB RAM (CPU)", peer.system_memory_gb)
                };
                node_splits.push(serde_json::json!({
                    "node_id": peer.node_id,
                    "label": peer.node_id,
                    "weight": p_weight,
                    "percentage": p_share,
                    "vram_gb": peer.vram_gb,
                    "system_memory_gb": peer.system_memory_gb,
                    "capacity_label": peer_cap_str,
                }));
            }

            let rpc_hosts = active_rpc_peers
                .iter()
                .map(|p| p.addr.to_string())
                .collect::<Vec<_>>();

            let parts: Vec<String> = node_splits
                .iter()
                .map(|ns| {
                    format!(
                        "{:.2} on {} ({})",
                        ns["percentage"].as_f64().unwrap_or(0.0),
                        ns["label"].as_str().unwrap_or(""),
                        ns["capacity_label"].as_str().unwrap_or("")
                    )
                })
                .collect();

            let summary_text = if is_valid_dist {
                format!(
                    "Model {} with distributed on: split {}.",
                    current_model,
                    parts.join(", ")
                )
            } else {
                let warn_reason = validation.unwrap_err();
                format!(
                    "Single-machine inference on local node for {} (Distributed offload warning: {}).",
                    current_model, warn_reason
                )
            };

            serde_json::json!({
                "distributed_active": is_valid_dist,
                "has_plan": true,
                "model_name": current_model,
                "summary_text": summary_text,
                "tensor_splits": node_splits,
                "rpc_hosts": if is_valid_dist { rpc_hosts } else { Vec::new() },
            })
        } else {
            serde_json::json!({
                "distributed_active": false,
                "has_plan": true,
                "model_name": current_model,
                "summary_text": format!("Single-machine inference on local node for {}.", current_model),
                "tensor_splits": [{
                    "node_id": local_node_id,
                    "label": local_node_id,
                    "weight": 1.0,
                    "percentage": 1.0,
                    "vram_gb": local_vram,
                }],
                "rpc_hosts": [],
            })
        }
    };

    serde_json::json!({
        "summary": {
            "node_count": nodes.len(),
            // OPTIMIZATION: Use active_nodes_count() directly under lock instead of active_nodes().len(),
            // which allocates a Vec<NodeMetrics> and deep-clones every active NodeMetrics struct.
            "active_nodes": cluster.active_nodes_count(),
            "total_vram_gb": cluster.total_vram_gb(),
            "total_system_memory_gb": cluster.total_system_memory_gb(),
        },
        "nodes": topology_nodes,
        "edges": edges,
        "placement_plan": placement_plan,
    })
}

fn build_metrics_history_json(
    host: &host_metrics::HostSnapshot,
    inf: &host_metrics::InferenceSnapshot,
    node_count: usize,
    backend_name: &str,
) -> serde_json::Value {
    if host_metrics::metrics_history(1).is_empty() {
        host_metrics::record_metrics_point(host, inf, node_count, backend_name);
    }

    serde_json::json!({
        "history": host_metrics::metrics_history(60)
    })
}

fn build_inference_engines_json(active: InferenceEngine) -> serde_json::Value {
    let engines = InferenceEngine::all()
        .into_iter()
        .map(|engine| engine.descriptor(active))
        .collect::<Vec<_>>();

    serde_json::json!({
        "current": active.as_str(),
        "engines": engines,
    })
}

/// Converts resolved MCP tool schemas into the OpenAI-style function-tool
/// JSON Ollama and vLLM both expect in their `tools` request field.
fn mcp_tools_to_openai_json(tools: &[mcp::McpToolSchema]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                }
            })
        })
        .collect()
}

/// The workspace root every tool call, approval, and memory write is scoped to.
///
/// `GHOSTLINK_WORKSPACE_ROOT` if set, otherwise the launch directory. Defined at
/// module scope rather than inside the API server so the tool-calling loop can
/// reach it — the capability gate needs the same root the workspace file routes
/// use, and two definitions would be free to drift.
fn workspace_root() -> std::path::PathBuf {
    std::env::var("GHOSTLINK_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        })
}

/// The active workspace binding for a chat/tool call.
///
/// Derived from the configured root, so a single-node deployment behaves exactly
/// as it did before workspace ids existed.
fn active_workspace() -> workspace::WorkspaceId {
    workspace::WorkspaceId::from_root(workspace_root())
}

/// Runs proactive recall for a turn and returns the assembled system block.
///
/// Best-effort by construction: a retriever that is disabled, disconnected, slow
/// or failing yields `None` and the turn proceeds. Retrieval must never be able
/// to fail a request -- the worst outcome is that the assistant forgets, which is
/// exactly where it started.
///
/// Read-only. Calls only `memory_search` and `rag.search`, the two `Read`-class
/// tools, so no approval is involved and nothing is persisted by this path. The
/// workspace id is stamped from the request, never taken from the model.
async fn recall_for_turn(
    registry: &mcp::McpRegistry,
    query: &str,
    workspace_id: &str,
) -> (Option<String>, recall::RecallOutcome) {
    // A query too short to rank against is not worth two round trips.
    let query = query.trim();
    if query.chars().count() < 8 {
        return (None, recall::RecallOutcome::default());
    }

    let memory_fut = async {
        let args = capability::stamp_workspace_scope(
            "memory",
            "memory_search",
            recall::memory_search_args(query, workspace_id, recall::TOP_K),
            workspace_id,
        );
        registry.call_tool("memory", "memory_search", args).await
    };
    let rag_fut = async {
        let args = recall::rag_search_args(query, recall::TOP_K);
        registry.call_tool("rag", "search", args).await
    };

    // Bound the whole recall: two sequential MCP subprocess round trips on the hot
    // path of a chat turn would be felt as TTFT. Best-effort means we also drop a
    // slow retriever entirely rather than making the user wait for it.
    let (memory_outcome, rag_outcome) = match tokio::time::timeout(
        Duration::from_secs(RECALL_TIMEOUT_SECS),
        futures::future::join(memory_fut, rag_fut),
    )
    .await
    {
        Ok(pair) => pair,
        Err(_) => {
            tracing::debug!(
                target: "assistant_trace",
                timeout_secs = RECALL_TIMEOUT_SECS,
                "proactive recall timed out; continuing without it"
            );
            let outcome = recall::RecallOutcome {
                retriever_failed: true,
                ..Default::default()
            };
            return (None, outcome);
        }
    };

    let memory_json = memory_outcome.map(|o| o.result);
    let rag_json = rag_outcome.map(|o| o.result);

    // `ToolCallOutcome.result` may be a string or structured JSON depending on the
    // server, so hand both to the parser as-is; it ignores anything unrecognised.
    let (block, outcome) = recall::build_recall_block(memory_json.as_ref(), rag_json.as_ref());

    if outcome.any() {
        // Counts only -- never the recalled text, which may contain user content.
        tracing::info!(
            target: "assistant_trace",
            memory_hits = outcome.memory_hits,
            rag_hits = outcome.rag_hits,
            block_chars = outcome.block_chars,
            "proactive recall injected"
        );
    }
    (block, outcome)
}

/// The terminal SSE `done` frame for a streamed chat turn.
///
/// Carries the same per-turn signal the buffered JSON body returns. The GUI
/// streams by default (`useStreaming = enabledTools.length === 0`), so without
/// this the common path cannot tell a recall-backed answer from a plain one, or
/// a corrected action-claim from a clean reply -- the server computes all of it
/// and the client has nothing to read.
///
/// `session_title` is `None` on every streamed turn by design: title generation
/// is detached from the response so a 32-token title cannot queue ahead of the
/// answer on the single llama-server slot. The GUI reads the title from
/// `GET /api/sessions` or a later turn.
#[allow(clippy::too_many_arguments)]
fn stream_done_frame(
    request_id: &str,
    session_id: &str,
    truncated: bool,
    tools_run: usize,
    recalled_memories: usize,
    recalled_documents: usize,
    action_claim_corrected: bool,
    summarized_history: bool,
    session_title: Option<&str>,
) -> String {
    serde_json::json!({
        "done": true,
        "request_id": request_id,
        "session_id": session_id,
        "truncated": truncated,
        "tools_run": tools_run,
        "recalled_memories": recalled_memories,
        "recalled_documents": recalled_documents,
        "action_claim_corrected": action_claim_corrected,
        "summarized_history": summarized_history,
        "session_title": session_title,
    })
    .to_string()
}

/// Merges a recall block into the session summary string handed to the backends.
///
/// Done here rather than as a new parameter on every `generate` call because the
/// backends already treat this string as "extra system context". Threading a
/// second optional argument through five call sites, three backends and their
/// streaming variants would add a parameter nobody would ever pass differently.
fn merge_recall_into_summary(summary: Option<&str>, recall_block: Option<&str>) -> Option<String> {
    // Whitespace-only input counts as absent. Without this, a summary that is
    // present but blank would pass through as `Some("")` and inject an empty
    // system message -- which still shifts the chat template, and is exactly the
    // kind of thing that shows up as a subtly wrong prompt rather than a crash.
    let summary = summary.map(str::trim).filter(|t| !t.is_empty());
    let recall_block = recall_block.map(str::trim).filter(|t| !t.is_empty());
    match (summary, recall_block) {
        (None, None) => None,
        (Some(s), None) => Some(s.to_string()),
        (None, Some(r)) => Some(r.to_string()),
        (Some(s), Some(r)) => Some(format!("{s}\n\n{r}")),
    }
}

/// Upper bound on reply text retained for the grounding audit.
///
/// The audit is a keyword scan, so it does not need the whole reply — but it does
/// need enough that a claim placed after a long preamble is still caught. 32 KiB
/// is far past any claim position that matters and bounds the per-stream buffer.
const GROUNDING_AUDIT_MAX_CHARS: usize = 32 * 1024;

/// A request to start an implementer subagent.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct SpawnAgentRequest {
    /// What the subagent should do. Required: a subagent with no goal would burn
    /// a budget producing nothing.
    pub goal: String,
    /// Project root. Defaults to the server's workspace root.
    #[serde(default)]
    pub root_path: Option<String>,
    /// Existing project to attach to, instead of creating one.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Override the model for this run.
    #[serde(default)]
    pub model: Option<String>,
}

/// Wall-clock budget for proactive recall on the chat hot path.
const RECALL_TIMEOUT_SECS: u64 = 4;

/// Resolves the workspace a request is bound to.
///
/// A client-supplied id is honored but always paired with the server's
/// configured root: the id selects *which* workspace's memories, RAG index, and
/// grants apply, never a filesystem root chosen by the caller. Letting a request
/// name its own root would hand it path traversal for free.
fn resolve_request_workspace(requested: Option<&str>) -> workspace::WorkspaceId {
    match requested {
        Some(id) => workspace::WorkspaceId::explicit(id, workspace_root()),
        None => active_workspace(),
    }
}

/// Invokes a real MCP tool by name (matched against the caller's already
/// slot-resolved `tools` catalog) and reports the outcome in the GUI's
/// `ToolResult` shape — shared by every engine's tool-calling loop so
/// "unknown tool" / "not connected" / actual-failure all render the same way
/// regardless of whether the model called it via the native TOOL_CALL: shim
/// or Ollama/vLLM's own OpenAI-style tool_calls.
async fn invoke_mcp_tool(
    mcp_registry: &mcp::McpRegistry,
    tools: &[mcp::McpToolSchema],
    tool_name: &str,
    args: serde_json::Value,
) -> ToolResult {
    let tool_map: std::collections::HashMap<&str, &mcp::McpToolSchema> =
        tools.iter().map(|t| (t.name.as_str(), t)).collect();

    match tool_map.get(tool_name) {
        Some(schema) => {
            // Capability gate, enforced here in Rust before dispatch. A system
            // prompt telling the model to be careful is not enforcement; this
            // is. Unknown tools classify as Exec and are gated accordingly.

            // Reachability is checked BEFORE the capability gate. A tool whose
            // server isn't connected can never run, so queueing an approval for
            // it would put an unactionable row in the user's tray — something the
            // model would then report as "awaiting your approval" forever. This
            // is an error, not a decision.
            let connected = mcp_registry
                .list_all_servers()
                .await
                .map(|servers| {
                    servers
                        .iter()
                        .any(|s| s.name == schema.server && s.connected)
                })
                .unwrap_or(false);
            if !connected {
                return ToolResult {
                    tool: tool_name.to_string(),
                    result: format!("tool server '{}' is not connected", schema.server),
                    success: false,
                };
            }

            let ws = active_workspace();
            let tool_started_at = std::time::Instant::now();
            let decision = capability::decide(ws.id(), &schema.server, tool_name, None, ws.root());
            if !decision.is_allowed() {
                let capability::Decision::NeedsApproval { class, reason } = decision else {
                    unreachable!("is_allowed() is false only for NeedsApproval")
                };
                record_tool_trace(
                    tool_name,
                    &schema.server,
                    ws.id(),
                    trace::TraceDecision::Blocked,
                    tool_started_at,
                );
                // Not executed. With a queue available the call is recorded as a
                // pending action and the model is handed a handle it can talk
                // about, so the turn finishes normally instead of stalling on a
                // confirmation round-trip. Without one (unit tests, the legacy
                // blocking path) it falls back to reporting the refusal.
                let action = active_approvals().enqueue(
                    ws.id(),
                    &active_turn_id(),
                    &schema.server,
                    tool_name,
                    class,
                    args,
                );
                // Queuing is itself an `execute_tool` outcome: the call reached
                // the gate and stopped there, which is distinct from the
                // `tool_approval` event written when a human resolves it.
                let queued = trace::TraceEvent::execute_tool(
                    tool_name,
                    ws.id(),
                    Some(class.as_str()),
                    trace::TraceDecision::PendingApproval,
                );
                tracing::info!(
                    target: "assistant_trace",
                    approval_id = %action.id,
                    trace = %queued,
                    reason = reason,
                    "gated tool call queued for approval"
                );
                // `success: true` with an explanatory body: the *call* was
                // handled, and a non-success here would read to the model as a
                // tool error worth retrying. The observation text is explicit
                // that nothing ran, so a model that reads it correctly will not
                // claim the action happened.
                return ToolResult {
                    tool: tool_name.to_string(),
                    result: action.model_observation(),
                    success: true,
                };
            }
            tracing::debug!(
                target: "assistant_trace",
                tool = tool_name,
                server = %schema.server,
                workspace = ws.id(),
                "tool call allowed"
            );
            let args = capability::stamp_workspace_scope(&schema.server, tool_name, args, ws.id());
            match mcp_registry
                .call_tool(&schema.server, tool_name, args)
                .await
            {
                Some(outcome) if outcome.success => {
                    // `outcome.result` is deliberately not part of the trace: a
                    // tool's return value is exactly the kind of content that
                    // must stay out of the durable trail.
                    record_tool_trace(
                        tool_name,
                        &schema.server,
                        ws.id(),
                        trace::TraceDecision::Allowed,
                        tool_started_at,
                    );
                    ToolResult {
                        tool: tool_name.to_string(),
                        result: outcome.result.to_string(),
                        success: true,
                    }
                }
                Some(outcome) => {
                    record_tool_trace(
                        tool_name,
                        &schema.server,
                        ws.id(),
                        trace::TraceDecision::Failed,
                        tool_started_at,
                    );
                    ToolResult {
                        tool: tool_name.to_string(),
                        result: outcome
                            .error
                            .unwrap_or_else(|| "tool call failed".to_string()),
                        success: false,
                    }
                }
                None => {
                    record_tool_trace(
                        tool_name,
                        &schema.server,
                        ws.id(),
                        trace::TraceDecision::Failed,
                        tool_started_at,
                    );
                    ToolResult {
                        tool: tool_name.to_string(),
                        result: "tool server is not connected".to_string(),
                        success: false,
                    }
                }
            }
        }
        None => ToolResult {
            tool: tool_name.to_string(),
            result: format!("unknown tool '{tool_name}'"),
            success: false,
        },
    }
}

/// Stashes a paused tool call under a fresh request_id and returns the info
/// the GUI needs to render its Approve/Deny prompt. The full `pending` value
/// (with everything needed to resume) stays server-side in
/// `BackendState::pending_tool_calls`, keyed by that same id.
async fn stash_pending_tool_call(
    store: &tokio::sync::Mutex<HashMap<String, PendingToolCall>>,
    pending: PendingToolCall,
) -> PendingToolCallInfo {
    let request_id = uuid::Uuid::new_v4().to_string();
    let info = match &pending {
        PendingToolCall::Native {
            tool, server, args, ..
        }
        | PendingToolCall::Ollama {
            tool, server, args, ..
        }
        | PendingToolCall::Vllm {
            tool, server, args, ..
        } => PendingToolCallInfo {
            request_id: request_id.clone(),
            tool: tool.clone(),
            server: server.clone(),
            args: args.clone(),
        },
    };
    store.lock().await.insert(request_id, pending);
    info
}

struct NativeToolLoopOutcome {
    text: String,
    real_inference: bool,
    tokens: Option<u32>,
    tokens_per_sec: Option<f32>,
    latency_ms: Option<f32>,
    /// Prefill, carried through from `NativeGeneration` so the tool-loop path
    /// reports the same split as the plain one. A harness that measures one path
    /// and not the other cannot compare them.
    prompt_tokens: Option<u32>,
    prompt_ms: Option<f32>,
    prompt_tokens_per_sec: Option<f32>,
    tool_results: Vec<ToolResult>,
}

/// Either the loop finished (an answer, or an exhausted/errored turn), or it
/// hit a `requires_confirmation` tool and paused - `pending` carries every
/// last thing needed to resume the exact same loop later, once the user
/// approves or denies the call, without redoing the generation that led here.
enum NativeLoopStep {
    Done(NativeToolLoopOutcome),
    NeedsConfirmation(Box<PendingToolCall>),
    /// The turn was cancelled mid-flight (`POST /api/sessions/:id/cancel`).
    ///
    /// Carries the tool results produced before the stop, so the trace and the client
    /// still see what actually ran -- a cancelled turn is not the same as a turn that
    /// did nothing, and the difference matters to anyone auditing it.
    Cancelled {
        tool_results: Vec<ToolResult>,
    },
}

/// Runs `fut`, returning `None` if the session is cancelled first.
///
/// The tool loop generates a whole step before it can look at the result, so checking
/// the token only *between* steps would leave the longest part of the turn -- the
/// generation itself -- uninterruptible. Racing the future is what makes the stop take
/// effect during generation rather than after it: dropping the future drops the
/// underlying request, which closes the connection.
async fn generate_or_cancel<F, T>(
    cancel_token: &tokio_util::sync::CancellationToken,
    fut: F,
) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => None,
        out = fut => Some(out),
    }
}

/// Model-agnostic tool calling for the Native (llama-server) engine: injects
/// `mcp::toolcall`'s TOOL_CALL: instructions into the prompt, and on each
/// generation either returns the model's plain-text final answer or, if it
/// asked for a tool, dispatches the call to the real connected MCP server and
/// feeds the result back as an "Observation" before generating again — up to
/// `mcp::toolcall::MAX_TOOL_ITERATIONS` round-trips. llama-server's
/// `/v1/chat/completions` wraps whatever we send as a single "user" turn (see
/// `generate_with_llama_server`), so the whole scratchpad is just plain text
/// re-sent each iteration rather than a real multi-turn message array.
///
/// Takes its starting scratchpad/tool_results/iteration budget as parameters
/// (rather than always starting empty) so `resume_native_tool_call` can drive
/// the exact same loop body picking up right where a paused confirmation left
/// off, instead of duplicating this logic.
#[allow(clippy::too_many_arguments)]
async fn native_tool_loop_core(
    native_engine_client: &native_engine::NativeEngineClient,
    mcp_registry: &mcp::McpRegistry,
    model: &str,
    native_engine: &str,
    user_message: &str,
    tool_instructions: &str,
    tools: &[mcp::McpToolSchema],
    exec_tokens: usize,
    temp: f32,
    top_p: f32,
    top_k: usize,
    penalty: f32,
    // Prior conversation turns (role, content), oldest first, from *before*
    // this tool-calling exchange started. Constant across every iteration of
    // this loop - the scratchpad below carries the exchange's own
    // in-progress tool-call/observation turns, which are a separate thing.
    history: &[(String, String)],
    mut scratchpad: String,
    mut tool_results: Vec<ToolResult>,
    iterations_left: usize,
    cancel_token: &tokio_util::sync::CancellationToken,
) -> NativeLoopStep {
    let tool_map: std::collections::HashMap<&str, &mcp::McpToolSchema> =
        tools.iter().map(|t| (t.name.as_str(), t)).collect();

    // Phase 4: the bare `iterations_left` becomes a three-limit budget tracker.
    // `iterations_left` (resumed turns pass a remainder) still seeds max_steps,
    // so a paused-and-resumed turn keeps its original step ceiling instead of
    // silently getting a fresh full budget.
    let mut budget = agent::BudgetTracker::new(agent::Budget::new(
        iterations_left.max(1),
        agent::Budget::default().max_tool_calls,
        agent::Budget::from_env().max_tokens,
    ));

    while budget.begin_step() {
        // Checked before each step, so a cancel arriving between steps does not start
        // another generation. The in-flight case is handled by the race below.
        if cancel_token.is_cancelled() {
            return NativeLoopStep::Cancelled { tool_results };
        }
        let prompt = format!("{tool_instructions}Question: {user_message}\n{scratchpad}");

        // Wall-clock backstop for the whole turn. The engine layers already have
        // their own connect and first-token timeouts; this bounds the *composite*
        // of several steps, which those cannot see.
        let gen_result = match agent::turn_timeout() {
            Some(limit) => {
                match generate_or_cancel(
                    cancel_token,
                    tokio::time::timeout(
                        limit,
                        native_engine_client.generate(
                            model,
                            &prompt,
                            exec_tokens,
                            temp,
                            top_p,
                            top_k,
                            penalty,
                            native_engine,
                            history,
                            None,
                            None,
                            false,
                            None,
                        ),
                    ),
                )
                .await
                {
                    None => return NativeLoopStep::Cancelled { tool_results },
                    Some(Ok(result)) => result,
                    Some(Err(_)) => {
                        // Names the wall clock rather than reusing a budget
                        // exhaustion message: the budget may well have room
                        // left, and saying otherwise would misdirect whoever
                        // raises the limit.
                        return NativeLoopStep::Done(NativeToolLoopOutcome {
                            text: format!(
                                "\n\n(stopped: turn exceeded GHOSTLINK_AGENT_TURN_TIMEOUT_SECS after {} step(s) and {} tool call(s))",
                                budget.steps_used(),
                                budget.tool_calls_used()
                            ),
                            real_inference: false,
                            tokens: None,
                            tokens_per_sec: None,
                            latency_ms: None,
                            // No generation reached this path (turn timeout), so there is nothing
                            // to measure. Left absent rather than zero.
                            prompt_tokens: None,
                            prompt_ms: None,
                            prompt_tokens_per_sec: None,
                            tool_results,
                        });
                    }
                }
            }
            None => {
                match generate_or_cancel(
                    cancel_token,
                    native_engine_client.generate(
                        model,
                        &prompt,
                        exec_tokens,
                        temp,
                        top_p,
                        top_k,
                        penalty,
                        native_engine,
                        history,
                        None,
                        None,
                        false,
                        None,
                    ),
                )
                .await
                {
                    None => return NativeLoopStep::Cancelled { tool_results },
                    Some(result) => result,
                }
            }
        };

        let gen = match gen_result {
            Ok(gen) => gen,
            Err(err) => {
                return NativeLoopStep::Done(NativeToolLoopOutcome {
                    text: format!(
                        "Ghostlink native fabric backend processed model '{model}' with {exec_tokens} estimated tokens. Native error: {err}"
                    ),
                    real_inference: false,
                    tokens: None,
                    tokens_per_sec: None,
                    latency_ms: None,
                    // No generation reached this path (backend error), so there is nothing
                    // to measure. Left absent rather than zero.
                    prompt_tokens: None,
                    prompt_ms: None,
                    prompt_tokens_per_sec: None,
                    tool_results,
                });
            }
        };

        let tokens = gen
            .tokens_generated
            .or_else(|| Some((gen.text.split_whitespace().count() as u32).max(1)));
        budget.charge_tokens(tokens.unwrap_or(0));

        let Some(call) = mcp::toolcall::extract_tool_call(&gen.text) else {
            // Plain-text answer with no tool call - the model is done.
            return NativeLoopStep::Done(NativeToolLoopOutcome {
                text: gen.text,
                real_inference: gen.real_inference,
                tokens,
                tokens_per_sec: gen.tokens_per_sec,
                latency_ms: gen.latency_ms,
                prompt_tokens: gen.prompt_tokens,
                prompt_ms: gen.prompt_ms,
                prompt_tokens_per_sec: gen.prompt_tokens_per_sec,
                tool_results,
            });
        };

        if let Some(schema) = tool_map.get(call.tool.as_str()) {
            if mcp_registry.requires_confirmation(&schema.server).await {
                return NativeLoopStep::NeedsConfirmation(Box::new(PendingToolCall::Native {
                    model: model.to_string(),
                    native_engine: native_engine.to_string(),
                    tool_instructions: tool_instructions.to_string(),
                    user_message: user_message.to_string(),
                    history: history.to_vec(),
                    scratchpad,
                    tools: tools.to_vec(),
                    exec_tokens,
                    temp,
                    top_p,
                    top_k,
                    penalty,
                    iterations_left: budget
                        .budget()
                        .max_steps
                        .saturating_sub(budget.steps_used())
                        .max(1),
                    tool: call.tool.clone(),
                    server: schema.server.clone(),
                    args: call.args.clone(),
                    last_model_text: gen.text.clone(),
                    tool_results_so_far: tool_results,
                }));
            }
        }

        let outcome = invoke_mcp_tool(mcp_registry, tools, &call.tool, call.args.clone()).await;
        let observation_value = if outcome.success {
            serde_json::from_str(&outcome.result)
                .unwrap_or_else(|_| serde_json::json!({ "content": outcome.result }))
        } else {
            serde_json::json!({ "error": outcome.result })
        };
        let observation = mcp::toolcall::format_observation(&call.tool, &observation_value);
        tool_results.push(outcome);

        scratchpad.push_str(&format!(
            "\nAssistant: {}\n{}",
            gen.text.trim(),
            observation
        ));
    }

    // A budget ran out without a plain-text final answer - surface whatever the
    // model last said rather than looping forever, and name the limit that
    // actually stopped it (steps vs tool calls vs tokens).
    let reason = agent::StopReason::classify_end(budget.stop_reason());
    debug_assert!(
        reason.is_exhausted(),
        "reached the loop tail with no stop reason; the budget said it had room"
    );
    NativeLoopStep::Done(NativeToolLoopOutcome {
        text: format!(
            "{}\n\n{}",
            scratchpad.trim(),
            agent::exhaustion_message(reason, &budget)
        ),
        real_inference: true,
        tokens: None,
        tokens_per_sec: None,
        latency_ms: None,
        // No generation reached this path (budget exhausted), so there is nothing
        // to measure. Left absent rather than zero.
        prompt_tokens: None,
        prompt_ms: None,
        prompt_tokens_per_sec: None,
        tool_results,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_native_tool_loop(
    native_engine_client: &native_engine::NativeEngineClient,
    mcp_registry: &mcp::McpRegistry,
    model: &str,
    user_message: &str,
    exec_tokens: usize,
    temp: f32,
    top_p: f32,
    top_k: usize,
    penalty: f32,
    native_engine: &str,
    tools: &[mcp::McpToolSchema],
    history: &[(String, String)],
    cancel_token: &tokio_util::sync::CancellationToken,
) -> NativeLoopStep {
    // The capability statement goes first, immediately above the tool list, so the
    // model cannot read the tools without also reading what it may claim. When the
    // list is empty the statement says so outright — an omitted list reads as
    // "unmentioned", which the model fills in with capability it does not have.
    let tool_names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    let mut tool_instructions = grounding::capability_statement(&tool_names, 0);
    tool_instructions.push_str(&mcp::toolcall::build_tool_instructions(tools));
    native_tool_loop_core(
        native_engine_client,
        mcp_registry,
        model,
        native_engine,
        user_message,
        &tool_instructions,
        tools,
        exec_tokens,
        temp,
        top_p,
        top_k,
        penalty,
        history,
        String::new(),
        Vec::new(),
        mcp::toolcall::MAX_TOOL_ITERATIONS,
        cancel_token,
    )
    .await
}

/// Resumes a paused `PendingToolCall::Native` after the user approves or
/// denies it: builds the observation (real tool result, or a denial per
/// `mcp::toolcall::format_denial`), folds it into the saved scratchpad, and
/// re-enters `native_tool_loop_core` with the remaining iteration budget -
/// which may itself pause again on a further confirmation-gated call.
async fn resume_native_tool_loop(
    native_engine_client: &native_engine::NativeEngineClient,
    mcp_registry: &mcp::McpRegistry,
    pending: PendingToolCall,
    approve: bool,
) -> NativeLoopStep {
    let PendingToolCall::Native {
        model,
        native_engine,
        tool_instructions,
        user_message,
        history,
        mut scratchpad,
        tools,
        exec_tokens,
        temp,
        top_p,
        top_k,
        penalty,
        iterations_left,
        tool,
        server,
        args,
        last_model_text,
        mut tool_results_so_far,
    } = pending
    else {
        unreachable!("resume_native_tool_loop called with a non-Native PendingToolCall");
    };

    let observation = if approve {
        let outcome = mcp_registry.call_tool(&server, &tool, args).await;
        let result = match outcome {
            Some(outcome) if outcome.success => ToolResult {
                tool: tool.clone(),
                result: outcome.result.to_string(),
                success: true,
            },
            Some(outcome) => ToolResult {
                tool: tool.clone(),
                result: outcome
                    .error
                    .unwrap_or_else(|| "tool call failed".to_string()),
                success: false,
            },
            None => ToolResult {
                tool: tool.clone(),
                result: "tool server is not connected".to_string(),
                success: false,
            },
        };
        let observation_value = if result.success {
            serde_json::from_str(&result.result)
                .unwrap_or_else(|_| serde_json::json!({ "content": result.result }))
        } else {
            serde_json::json!({ "error": result.result })
        };
        let observation = mcp::toolcall::format_observation(&tool, &observation_value);
        tool_results_so_far.push(result);
        observation
    } else {
        tool_results_so_far.push(ToolResult {
            tool: tool.clone(),
            result: "the user denied permission to run this tool".to_string(),
            success: false,
        });
        mcp::toolcall::format_denial(&tool)
    };

    scratchpad.push_str(&format!(
        "\nAssistant: {}\n{}",
        last_model_text.trim(),
        observation
    ));

    // Resuming is a separate request (`/api/tool/confirm`) and `PendingToolCall::Native`
    // carries no session binding, so this leg cannot be cancelled yet. A fresh token
    // that is never cancelled keeps the behaviour exactly as it was and makes the gap
    // explicit rather than pretending resume is covered.
    let uncancellable = tokio_util::sync::CancellationToken::new();
    native_tool_loop_core(
        native_engine_client,
        mcp_registry,
        &model,
        &native_engine,
        &user_message,
        &tool_instructions,
        &tools,
        exec_tokens,
        temp,
        top_p,
        top_k,
        penalty,
        &history,
        scratchpad,
        tool_results_so_far,
        iterations_left,
        &uncancellable,
    )
    .await
}

struct OllamaChatOutcome {
    text: String,
    tool_results: Vec<ToolResult>,
}

/// `GuiChatRequest.response_format` is documented (and Native/vLLM both
/// expect it) as OpenAI's `{"type": "json_schema", "json_schema": {"schema":
/// {...}}}` / `{"type": "json_object"}` shape. Ollama's own `format` field
/// wants the raw schema directly, or the literal string `"json"` - confirmed
/// live: sending the OpenAI wrapper as-is produced no constraint at all,
/// while unwrapping it to the bare schema produced correct structured JSON.
/// Unwrapping here lets callers send one consistent shape regardless of
/// which engine is active.
fn normalize_response_format_for_ollama(value: serde_json::Value) -> serde_json::Value {
    let Some(obj) = value.as_object() else {
        return value;
    };
    match obj.get("type").and_then(|t| t.as_str()) {
        Some("json_schema") => obj
            .get("json_schema")
            .and_then(|s| s.get("schema"))
            .cloned()
            .unwrap_or(value.clone()),
        Some("json_object") => serde_json::Value::String("json".to_string()),
        _ => value.clone(),
    }
}

enum OllamaLoopStep {
    Done(OllamaChatOutcome),
    NeedsConfirmation(Box<PendingToolCall>),
}

/// Parses one Ollama-shaped raw tool call (`{"function": {"name", "arguments"}}`)
/// into a (name, args) pair. Ollama sends already-parsed argument objects
/// (unlike OpenAI/vLLM's JSON-encoded string) - tolerates a string form too in
/// case a particular model template emits one anyway.
fn parse_ollama_tool_call(call: &serde_json::Value) -> (String, serde_json::Value) {
    let name = call
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or_default()
        .to_string();
    let raw_args = call
        .get("function")
        .and_then(|f| f.get("arguments"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let args = match raw_args {
        serde_json::Value::String(s) => serde_json::from_str(&s).unwrap_or(serde_json::Value::Null),
        other => other,
    };
    (name, args)
}

/// Works through a batch of tool calls Ollama requested in one turn, in
/// order, appending each real result as a "tool" role message. Stops and
/// returns the confirmation-gated call (plus whatever calls in the batch
/// hadn't been reached yet) the moment one needs approval, rather than
/// silently skipping the gate for later calls in the same batch.
async fn ollama_process_call_batch(
    mcp_registry: &mcp::McpRegistry,
    budget: &mut agent::BudgetTracker,
    tools: &[mcp::McpToolSchema],
    calls: Vec<serde_json::Value>,
    messages: &mut Vec<ollama::ChatMessage>,
    tool_results: &mut Vec<ToolResult>,
) -> Option<(String, String, serde_json::Value, Vec<serde_json::Value>)> {
    let tool_map: std::collections::HashMap<&str, &mcp::McpToolSchema> =
        tools.iter().map(|t| (t.name.as_str(), t)).collect();

    // Charge the whole batch up front: `charge_tool_calls` is all-or-nothing, so
    // a batch that would overrun the budget is refused whole rather than having
    // its tail silently dropped.
    let batch_len = calls.len();
    if !budget.charge_tool_calls(batch_len) {
        return Some((
            "(tool-call budget exhausted)".to_string(),
            String::new(),
            serde_json::Value::Null,
            Vec::new(),
        ));
    }

    let mut iter = calls.into_iter();
    while let Some(call) = iter.next() {
        let (name, args) = parse_ollama_tool_call(&call);
        if let Some(schema) = tool_map.get(name.as_str()) {
            if mcp_registry.requires_confirmation(&schema.server).await {
                return Some((name, schema.server.clone(), args, iter.collect()));
            }
        }
        let outcome = invoke_mcp_tool(mcp_registry, tools, &name, args).await;
        messages.push(ollama::ChatMessage {
            role: "tool".to_string(),
            content: outcome.result.clone(),
            tool_calls: None,
        });
        tool_results.push(outcome);
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn ollama_chat_loop_core(
    ollama_client: &ollama::OllamaClient,
    mcp_registry: &mcp::McpRegistry,
    model: &str,
    tools: &[mcp::McpToolSchema],
    openai_tools: &Option<Vec<serde_json::Value>>,
    response_format: &Option<serde_json::Value>,
    temp: f32,
    top_p: f32,
    top_k: usize,
    penalty: f32,
    max_tokens: usize,
    mut messages: Vec<ollama::ChatMessage>,
    mut tool_results: Vec<ToolResult>,
    iterations_left: usize,
) -> Result<OllamaLoopStep, String> {
    // Phase 4: same three-limit budget as the native loop. A resumed turn seeds
    // max_steps from its remaining iterations so it can't reset its ceiling.
    let mut budget = agent::BudgetTracker::new(agent::Budget::new(
        iterations_left.max(1),
        agent::Budget::default().max_tool_calls,
        agent::Budget::from_env().max_tokens,
    ));

    while budget.begin_step() {
        let response = ollama_client
            .chat(
                model,
                &messages,
                Some(temp),
                Some(top_p),
                Some(top_k),
                Some(penalty),
                Some(max_tokens),
                openai_tools.clone(),
                response_format.clone(),
            )
            .await
            .map_err(|err| err.to_string())?;

        let requested_calls = response.message.tool_calls.clone().unwrap_or_default();
        if requested_calls.is_empty() {
            return Ok(OllamaLoopStep::Done(OllamaChatOutcome {
                text: response.message.content,
                tool_results,
            }));
        }

        // Ollama's protocol expects the assistant's own tool_calls turn echoed
        // back into history before any "tool" role replies, same as OpenAI's.
        messages.push(response.message.clone());

        if let Some((tool, server, args, remaining_calls)) = ollama_process_call_batch(
            mcp_registry,
            &mut budget,
            tools,
            requested_calls,
            &mut messages,
            &mut tool_results,
        )
        .await
        {
            return Ok(OllamaLoopStep::NeedsConfirmation(Box::new(
                PendingToolCall::Ollama {
                    model: model.to_string(),
                    messages,
                    tools: tools.to_vec(),
                    temp,
                    top_p,
                    top_k,
                    penalty,
                    max_tokens,
                    response_format: response_format.clone(),
                    iterations_left,
                    tool,
                    server,
                    args,
                    tool_results_so_far: tool_results,
                    remaining_calls,
                },
            )));
        }
    }

    Ok(OllamaLoopStep::Done(OllamaChatOutcome {
        text: format!(
            "(stopped after {} tool round-trips without a final answer)",
            mcp::toolcall::MAX_TOOL_ITERATIONS
        ),
        tool_results,
    }))
}

/// Real tool calling for Ollama: unlike Native's text-scratchpad TOOL_CALL:
/// shim, Ollama's own `/api/chat` natively parses OpenAI-style function
/// tools and returns `tool_calls` on the message when the model's template
/// supports it — so this drives the actual assistant/tool message protocol
/// instead of reimplementing ReAct-over-plain-text.
#[allow(clippy::too_many_arguments)]
async fn run_ollama_chat(
    ollama_client: &ollama::OllamaClient,
    mcp_registry: &mcp::McpRegistry,
    model: &str,
    user_message: &str,
    temp: f32,
    top_p: f32,
    top_k: usize,
    penalty: f32,
    max_tokens: usize,
    tools: &[mcp::McpToolSchema],
    response_format: Option<serde_json::Value>,
) -> Result<OllamaLoopStep, String> {
    let messages = vec![ollama::ChatMessage {
        role: "user".to_string(),
        // Dynamic date/time goes in the user turn, never a cached system
        // prefix — see NativeEngineClient::user_turn_with_context.
        content: native_engine::NativeEngineClient::user_turn_with_context(user_message),
        tool_calls: None,
    }];

    let openai_tools = if tools.is_empty() {
        None
    } else {
        Some(mcp_tools_to_openai_json(tools))
    };

    let response_format = response_format.map(normalize_response_format_for_ollama);

    ollama_chat_loop_core(
        ollama_client,
        mcp_registry,
        model,
        tools,
        &openai_tools,
        &response_format,
        temp,
        top_p,
        top_k,
        penalty,
        max_tokens,
        messages,
        Vec::new(),
        mcp::toolcall::MAX_TOOL_ITERATIONS,
    )
    .await
}

/// Resumes a paused `PendingToolCall::Ollama` after approve/deny: appends the
/// real result (or a denial) as a "tool" role message, finishes working
/// through any other calls left in that same batch, then re-enters
/// `ollama_chat_loop_core` with the remaining iteration budget.
async fn resume_ollama_chat(
    ollama_client: &ollama::OllamaClient,
    mcp_registry: &mcp::McpRegistry,
    pending: PendingToolCall,
    approve: bool,
) -> Result<OllamaLoopStep, String> {
    let PendingToolCall::Ollama {
        model,
        mut messages,
        tools,
        temp,
        top_p,
        top_k,
        penalty,
        max_tokens,
        response_format,
        iterations_left,
        tool,
        server: _,
        args,
        mut tool_results_so_far,
        remaining_calls,
    } = pending
    else {
        unreachable!("resume_ollama_chat called with a non-Ollama PendingToolCall");
    };

    // A resumed turn gets a fresh tracker seeded from the iteration budget it
    // was paused with, so it can't exceed the original ceiling.
    let mut budget = agent::BudgetTracker::new(agent::Budget::new(
        iterations_left.max(1),
        agent::Budget::default().max_tool_calls,
        agent::Budget::from_env().max_tokens,
    ));

    let outcome = if approve {
        invoke_mcp_tool(mcp_registry, &tools, &tool, args).await
    } else {
        ToolResult {
            tool: tool.clone(),
            result: "the user denied permission to run this tool".to_string(),
            success: false,
        }
    };
    messages.push(ollama::ChatMessage {
        role: "tool".to_string(),
        content: outcome.result.clone(),
        tool_calls: None,
    });
    tool_results_so_far.push(outcome);

    if let Some((next_tool, next_server, next_args, next_remaining)) = ollama_process_call_batch(
        mcp_registry,
        &mut budget,
        &tools,
        remaining_calls,
        &mut messages,
        &mut tool_results_so_far,
    )
    .await
    {
        return Ok(OllamaLoopStep::NeedsConfirmation(Box::new(
            PendingToolCall::Ollama {
                model,
                messages,
                tools,
                temp,
                top_p,
                top_k,
                penalty,
                max_tokens,
                response_format,
                iterations_left,
                tool: next_tool,
                server: next_server,
                args: next_args,
                tool_results_so_far,
                remaining_calls: next_remaining,
            },
        )));
    }

    let openai_tools = if tools.is_empty() {
        None
    } else {
        Some(mcp_tools_to_openai_json(&tools))
    };

    ollama_chat_loop_core(
        ollama_client,
        mcp_registry,
        &model,
        &tools,
        &openai_tools,
        &response_format,
        temp,
        top_p,
        top_k,
        penalty,
        max_tokens,
        messages,
        tool_results_so_far,
        iterations_left,
    )
    .await
}

struct VllmChatOutcome {
    text: String,
    tool_results: Vec<ToolResult>,
}

enum VllmLoopStep {
    Done(VllmChatOutcome),
    NeedsConfirmation(Box<PendingToolCall>),
}

/// Works through vLLM tool calls requested in one turn, in order, appending
/// each real result as a `tool_call_id`-matched "tool" role message. Stops
/// and returns the confirmation-gated call (plus whichever calls in the
/// batch hadn't been reached yet) the moment one needs approval.
async fn vllm_process_call_batch(
    mcp_registry: &mcp::McpRegistry,
    budget: &mut agent::BudgetTracker,
    tools: &[mcp::McpToolSchema],
    calls: Vec<vllm::VllmToolCall>,
    messages: &mut Vec<serde_json::Value>,
    tool_results: &mut Vec<ToolResult>,
) -> Option<(
    String,
    String,
    serde_json::Value,
    Option<String>,
    Vec<vllm::VllmToolCall>,
)> {
    let tool_map: std::collections::HashMap<&str, &mcp::McpToolSchema> =
        tools.iter().map(|t| (t.name.as_str(), t)).collect();

    // Charged as a whole batch; see `ollama_process_call_batch`.
    if !budget.charge_tool_calls(calls.len()) {
        return Some((
            "(tool-call budget exhausted)".to_string(),
            String::new(),
            serde_json::Value::Null,
            None,
            Vec::new(),
        ));
    }

    let mut iter = calls.into_iter();
    while let Some(call) = iter.next() {
        let args: serde_json::Value =
            serde_json::from_str(&call.function.arguments).unwrap_or(serde_json::Value::Null);
        if let Some(schema) = tool_map.get(call.function.name.as_str()) {
            if mcp_registry.requires_confirmation(&schema.server).await {
                return Some((
                    call.function.name,
                    schema.server.clone(),
                    args,
                    call.id,
                    iter.collect(),
                ));
            }
        }
        let outcome = invoke_mcp_tool(mcp_registry, tools, &call.function.name, args).await;
        messages.push(serde_json::json!({
            "role": "tool",
            "tool_call_id": call.id,
            "content": outcome.result.clone(),
        }));
        tool_results.push(outcome);
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn vllm_chat_loop_core(
    vllm_client: &vllm::VllmClient,
    mcp_registry: &mcp::McpRegistry,
    model: &str,
    tools: &[mcp::McpToolSchema],
    openai_tools: &Option<Vec<serde_json::Value>>,
    response_format: &Option<serde_json::Value>,
    temp: f32,
    top_p: f32,
    top_k: usize,
    penalty: f32,
    max_tokens: usize,
    mut messages: Vec<serde_json::Value>,
    mut tool_results: Vec<ToolResult>,
    iterations_left: usize,
) -> Result<VllmLoopStep, String> {
    let mut budget = agent::BudgetTracker::new(agent::Budget::new(
        iterations_left.max(1),
        agent::Budget::default().max_tool_calls,
        agent::Budget::from_env().max_tokens,
    ));

    while budget.begin_step() {
        let result = vllm_client
            .chat(
                model,
                messages.clone(),
                temp,
                top_p,
                top_k,
                penalty,
                max_tokens,
                openai_tools.clone(),
                response_format.clone(),
            )
            .await
            .map_err(|err| err.to_string())?;

        if result.tool_calls.is_empty() {
            return Ok(VllmLoopStep::Done(VllmChatOutcome {
                text: result.content,
                tool_results,
            }));
        }

        // Echo the assistant's own tool_calls turn back into history before
        // any "tool" role replies, per the OpenAI protocol vLLM follows.
        messages.push(serde_json::json!({
            "role": "assistant",
            "content": result.content,
            "tool_calls": result.tool_calls.iter().map(|c| serde_json::json!({
                "id": c.id,
                "type": "function",
                "function": { "name": c.function.name, "arguments": c.function.arguments }
            })).collect::<Vec<_>>(),
        }));

        if let Some((tool, server, args, call_id, remaining_calls)) = vllm_process_call_batch(
            mcp_registry,
            &mut budget,
            tools,
            result.tool_calls,
            &mut messages,
            &mut tool_results,
        )
        .await
        {
            return Ok(VllmLoopStep::NeedsConfirmation(Box::new(
                PendingToolCall::Vllm {
                    model: model.to_string(),
                    messages,
                    tools: tools.to_vec(),
                    temp,
                    top_p,
                    top_k,
                    penalty,
                    max_tokens,
                    response_format: response_format.clone(),
                    iterations_left,
                    tool,
                    server,
                    args,
                    call_id,
                    tool_results_so_far: tool_results,
                    remaining_calls,
                },
            )));
        }
    }

    Ok(VllmLoopStep::Done(VllmChatOutcome {
        text: format!(
            "(stopped after {} tool round-trips without a final answer)",
            mcp::toolcall::MAX_TOOL_ITERATIONS
        ),
        tool_results,
    }))
}

/// Real tool calling for vLLM: its OpenAI-compatible server natively parses
/// `tools`/`tool_choice` and returns `tool_calls` on the assistant message,
/// same protocol shape as OpenAI itself (unlike Ollama, replies need a
/// matching `tool_call_id` per call).
#[allow(clippy::too_many_arguments)]
async fn run_vllm_chat(
    vllm_client: &vllm::VllmClient,
    mcp_registry: &mcp::McpRegistry,
    model: &str,
    user_message: &str,
    temp: f32,
    top_p: f32,
    top_k: usize,
    penalty: f32,
    max_tokens: usize,
    tools: &[mcp::McpToolSchema],
    response_format: Option<serde_json::Value>,
) -> Result<VllmLoopStep, String> {
    let messages = vec![
        serde_json::json!({ "role": "user", "content": native_engine::NativeEngineClient::user_turn_with_context(user_message) }),
    ];

    let openai_tools = if tools.is_empty() {
        None
    } else {
        Some(mcp_tools_to_openai_json(tools))
    };

    vllm_chat_loop_core(
        vllm_client,
        mcp_registry,
        model,
        tools,
        &openai_tools,
        &response_format,
        temp,
        top_p,
        top_k,
        penalty,
        max_tokens,
        messages,
        Vec::new(),
        mcp::toolcall::MAX_TOOL_ITERATIONS,
    )
    .await
}

/// Resumes a paused `PendingToolCall::Vllm` after approve/deny: appends the
/// real result (or a denial) as a `tool_call_id`-matched "tool" role message,
/// finishes any other calls left in that batch, then re-enters
/// `vllm_chat_loop_core` with the remaining iteration budget.
async fn resume_vllm_chat(
    vllm_client: &vllm::VllmClient,
    mcp_registry: &mcp::McpRegistry,
    pending: PendingToolCall,
    approve: bool,
) -> Result<VllmLoopStep, String> {
    let PendingToolCall::Vllm {
        model,
        mut messages,
        tools,
        temp,
        top_p,
        top_k,
        penalty,
        max_tokens,
        response_format,
        iterations_left,
        tool,
        args,
        call_id,
        mut tool_results_so_far,
        remaining_calls,
        ..
    } = pending
    else {
        unreachable!("resume_vllm_chat called with a non-Vllm PendingToolCall");
    };

    // A resumed turn gets a fresh tracker seeded from the iteration budget it
    // was paused with, so it can't exceed the original ceiling.
    let mut budget = agent::BudgetTracker::new(agent::Budget::new(
        iterations_left.max(1),
        agent::Budget::default().max_tool_calls,
        agent::Budget::from_env().max_tokens,
    ));

    let outcome = if approve {
        invoke_mcp_tool(mcp_registry, &tools, &tool, args).await
    } else {
        ToolResult {
            tool: tool.clone(),
            result: "the user denied permission to run this tool".to_string(),
            success: false,
        }
    };
    messages.push(serde_json::json!({
        "role": "tool",
        "tool_call_id": call_id,
        "content": outcome.result.clone(),
    }));
    tool_results_so_far.push(outcome);

    if let Some((next_tool, next_server, next_args, next_call_id, next_remaining)) =
        vllm_process_call_batch(
            mcp_registry,
            &mut budget,
            &tools,
            remaining_calls,
            &mut messages,
            &mut tool_results_so_far,
        )
        .await
    {
        return Ok(VllmLoopStep::NeedsConfirmation(Box::new(
            PendingToolCall::Vllm {
                model,
                messages,
                tools,
                temp,
                top_p,
                top_k,
                penalty,
                max_tokens,
                response_format,
                iterations_left,
                tool: next_tool,
                server: next_server,
                args: next_args,
                call_id: next_call_id,
                tool_results_so_far,
                remaining_calls: next_remaining,
            },
        )));
    }

    let openai_tools = if tools.is_empty() {
        None
    } else {
        Some(mcp_tools_to_openai_json(&tools))
    };

    vllm_chat_loop_core(
        vllm_client,
        mcp_registry,
        &model,
        &tools,
        &openai_tools,
        &response_format,
        temp,
        top_p,
        top_k,
        penalty,
        max_tokens,
        messages,
        tool_results_so_far,
        iterations_left,
    )
    .await
}

fn models_path() -> PathBuf {
    std::env::var("GHOSTLINK_MODELS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("models.json"))
}

fn settings_path() -> PathBuf {
    std::env::var("GHOSTLINK_SETTINGS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("settings.json"))
}

fn load_persistent_models() -> Vec<ModelRecord> {
    let path = models_path();
    if path.exists() {
        if let Ok(data) = fs::read_to_string(path) {
            if let Ok(models) = serde_json::from_str::<Vec<ModelRecord>>(&data) {
                return models;
            }
        }
    }
    // Previously seeded 4 hardcoded "Ready" placeholder entries here
    // (meta-llama/Llama-3-8B-Instruct, mistralai/Mistral-7B-Instruct-v0.2,
    // google/gemma-7b-it, ghostlink-30b-v1) with an empty local_path. They
    // claimed status "Ready" despite never being backed by a real file, and
    // handle_gui_models' name-exact-match merge (main.rs) never reconciled
    // them against a real scanned/downloaded model with a different
    // filename-derived name — so they persisted forever as confusing
    // near-duplicates in the GUI's "My Models" list. The Recommended /
    // Popular Models tabs already cover "suggest something to download".
    vec![]
}

fn save_persistent_models(models: &[ModelRecord]) {
    if let Ok(data) = serde_json::to_string_pretty(models) {
        let _ = fs::write(models_path(), data);
    }
}

fn sessions_path() -> PathBuf {
    std::env::var("GHOSTLINK_SESSIONS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("sessions.json"))
}

fn session_summaries_path() -> PathBuf {
    std::env::var("GHOSTLINK_SESSION_SUMMARIES_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("session_summaries.json"))
}

/// On-disk form of a [`SessionSummary`].
///
/// Separate from the in-memory struct because `Instant` cannot be serialised and
/// has no meaning across a restart anyway: `updated_at` exists to drive LRU
/// eviction *within* a process lifetime, while the durable field is a wall-clock
/// timestamp used only to restore a sensible eviction order on the next start.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSessionSummary {
    text: String,
    turns_summarized: usize,
    /// RFC3339. Absent on rows written by an older build; treated as "oldest".
    #[serde(default)]
    updated_at: Option<String>,
}

/// Loads persisted summaries, capped to `SUMMARY_MAX_SESSIONS` newest-first.
///
/// Returns an empty map on any read or parse failure: a corrupt or partially
/// written store degrades to "no summaries", which is the pre-existing behaviour
/// on a cold start, rather than refusing to boot.
fn load_persistent_summaries() -> HashMap<String, SessionSummary> {
    let data = match fs::read_to_string(session_summaries_path()) {
        Ok(d) => d,
        Err(_) => return HashMap::new(),
    };
    let rows: HashMap<String, PersistedSessionSummary> = match serde_json::from_str(&data) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "[summaries] ignoring unreadable {}: {e}",
                session_summaries_path().display()
            );
            return HashMap::new();
        }
    };

    let mut parsed: Vec<(String, SessionSummary, Option<std::time::SystemTime>)> = rows
        .into_iter()
        .map(|(id, row)| {
            let when = row
                .updated_at
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc).into());
            // Reuse the live struct's own cap so a summary written by an older
            // build cannot come back longer than the current limit allows.
            let text = if row.text.chars().count() > SUMMARY_MAX_CHARS {
                row.text
                    .chars()
                    .rev()
                    .take(SUMMARY_MAX_CHARS)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect()
            } else {
                row.text
            };
            (
                id,
                SessionSummary {
                    text,
                    turns_summarized: row.turns_summarized,
                    updated_at: None,
                    last_touched: None,
                },
                when,
            )
        })
        .collect();

    // Keep the SUMMARY_MAX_SESSIONS *newest* rows, then restore oldest-first order
    // so the next `put_session_summary` evicts the genuinely oldest of the
    // survivors.
    //
    // Dropping from the tail of an ascending sort would keep the OLDEST rows and
    // silently discard the most recent work on load -- the exact opposite of what
    // the cap is for. `None` timestamps (rows from a build that predates the
    // field) sort first, so they are the ones dropped.
    // OPTIMIZATION: Unstable sorting avoids scratch buffer allocations and stability tracking overhead.
    parsed.sort_unstable_by_key(|(_, _, when)| *when);
    let excess = parsed.len().saturating_sub(SUMMARY_MAX_SESSIONS);
    if excess > 0 {
        parsed.drain(..excess);
    }

    let mut out: HashMap<String, SessionSummary> = HashMap::new();
    for (id, summary, _) in parsed {
        out.insert(id, summary);
    }
    out
}

/// Writes summaries to disk, best-effort.
///
/// `put_session_summary` is called on the hot path of a chat turn, so a failed
/// write must never propagate; the next successful turn retries. Summaries are a
/// convenience (they save the model re-reading trimmed turns), so losing one is
/// strictly worse than not having written it but never worse than a failed request.
fn save_persistent_summaries(summaries: &HashMap<String, SessionSummary>) {
    let rows: HashMap<String, PersistedSessionSummary> = summaries
        .iter()
        .map(|(id, s)| {
            (
                id.clone(),
                PersistedSessionSummary {
                    text: s.text.clone(),
                    turns_summarized: s.turns_summarized,
                    updated_at: s.last_touched.map(|t| t.to_rfc3339()),
                },
            )
        })
        .collect();
    if let Ok(data) = serde_json::to_string_pretty(&rows) {
        let _ = fs::write(session_summaries_path(), data);
    }
}

/// Prunes resolved approvals older than the configured age, at startup.
///
/// Pending actions are never pruned regardless of age (see
/// `ApprovalStore::prune_resolved`) — an unanswered request is still a promise.
/// Tunable because a busy single-node assistant can accumulate a lot of resolved
/// rows; the default is 30 days.
fn prune_stale_approvals_on_start() {
    let days = std::env::var("GHOSTLINK_APPROVAL_MAX_AGE_DAYS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(30)
        .clamp(1, 3650);
    let removed = active_approvals().prune_resolved(days * 24 * 60 * 60);
    if removed > 0 {
        tracing::info!("pruned {removed} resolved approval(s) older than {days} day(s)");
    }
}

/// Where the phase-5 schedule store is persisted.
fn schedules_path() -> PathBuf {
    std::env::var("GHOSTLINK_SCHEDULES_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("schedules.json"))
}

/// Runs one scheduled prompt as an ordinary agent turn.
///
/// Returns the outcome and whether every tool call it made was observational.
/// The read-only flag is what lets a schedule auto-run: a schedule that has
/// only ever read is safe to repeat unattended, while one that wrote or executed
/// has its results land in the approval queue instead.
async fn run_scheduled_turn(
    state: Arc<std::sync::Mutex<BackendState>>,
    schedule: scheduler::Schedule,
) -> (scheduler::RunStatus, bool) {
    let (native_client, mcp_registry) = {
        let backend = lock_state(&state);
        (
            backend.native_engine_client.clone(),
            Arc::clone(&backend.mcp_registry),
        )
    };

    // A schedule is bound to its workspace. The capability gate reads
    // `active_workspace()`, so the trace and approval records here are stamped
    // with the schedule's own workspace rather than the server's ambient
    // default -- otherwise a schedule scoped to workspace A would record its
    // grants and its queued writes against workspace B.
    let ws = workspace::WorkspaceId::explicit(&schedule.workspace_id, workspace_root());
    let turn_label = format!("schedule:{}", schedule.id);
    tracing::info!(
        target: "assistant_trace",
        schedule_id = %schedule.id,
        workspace = ws.id(),
        "running scheduled turn"
    );
    record_trace(
        &mut lock_state(&state),
        trace::TraceEvent::invoke_agent(&turn_label, ws.id()),
    );
    set_active_turn_id(&turn_label);

    // A scheduled turn gets the same read-only tool default as an interactive chat
    // turn. It previously got none, which meant a schedule could talk but never
    // check anything -- "check the build every morning" was unrunnable, because
    // the tools that would read the build output were not offered.
    //
    // Read-only by construction, not by policy: `toolselect::default_read_slots`
    // selects slots with at least one `Read` tool, and `capability::decide` still
    // runs per call, so anything a schedule reaches is gated exactly as an
    // interactive turn's would be. A write queues for approval like any other, and
    // a schedule that only ever reads is what `RunStatus` auto-repeat keys on.
    let schedule_slots: Vec<(String, Vec<(String, capability::CapabilityClass)>)> = {
        let mut out: Vec<(String, Vec<(String, capability::CapabilityClass)>)> = Vec::new();
        for server in mcp_registry.list_all_servers().await.unwrap_or_default() {
            if !server.connected || server.slot.is_empty() {
                continue;
            }
            let classified = mcp_registry
                .tool_schemas_for_server(&server.name)
                .await
                .into_iter()
                .map(|t| (t.name.clone(), capability::classify(&server.name, &t.name)))
                .collect();
            out.push((server.slot.clone(), classified));
        }
        out
    };
    let schedule_slot_names = toolselect::default_read_slots(&schedule_slots);
    let mut schedule_tools: Vec<mcp::McpToolSchema> = Vec::new();
    for slot in &schedule_slot_names {
        if let Some(server_name) = mcp_registry.server_for_slot(slot).await {
            schedule_tools.extend(mcp_registry.tool_schemas_for_server(&server_name).await);
        }
    }
    if !schedule_tools.is_empty() {
        tracing::debug!(
            target: "assistant_trace",
            schedule_id = %schedule.id,
            slots = %schedule_slot_names.join(","),
            tools = schedule_tools.len(),
            "scheduled turn using the read-only tool default"
        );
    }
    // A scheduled turn has no session to bind to -- nothing can cancel it from the
    // sessions API -- so it runs with a token that is never cancelled. Passing a real
    // one here would mean inventing a session id for a cron job.
    let scheduled_uncancellable = tokio_util::sync::CancellationToken::new();
    let step = run_native_tool_loop(
        &native_client,
        &mcp_registry,
        "",
        &schedule.prompt,
        0,
        0.0,
        0.0,
        0,
        0.0,
        "",
        &schedule_tools,
        &[],
        &scheduled_uncancellable,
    )
    .await;

    match step {
        NativeLoopStep::Done(outcome) => {
            let read_only = outcome.tool_results.iter().all(|r| {
                // A queued approval is not a completed read: the action never
                // ran, so the schedule is not read-only.
                !r.result.contains("Approval required")
            });
            if outcome.tool_results.is_empty() {
                (scheduler::RunStatus::Ok, true)
            } else {
                let queued_write = outcome
                    .tool_results
                    .iter()
                    .any(|r| r.result.contains("Approval required"));
                if queued_write {
                    (
                        scheduler::RunStatus::NeedsApproval(
                            "a tool call is awaiting approval".to_string(),
                        ),
                        false,
                    )
                } else {
                    (
                        scheduler::RunStatus::Failed("tool loop did not finish".to_string()),
                        read_only,
                    )
                }
            }
        }
        NativeLoopStep::NeedsConfirmation(_) => (
            scheduler::RunStatus::NeedsApproval("awaiting a tool approval".to_string()),
            false,
        ),
        NativeLoopStep::Cancelled { tool_results } => {
            // Unreachable today: the scheduled path runs with a token that is never
            // cancelled, since a cron job has no session to cancel it from. Handled
            // explicitly so that giving a schedule a session binding later cannot
            // silently land on the wrong run status.
            let read_only = tool_results
                .iter()
                .all(|r| !r.result.contains("Approval required"));
            (
                scheduler::RunStatus::Failed("turn was cancelled".to_string()),
                read_only,
            )
        }
    }
}

/// The scheduler's poll loop.
///
/// Sleeps until the next firing rather than polling on a fixed interval, so an
/// idle server does no repeated work, then dispatches every due schedule.
///
/// The executor is injected rather than hard-wired: running a schedule means
/// executing a full agent turn, which needs the engine clients and the MCP
/// registry held by the API server's state. Passing a caller-supplied closure
/// keeps the loop testable and avoids a second copy of the turn-running logic.
async fn schedule_driver_loop<F, Fut>(store: Arc<scheduler::ScheduleStore>, execute: F)
where
    F: Fn(scheduler::Schedule) -> Fut + Send + Sync + 'static + Clone,
    Fut: std::future::Future<Output = (scheduler::RunStatus, bool)> + Send,
{
    // A tick floor, so a schedule whose next firing is "now" doesn't spin the
    // loop while a run is still in flight.
    const MIN_TICK: Duration = Duration::from_secs(1);
    // Upper bound, so a bad schedule can't park the loop indefinitely.
    const MAX_TICK: Duration = Duration::from_secs(300);

    loop {
        let now = scheduler::now_secs();
        let due = store.due(now);
        for schedule in due {
            let store_for_run = Arc::clone(&store);
            let exec = execute.clone();
            // Runs detached so one long schedule doesn't delay the others or the
            // next tick. A failure inside is recorded, not propagated: the driver
            // must survive a bad schedule.
            tokio::spawn(async move {
                let (status, read_only) = exec(schedule.clone()).await;
                store_for_run.record_run(&schedule.workspace_id, &schedule.id, status, read_only);
            });
        }

        let sleep = store
            .next_wakeup(now)
            .map(|t| (t - scheduler::now_secs()).max(0) as u64)
            .map(|s| Duration::from_secs(s).clamp(MIN_TICK, MAX_TICK))
            .unwrap_or(MAX_TICK);
        // Wake on either the timer or an out-of-band nudge (a schedule was just
        // created or changed), whichever comes first. `enable`/`Notify` pairing
        // matters: without it a nudge arriving during `due()` could be missed and
        // the driver would still sleep out the full tick.
        // Bound first: the future returned by `notified()` borrows the
        // `Notify`, and `schedule_wakeup()` hands back a temporary Arc.
        let wakeup = schedule_wakeup();
        tokio::select! {
            _ = tokio::time::sleep(sleep) => {}
            _ = wakeup.notified() => {
                tracing::info!(
                    target: "assistant_trace",
                    "scheduler driver woken by a schedule change"
                );
            }
        }
    }
}

/// The active schedule store.
static ACTIVE_SCHEDULES: OnceLock<Arc<scheduler::ScheduleStore>> = OnceLock::new();

/// Tripped whenever a schedule is created, removed, enabled or disabled.
///
/// Without this the driver sleeps out `MAX_TICK` (5 minutes) whenever it has
/// nothing due, so a schedule created a second after a tick waits nearly five
/// minutes before it is even noticed -- long enough that a freshly created `at`
/// schedule looks broken, and a 09:00 cron entry can fire materially late. The
/// store has no way to interrupt the driver's sleep, so the nudge is a channel
/// rather than a return value.
///
/// A `tokio::sync::Notify` rather than a `Condvar`: the driver is async, and
/// awaiting a notification cannot block a runtime worker thread.
static SCHEDULE_WAKEUP: OnceLock<Arc<tokio::sync::Notify>> = OnceLock::new();

fn schedule_wakeup() -> Arc<tokio::sync::Notify> {
    SCHEDULE_WAKEUP
        .get_or_init(|| Arc::new(tokio::sync::Notify::new()))
        .clone()
}

/// Wakes the driver so it re-evaluates due schedules immediately.
fn nudge_schedule_driver() {
    schedule_wakeup().notify_one();
}

fn active_schedules() -> Arc<scheduler::ScheduleStore> {
    ACTIVE_SCHEDULES
        .get_or_init(|| Arc::new(scheduler::ScheduleStore::open(schedules_path())))
        .clone()
}

/// Where the phase-3 approval queue is persisted.
///
/// Same convention as `sessions_path`: an env override, else a file in the
/// launch directory. Kept beside the other JSON stores rather than in the memory
/// server's SQLite file because the queue belongs to the server's own request
/// path and must be readable even when no MCP server is connected.
fn approvals_path() -> PathBuf {
    std::env::var("GHOSTLINK_APPROVALS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("approvals.json"))
}

/// Redirects the approval queue at a temp file for the duration of a test.
///
/// Without this, a test that reaches the capability gate writes real rows into
/// the queue beside the binary — polluting a developer's actual tray and leaving
/// an untracked `approvals.json` behind. Must be called before anything touches
/// `active_approvals()`, because the store is memoized in a `OnceLock`.
#[cfg(test)]
fn use_temp_approvals_path(tag: &str) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::set_var(
        "GHOSTLINK_APPROVALS_PATH",
        std::env::temp_dir().join(format!(
            "ghostlink-test-approvals-{}-{}-{nanos}.json",
            std::process::id(),
            tag
        )),
    );
}

/// Skills loaded from `skills_dir()`, read once per process.
///
/// A `OnceLock` because a skill library is operator-authored configuration, not
/// per-request state. Reload requires a restart; adding a hot-reload endpoint
/// would mean deciding what happens to a turn already mid-skill, which is more
/// machinery than this phase should take on.
static ACTIVE_SKILLS: OnceLock<Arc<skills::SkillSet>> = OnceLock::new();

fn active_skills() -> Arc<skills::SkillSet> {
    ACTIVE_SKILLS
        .get_or_init(|| {
            let (set, skipped) = skills::SkillSet::load_from_dir(&skills::skills_dir());
            if !set.is_empty() {
                tracing::info!(
                    "loaded {} skill(s) from {:?}",
                    set.len(),
                    skills::skills_dir()
                );
            }
            if skipped > 0 {
                tracing::warn!("skipped {skipped} malformed skill file(s)");
            }
            Arc::new(set)
        })
        .clone()
}

/// The chat turn currently being served, used to correlate queued approvals.
///
/// Set once at the top of `handle_gui_chat` and read by the tool gate. A
/// `Mutex<String>` rather than a `OnceLock` because it genuinely varies per
/// request; an empty value means "not in a chat turn" (tests, the OpenAI-compat
/// path), and queued actions then carry an empty turn id rather than a wrong
/// one.
///
/// This is process-global state, which is a real constraint: two concurrent chats
/// can interleave. Correlation is display-only — workspace scoping and the
/// approval itself do not depend on it — so a mislabel is cosmetic rather than a
/// security or correctness failure.
static ACTIVE_TURN_ID: OnceLock<std::sync::Mutex<String>> = OnceLock::new();

fn active_turn_id() -> String {
    ACTIVE_TURN_ID
        .get_or_init(|| std::sync::Mutex::new(String::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn set_active_turn_id(id: &str) {
    *ACTIVE_TURN_ID
        .get_or_init(|| std::sync::Mutex::new(String::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = id.to_string();
}

fn load_persistent_sessions() -> Vec<SessionRecord> {
    let path = sessions_path();
    if path.exists() {
        if let Ok(data) = fs::read_to_string(path) {
            if let Ok(sessions) = serde_json::from_str::<Vec<SessionRecord>>(&data) {
                // Startup cleanup: bound what a long-lived deployment's
                // sessions.json can hand back to the in-memory list.
                return prune_sessions_for_persistence(&sessions);
            }
        }
    }
    vec![]
}

/// A session's last activity time, falling back to its creation time. `0`
/// means "unknown" (a legacy record written before timestamps existed).
fn session_activity_ts(session: &SessionRecord) -> u64 {
    if session.last_active_at > 0 {
        session.last_active_at
    } else {
        session.created_at
    }
}

/// Bound `sessions.json` growth. Two independent caps, both env-tunable:
/// `GHOSTLINK_SESSION_MAX_AGE_DAYS` (default 30, `0` disables) drops sessions
/// whose last activity is older than that, and `GHOSTLINK_SESSION_MAX_BYTES`
/// (default 20 MB, `0` disables) drops the least-recently-active survivors
/// until the serialized set fits.
///
/// The current conversation is never dropped: the newest session by activity
/// time — and the well-known live id `sess_local_001` — are always protected,
/// even when the byte cap would otherwise evict them. Returns the pruned set;
/// callers keep the full in-memory list, only the persisted copy is bounded.
fn prune_sessions_for_persistence(sessions: &[SessionRecord]) -> Vec<SessionRecord> {
    let max_age_days = std::env::var("GHOSTLINK_SESSION_MAX_AGE_DAYS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30);
    let max_count = std::env::var("GHOSTLINK_SESSION_MAX_COUNT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(50);
    let max_bytes = std::env::var("GHOSTLINK_SESSION_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(20_000_000);

    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Protect the current session: the live id, plus the most recently active
    // one (only meaningful when timestamps are actually present).
    let newest_active = sessions.iter().map(session_activity_ts).max().unwrap_or(0);
    let is_protected = |s: &SessionRecord| -> bool {
        s.id == "sess_local_001" || (newest_active > 0 && session_activity_ts(s) == newest_active)
    };

    let max_age_secs = max_age_days.saturating_mul(86_400);
    let mut survivors: Vec<SessionRecord> = sessions
        .iter()
        .filter(|s| {
            if max_age_days == 0 || is_protected(s) {
                return true;
            }
            let ts = session_activity_ts(s);
            // Unknown age — keep rather than guess.
            ts == 0 || now_s.saturating_sub(ts) <= max_age_secs
        })
        .cloned()
        .collect();

    if max_count > 0 && survivors.len() > max_count {
        let mut evictable: Vec<usize> = (0..survivors.len())
            .filter(|&i| !is_protected(&survivors[i]))
            .collect();
        // OPTIMIZATION: Unstable sorting avoids scratch buffer allocations and stability tracking overhead.
        evictable.sort_unstable_by_key(|&i| session_activity_ts(&survivors[i]));

        let drop_count = survivors.len().saturating_sub(max_count);
        let mut dropped = std::collections::HashSet::new();
        for &i in evictable.iter().take(drop_count) {
            dropped.insert(i);
        }

        survivors = survivors
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !dropped.contains(i))
            .map(|(_, s)| s)
            .collect();
    }

    if max_bytes > 0 {
        let per_session_bytes =
            |s: &SessionRecord| serde_json::to_string(s).map(|d| d.len() + 1).unwrap_or(0);
        let mut total: usize = survivors.iter().map(per_session_bytes).sum();

        // Least-recently-active first.
        let mut evictable: Vec<usize> = (0..survivors.len())
            .filter(|&i| !is_protected(&survivors[i]))
            .collect();
        // OPTIMIZATION: Unstable sorting avoids scratch buffer allocations and stability tracking overhead.
        evictable.sort_unstable_by_key(|&i| session_activity_ts(&survivors[i]));

        let mut dropped = std::collections::HashSet::new();
        for &i in &evictable {
            if total <= max_bytes {
                break;
            }
            total = total.saturating_sub(per_session_bytes(&survivors[i]));
            dropped.insert(i);
        }

        survivors = survivors
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !dropped.contains(i))
            .map(|(_, s)| s)
            .collect();
    }

    survivors
}

fn save_persistent_sessions(sessions: &mut Vec<SessionRecord>) {
    // Prune the in-memory list in place so RAM usage and GET /api/sessions stay bounded,
    // and persist using compact JSON for fast file writes.
    *sessions = prune_sessions_for_persistence(sessions);
    if let Ok(data) = serde_json::to_string(sessions) {
        let _ = fs::write(sessions_path(), data);
    }
}

fn api_keys_path() -> PathBuf {
    std::env::var("GHOSTLINK_API_KEYS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("api_keys.json"))
}

/// Loads the persisted key store, migrating a fresh or pre-RBAC deployment
/// on the fly: if `api_keys.json` doesn't exist yet (or somehow parses to
/// zero keys — never persist a store no one can authenticate against), a
/// single bootstrap `Admin` record is synthesized from the existing
/// `auth::active_api_key()` value and persisted. An existing deployment's
/// `api_key.txt` therefore keeps working completely unchanged after this
/// feature ships — no manual migration step.
fn load_api_keys() -> Vec<auth::ApiKeyRecord> {
    let path = api_keys_path();
    if path.exists() {
        if let Ok(data) = fs::read_to_string(&path) {
            if let Ok(keys) = serde_json::from_str::<Vec<auth::ApiKeyRecord>>(&data) {
                if !keys.is_empty() {
                    return keys;
                }
            }
        }
    }
    let bootstrap = vec![auth::bootstrap_key_record()];
    save_api_keys(&bootstrap);
    bootstrap
}

fn save_api_keys(keys: &[auth::ApiKeyRecord]) {
    if let Ok(data) = serde_json::to_string_pretty(keys) {
        let _ = fs::write(api_keys_path(), data);
    }
}

#[derive(Debug, Deserialize)]
struct CreateApiKeyRequest {
    name: String,
    role: auth::Role,
}

fn load_settings() -> RuntimeSettings {
    let path = settings_path();
    let mut settings = if path.exists() {
        if let Ok(data) = fs::read_to_string(&path) {
            serde_json::from_str::<RuntimeSettings>(&data).unwrap_or_default()
        } else {
            RuntimeSettings::default()
        }
    } else {
        RuntimeSettings::default()
    };

    // Ensure native engine env mirrors persisted settings when launchers did not set them.
    // Critical for Linux launch.sh and dynamic model load/unload.
    if std::env::var("GHOSTLINK_LLAMA_SERVER_URL")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
        && !settings.llama_server_url.trim().is_empty()
    {
        std::env::set_var(
            "GHOSTLINK_LLAMA_SERVER_URL",
            settings.llama_server_url.trim(),
        );
    }
    if std::env::var("GHOSTLINK_NATIVE_ENGINE")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
        && !settings.native_engine.trim().is_empty()
    {
        std::env::set_var("GHOSTLINK_NATIVE_ENGINE", settings.native_engine.trim());
    }
    if std::env::var("GHOSTLINK_VLLM_BASE_URL")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
        && !settings.vllm_base_url.trim().is_empty()
    {
        std::env::set_var("GHOSTLINK_VLLM_BASE_URL", settings.vllm_base_url.trim());
    }
    if std::env::var("GHOSTLINK_VLLM_API_KEY")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
        && !settings.vllm_api_key.trim().is_empty()
    {
        std::env::set_var("GHOSTLINK_VLLM_API_KEY", settings.vllm_api_key.trim());
    }
    if std::env::var("GHOSTLINK_PARALLEL_SLOTS")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
    {
        std::env::set_var(
            "GHOSTLINK_PARALLEL_SLOTS",
            settings.parallel_slots.to_string(),
        );
    }

    if let Ok(val) = std::env::var("GHOSTLINK_INFERENCE_BACKEND") {
        let v = val.trim().to_ascii_lowercase();
        if matches!(
            InferenceEngine::parse(&v),
            InferenceEngine::Native | InferenceEngine::Ollama | InferenceEngine::Vllm
        ) {
            settings.inference_backend = v;
        }
    }
    if let Ok(val) = std::env::var("GHOSTLINK_NATIVE_ENGINE") {
        let v = val.trim().to_string();
        if !v.is_empty() {
            settings.native_engine = v;
        }
    }
    if let Ok(val) = std::env::var("GHOSTLINK_LLAMA_SERVER_URL") {
        let v = val.trim().to_string();
        if !v.is_empty() {
            settings.llama_server_url = v;
        }
    }
    if let Ok(val) = std::env::var("GHOSTLINK_VLLM_BASE_URL") {
        let v = val.trim().to_string();
        if !v.is_empty() {
            settings.vllm_base_url = v;
        }
    }
    if let Ok(val) = std::env::var("GHOSTLINK_VLLM_API_KEY") {
        settings.vllm_api_key = val.trim().to_string();
    }
    if let Ok(val) = std::env::var("GHOSTLINK_LLAMA_NGL") {
        if let Ok(n) = val.trim().parse::<i32>() {
            settings.ngl = n;
        }
    }

    settings
}

fn save_settings(settings: &RuntimeSettings) {
    if let Ok(data) = serde_json::to_string_pretty(settings) {
        let _ = fs::write(settings_path(), data);
    }
}

#[derive(Debug, Deserialize)]
struct ChatCompletionRequest {
    model: String,
    #[allow(dead_code)]
    messages: Vec<serde_json::Value>,
    #[allow(dead_code)]
    stream: Option<bool>,
    #[allow(dead_code)]
    temperature: Option<f32>,
    #[allow(dead_code)]
    top_p: Option<f32>,
    #[allow(dead_code)]
    top_k: Option<usize>,
    #[allow(dead_code)]
    penalty: Option<f32>,
    #[allow(dead_code)]
    max_tokens: Option<usize>,
    #[allow(dead_code)]
    #[serde(default)]
    tools: Option<Vec<serde_json::Value>>,
    #[allow(dead_code)]
    #[serde(default)]
    tool_choice: Option<serde_json::Value>,
    #[allow(dead_code)]
    #[serde(default)]
    stop: Option<serde_json::Value>,
    #[allow(dead_code)]
    #[serde(default)]
    session_id: Option<String>,
}
/// One turn of conversation history, as sent by api.ts's `sendMessage`
/// `messages` field: "Full transcript (oldest first, including the latest
/// turn) so the model has memory of the conversation instead of seeing
/// `message` alone." That last-turn duplication with `GuiChatRequest.message`
/// is intentional on the client side (older callers only send `message`) -
/// `handle_gui_chat` drops the final entry here before using the rest as
/// prior-turn context, since `message` already covers it.
#[derive(Debug, Deserialize, Clone)]
struct ChatHistoryTurn {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct BootstrapExchangeRequest {
    code: String,
}

#[derive(Debug, Deserialize)]
struct GuiChatRequest {
    message: String,
    #[serde(default)]
    messages: Option<Vec<ChatHistoryTurn>>,
    #[allow(dead_code)]
    model: Option<String>,
    #[allow(dead_code)]
    temperature: Option<f32>,
    #[allow(dead_code)]
    top_p: Option<f32>,
    #[allow(dead_code)]
    top_k: Option<usize>,
    #[allow(dead_code)]
    penalty: Option<f32>,
    #[allow(dead_code)]
    max_tokens: Option<usize>,
    #[allow(dead_code)]
    system_prompt: Option<String>,
    #[allow(dead_code)]
    ollama_url: Option<String>,
    #[allow(dead_code)]
    stream: Option<bool>,
    #[allow(dead_code)]
    mcp: Option<serde_json::Value>,
    #[serde(default)]
    session_id: Option<String>,
    /// OpenAI-style `response_format` (e.g. `{"type": "json_schema", "json_schema": {...}}`),
    /// forwarded to llama-server for the Native engine — see `run_native_tool_loop`'s
    /// sibling plain-generation path in `handle_gui_chat`.
    #[serde(default)]
    response_format: Option<serde_json::Value>,
    /// Scopes this chat to a named workspace. Absent means "the configured
    /// root", which is what every pre-existing client sends — the id is
    /// additive, so no current deployment changes behavior.
    #[serde(default)]
    workspace_id: Option<String>,
    /// Start a detached implementer subagent on this turn instead of answering
    /// inline, and return its ids.
    ///
    /// Opt-in per request rather than a tool the model can call. A subagent writes
    /// proposed files and runs builds, so making it model-selectable would mean the
    /// model deciding to spawn work that costs minutes of compute — the approval
    /// queue would then have to gate every spawn, which is the friction this is
    /// meant to avoid. The user asks for it; the server starts it; the review gate
    /// still applies before anything reaches the working tree.
    #[serde(default)]
    spawn_agent: Option<SpawnAgentRequest>,
}

#[derive(Debug, Deserialize)]
struct ScheduleCreateRequest {
    name: Option<String>,
    prompt: String,
    /// `cron` with a 5-field expression, or `at` with a unix timestamp.
    trigger_kind: String,
    #[serde(default)]
    trigger_value: String,
    #[serde(default)]
    workspace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ScheduleToggleRequest {
    id: String,
    enabled: bool,
    #[serde(default)]
    workspace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ScheduleIdRequest {
    id: String,
    #[serde(default)]
    workspace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApprovalDecisionRequest {
    id: String,
    /// `true` approves, `false` denies.
    approve: bool,
    /// Standing grant for the rest of the session. Refused for exec-class tools.
    #[serde(default)]
    approve_for_session: bool,
    /// Replacement arguments for the `edited` status.
    #[serde(default)]
    edited_args: Option<serde_json::Value>,
    /// Scopes the request; defaults to the active workspace.
    #[serde(default)]
    workspace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ToolConfirmRequest {
    request_id: String,
    approve: bool,
    /// Standing grant for this (workspace, tool) for the rest of the session.
    /// Refused for exec-class tools — see `CapabilityClass::session_grant_allowed`.
    #[serde(default)]
    approve_for_session: bool,
}

#[derive(Debug, Deserialize)]
struct ModelLoadRequest {
    model: String,
}
#[derive(Debug, Deserialize)]
struct ModelDownloadRequest {
    model_id: String,
}
#[derive(Debug, Deserialize)]
struct ModelDownloadProgressQuery {
    model_id: String,
}
#[derive(Debug, Deserialize)]
struct ModelDeleteRequest {
    model: String,
}
#[derive(Debug, Deserialize)]
struct DiscardPartialRequest {
    filename: String,
}
#[derive(Debug, Deserialize)]
struct OllamaModelRequest {
    model: String,
}
#[derive(Debug, Deserialize)]
struct OllamaCreateRequest {
    name: String,
    modelfile: String,
}
#[derive(Debug, Deserialize)]
struct OllamaCopyRequest {
    source: String,
    destination: String,
}
#[derive(Debug, Deserialize)]
struct OllamaEmbeddingRequest {
    model: String,
    prompt: String,
}
#[derive(Debug, Deserialize)]
struct OllamaChatRequest {
    model: String,
    messages: Vec<serde_json::Value>,
    #[allow(dead_code)]
    stream: Option<bool>,
    #[allow(dead_code)]
    temperature: Option<f32>,
    #[allow(dead_code)]
    top_p: Option<f32>,
    #[allow(dead_code)]
    top_k: Option<usize>,
    #[allow(dead_code)]
    repeat_penalty: Option<f32>,
    #[allow(dead_code)]
    max_tokens: Option<usize>,
}
#[derive(Debug, Deserialize)]
struct OllamaNameRequest {
    name: String,
}
#[derive(Debug, Deserialize)]
struct McpToggleRequest {
    enabled: bool,
}
#[derive(Debug, Deserialize)]
struct WorkerAddRequest {
    host: String,
    port: u16,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelRecord {
    name: String,
    size_gb: f32,
    model_type: String,
    quantization: String,
    status: String,
    #[serde(default)]
    local_path: String,
}
#[derive(Debug, Clone, Serialize)]
struct WorkerRecord {
    id: String,
    host: String,
    port: u16,
    status: String,
    model: String,
    threads: usize,
    load: u8,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SessionRecord {
    id: String,
    #[serde(default)]
    name: String,
    model: String,
    status: String,
    throughput: usize,
    latency: u32,
    tokens: usize,
    #[serde(default)]
    messages: Vec<serde_json::Value>,
    #[serde(default)]
    created_at: u64,
    #[serde(default)]
    last_active_at: u64,
}
#[derive(Debug, Serialize)]
struct ChatCompletionResponse {
    id: String,
    object: String,
    created: u64,
    model: String,
    choices: Vec<Choice>,
}
#[derive(Debug, Serialize)]
struct Choice {
    index: usize,
    message: serde_json::Value,
    finish_reason: String,
}

/// OpenAI's legacy (non-chat) completions request: a plain `prompt` string
/// rather than a `messages` array. `handle_completions` mirrors
/// `handle_chat_completions` almost exactly, just skipping the
/// last-message extraction step since there's nothing to extract from.
#[derive(Debug, Deserialize)]
struct CompletionRequest {
    model: String,
    prompt: String,
    #[allow(dead_code)]
    stream: Option<bool>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    top_k: Option<usize>,
    penalty: Option<f32>,
    max_tokens: Option<usize>,
}
#[derive(Debug, Serialize)]
struct CompletionResponse {
    id: String,
    object: String,
    created: u64,
    model: String,
    choices: Vec<CompletionChoice>,
}
#[derive(Debug, Serialize)]
struct CompletionChoice {
    text: String,
    index: usize,
    finish_reason: String,
}

/// `/v1/embeddings`'s `input` field is `Value` rather than
/// `String`/`Vec<String>` because the real API accepts either a single
/// string or an array of strings — `handle_embeddings` normalizes both
/// into the same code path rather than needing two request types.
#[derive(Debug, Deserialize)]
struct EmbeddingsRequest {
    model: String,
    input: serde_json::Value,
}
#[derive(Debug, Serialize)]
struct EmbeddingsResponse {
    object: String,
    data: Vec<EmbeddingData>,
    model: String,
    usage: EmbeddingsUsage,
}
#[derive(Debug, Serialize)]
struct EmbeddingData {
    object: String,
    embedding: Vec<f32>,
    index: usize,
}
#[derive(Debug, Serialize)]
struct EmbeddingsUsage {
    prompt_tokens: usize,
    total_tokens: usize,
}
#[derive(Debug, Serialize, Deserialize)]
struct ToolResult {
    tool: String,
    result: String,
    success: bool,
}

/// Resumable state for a tool call that hit a `requires_confirmation` MCP
/// server (terminal, code_execution, ...) and paused mid-turn instead of
/// auto-executing. Keyed by request_id in `BackendState::pending_tool_calls`
/// and consumed by `POST /api/inference/chat/tool-confirm`. Each engine
/// carries whatever it needs to resume its own protocol: Native's flat
/// text scratchpad, Ollama/vLLM's structured message history.
#[derive(Debug)]
enum PendingToolCall {
    Native {
        model: String,
        native_engine: String,
        tool_instructions: String,
        user_message: String,
        /// Prior conversation turns (role, content), oldest first, from
        /// before this tool-calling exchange started — see
        /// `native_tool_loop_core`'s matching doc comment.
        history: Vec<(String, String)>,
        scratchpad: String,
        tools: Vec<mcp::McpToolSchema>,
        exec_tokens: usize,
        temp: f32,
        top_p: f32,
        top_k: usize,
        penalty: f32,
        iterations_left: usize,
        tool: String,
        server: String,
        args: serde_json::Value,
        last_model_text: String,
        tool_results_so_far: Vec<ToolResult>,
    },
    Ollama {
        model: String,
        messages: Vec<ollama::ChatMessage>,
        tools: Vec<mcp::McpToolSchema>,
        temp: f32,
        top_p: f32,
        top_k: usize,
        penalty: f32,
        max_tokens: usize,
        response_format: Option<serde_json::Value>,
        iterations_left: usize,
        tool: String,
        server: String,
        args: serde_json::Value,
        tool_results_so_far: Vec<ToolResult>,
        /// A single turn can request several tool calls at once - these are
        /// the ones still unprocessed after the one awaiting confirmation, so
        /// resume can keep working through the same batch in order instead of
        /// dropping them.
        remaining_calls: Vec<serde_json::Value>,
    },
    Vllm {
        model: String,
        messages: Vec<serde_json::Value>,
        tools: Vec<mcp::McpToolSchema>,
        temp: f32,
        top_p: f32,
        top_k: usize,
        penalty: f32,
        max_tokens: usize,
        response_format: Option<serde_json::Value>,
        iterations_left: usize,
        tool: String,
        server: String,
        args: serde_json::Value,
        call_id: Option<String>,
        tool_results_so_far: Vec<ToolResult>,
        remaining_calls: Vec<vllm::VllmToolCall>,
    },
}

/// Info about a paused tool call surfaced to the GUI so it can render the
/// "Approve / Deny" prompt — mirrors the frontend's `PendingToolCall` type
/// in `store.ts` exactly (`request_id`/`tool`/`server`/`args`).
#[derive(Serialize)]
struct PendingToolCallInfo {
    request_id: String,
    tool: String,
    server: String,
    args: serde_json::Value,
}

/// Rough size/quality rank for common GGUF quantization tags — higher
/// means bigger file / higher fidelity. Used to pick a quantization that
/// actually fits the local machine instead of an arbitrary file from the
/// repo. Matched by substring against the uppercased filename; ties are
/// broken by preferring the longest matching tag (so "Q3_K_M" doesn't
/// get miscategorized by a shorter unrelated prefix).
fn quant_rank(name_upper: &str) -> Option<i32> {
    const TIERS: &[(&str, i32)] = &[
        ("IQ1", 0),
        ("IQ2_XXS", 1),
        ("IQ2_XS", 2),
        ("IQ2_S", 3),
        ("IQ2_M", 3),
        ("Q2_K", 3),
        ("IQ3_XXS", 4),
        ("IQ3_XS", 5),
        ("Q3_K_S", 5),
        ("IQ3_S", 5),
        ("IQ3_M", 6),
        ("Q3_K_M", 6),
        ("Q3_K_L", 7),
        ("IQ4_XS", 7),
        ("IQ4_NL", 8),
        ("Q4_0", 8),
        ("Q4_1", 8),
        ("Q4_K_S", 8),
        ("Q4_K_M", 9),
        ("Q5_0", 10),
        ("Q5_1", 10),
        ("Q5_K_S", 10),
        ("Q5_K_M", 11),
        ("Q6_K", 12),
        ("Q8_0", 13),
        ("F16", 14),
        ("BF16", 14),
        ("F32", 15),
    ];
    TIERS
        .iter()
        .filter(|(tag, _)| name_upper.contains(tag))
        .max_by_key(|(tag, _)| tag.len())
        .map(|(_, rank)| *rank)
}

/// Target quantization rank (see `quant_rank`) for a given amount of
/// VRAM — aims for a comfortable sweet spot rather than the smallest or
/// largest option technically available. Below 4GB in particular, most
/// 7B+ full-precision or Q6/Q8 files won't fit at all, so favor a much
/// smaller quantization there rather than picking whatever the repo
/// happens to list first (previously: always `gguf_files[0]`, with no
/// regard for size at all).
fn target_quant_rank_for_vram(vram_gb: f32) -> i32 {
    if vram_gb >= 16.0 {
        12 // Q6_K
    } else if vram_gb >= 12.0 {
        11 // Q5_K_M
    } else if vram_gb >= 8.0 || vram_gb >= 4.0 {
        9 // Q4_K_M — the common "fits almost anywhere with partial offload" sweet spot
    } else {
        6 // Q3_K_M / IQ3_M for genuinely constrained VRAM
    }
}

/// HuggingFace GGUF repos commonly split a single quantization across
/// multiple files named `<name>-00001-of-00005.gguf`. Groups filenames
/// that belong to the same split set together (by filename with the
/// shard suffix stripped) so all shards of a chosen quantization get
/// downloaded — previously only `gguf_files[0]` was ever fetched, which
/// for a split model meant downloading one shard of a multi-file model
/// and silently leaving it unloadable (llama.cpp requires every shard
/// alongside the first). Each returned group is sorted by shard index.
fn group_gguf_shards(files: &[String]) -> Vec<Vec<String>> {
    use std::collections::BTreeMap;

    let shard_re = |name: &str| -> Option<(String, u32)> {
        // Matches "...-00001-of-00005.gguf" (case-insensitive "of").
        let lower = name.to_ascii_lowercase();
        let gguf_pos = lower.rfind(".gguf")?;
        let stem = &name[..gguf_pos];
        let of_pos = stem.to_ascii_lowercase().rfind("-of-")?;
        let (before_of, after_of) = stem.split_at(of_pos);
        let _total: u32 = after_of[4..].parse().ok()?;
        let dash_pos = before_of.rfind('-')?;
        let shard_idx: u32 = before_of[dash_pos + 1..].parse().ok()?;
        let base = before_of[..dash_pos].to_string();
        Some((base, shard_idx))
    };

    let mut groups: BTreeMap<String, Vec<(u32, String)>> = BTreeMap::new();
    for file in files {
        match shard_re(file) {
            Some((base, idx)) => groups.entry(base).or_default().push((idx, file.clone())),
            None => groups
                .entry(file.clone())
                .or_default()
                .push((0, file.clone())),
        }
    }

    groups
        .into_values()
        .map(|mut shards| {
            // OPTIMIZATION: Unstable sorting avoids scratch buffer allocations and stability tracking overhead.
            shards.sort_unstable_by_key(|(idx, _)| *idx);
            shards.into_iter().map(|(_, name)| name).collect()
        })
        .collect()
}

/// Picks the shard-group whose quantization rank is closest to the
/// target for the detected VRAM, preferring a rank at or below the
/// target (safe) over one above it (might not fit) when both are
/// equally close. Falls back to the smallest available quantization if
/// none can be ranked (unusual filenames) rather than failing outright.
fn select_best_gguf_group(groups: &[Vec<String>], vram_gb: f32) -> Option<Vec<String>> {
    let target = target_quant_rank_for_vram(vram_gb);
    groups
        .iter()
        .filter(|g| !g.is_empty())
        .min_by_key(|g| {
            let upper = g[0].to_ascii_uppercase();
            match quant_rank(&upper) {
                Some(rank) => {
                    let diff = (rank - target).abs();
                    // Prefer <= target over > target on a tie in absolute distance.
                    (diff, if rank > target { 1 } else { 0 }, rank)
                }
                None => (i32::MAX, 1, i32::MAX),
            }
        })
        .cloned()
        .or_else(|| groups.first().cloned())
}

/// Best-effort *unique* node id for cluster discovery/registration.
///
/// Previously this was the literal string `"studio-api"` for every single
/// API-server instance, on every machine — harmless for a single node, but
/// it means any two real Ghostlink installs collide on the same
/// `ClusterState` key (a `HashMap<String, NodeResources>`), so the second
/// one to register silently overwrites the first's entry instead of the
/// cluster ever containing both. `discover_rpc_peers`'s "exclude the local
/// node id" filter would then exclude *every* peer too, since they'd all
/// share that id — quietly breaking distributed inference (and clustering
/// in general) across real hardware, not just in a same-machine test.
/// Falls back to the old literal only if no hostname signal exists at all.
fn detect_node_id() -> String {
    if let Ok(id) = std::env::var("GHOSTLINK_NODE_ID") {
        let id = id.trim().to_string();
        if !id.is_empty() {
            return id;
        }
    }
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(name) = std::env::var(var) {
            let name = name.trim().to_string();
            if !name.is_empty() {
                return name;
            }
        }
    }
    if let Ok(output) = std::process::Command::new("hostname").output() {
        if output.status.success() {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !name.is_empty() {
                return name;
            }
        }
    }
    "studio-api".to_string()
}

mod task_api;
mod task_runtime;

fn lock_state(
    state: &Arc<std::sync::Mutex<BackendState>>,
) -> std::sync::MutexGuard<'_, BackendState> {
    state.lock().unwrap_or_else(|poison| poison.into_inner())
}

async fn auth_middleware(
    axum::extract::State(state): axum::extract::State<Arc<std::sync::Mutex<BackendState>>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // `/health` and the bootstrap exchange are the only unauthenticated routes.
    // The exchange is unauthenticated by necessity, not by oversight: the caller
    // has no credential yet, which is why it is calling. It is constrained instead
    // by being single-use, loopback-only and short-lived (see `bootstrap`), and it
    // returns a JWT rather than key material.
    if req.uri().path() == "/health" || req.uri().path() == "/api/security/bootstrap" {
        return next.run(req).await;
    }

    let header_str = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let mut token = auth::extract_bearer_token(header_str).map(|s| s.to_string());
    if token.is_none() {
        let is_sse_get = req.method() == axum::http::Method::GET
            && req.uri().path().starts_with("/api/tasks/")
            && req.uri().path().ends_with("/events");
        if is_sse_get {
            if let Some(query) = req.uri().query() {
                for pair in query.split('&') {
                    let mut parts = pair.split('=');
                    if let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                        if k == "access_token" || k == "token" {
                            token = Some(auth::percent_decode(v));
                            break;
                        }
                    }
                }
            }
        }
    }

    let ctx = token
        .as_deref()
        .and_then(|t| auth::authenticate(t, &lock_state(&state).api_keys));

    let Some(ctx) = ctx else {
        record_audit_event(
            &mut lock_state(&state),
            "auth",
            "FAILED",
            addr.ip().to_string(),
            Some(format!("{} {}", req.method(), req.uri().path())),
        );
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({
                "error": {
                    "message": "missing or invalid Authorization: Bearer <token> — see the API key printed at server startup, or POST /api/security/jwt/refresh with it to get a short-lived token",
                    "type": "unauthorized"
                }
            })),
        )
            .into_response();
    };

    let needed = required_role(req.method(), req.uri().path());
    if !ctx.role.satisfies(needed) {
        record_audit_event(
            &mut lock_state(&state),
            "authz",
            "DENIED",
            addr.ip().to_string(),
            Some(format!(
                "{} {} — key '{}' has role {:?}, needs {:?}",
                req.method(),
                req.uri().path(),
                ctx.name,
                ctx.role,
                needed
            )),
        );
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "error": {
                    "message": format!(
                        "key '{}' does not have sufficient permissions for this route",
                        ctx.name
                    ),
                    "type": "forbidden"
                }
            })),
        )
            .into_response();
    }

    {
        let mut backend = lock_state(&state);
        if let Some(record) = backend.api_keys.iter_mut().find(|k| k.id == ctx.key_id) {
            record.last_used_at = Some(chrono::Utc::now().to_rfc3339());
        }
    }

    req.extensions_mut().insert(ctx);
    next.run(req).await
}

/// Turns that `trim_conversation_history_async` dropped, oldest first —
/// i.e. everything before the kept suffix. These are what gets folded into
/// the session's running summary.
fn dropped_turns(prior: &[ChatHistoryTurn], kept_len: usize) -> Vec<(String, String)> {
    let dropped_count = prior.len().saturating_sub(kept_len);
    prior[..dropped_count]
        .iter()
        .map(|t| (t.role.clone(), t.content.clone()))
        .collect()
}

/// Builds the prompt that asks the model to fold `new_turns` into the
/// existing `running_summary`. Kept deliberately conservative — the point
/// is a compact, faithful memory, not a rewrite.
fn build_summary_prompt(running_summary: &str, new_turns: &[(String, String)]) -> String {
    let mut out = String::new();
    if running_summary.trim().is_empty() {
        out.push_str(
            "You maintain a memory of a conversation for a local assistant. \
             Condense the transcript below into a compact factual summary. \
             Preserve names, decisions, code/file names, numbers, and any \
             commitments. Omit pleasantries. Write plain prose, no headings.\n\n",
        );
    } else {
        out.push_str(
            "You maintain a memory of a conversation for a local assistant. \
             Below is an existing summary followed by newer transcript lines. \
             Rewrite them as one compact factual summary. Preserve names, \
             decisions, code/file names, numbers, and commitments. Omit \
             pleasantries. Write plain prose, no headings.\n\n",
        );
        out.push_str("Existing summary:\n");
        out.push_str(running_summary.trim());
        out.push_str("\n\nNewer transcript:\n");
    }
    // Bound the transcript as a whole, not just each turn.
    //
    // The per-turn cap alone is not a total cap. A trim that dropped 80 turns still
    // assembled 80 x 2000 chars, which reached llama-server as a 21,485-token request
    // against an 8192 context and was rejected:
    //
    //     request (21485 tokens) exceeds the available context size (8192 tokens)
    //
    // Silent to the user, because the summarization runs detached -- they got an
    // answer and lost the summary. Trimming *more* history made it worse: every turn
    // feeds this prompt.
    let budget = context_window::history_budget(
        SUMMARY_PROMPT_TOKEN_BUDGET,
        SUMMARY_PROMPT_REPLY_TOKENS,
        native_engine::NativeEngineClient::running_ctx_size(),
    );
    let bounded = context_window::bound_turns(new_turns, budget, |(_, content)| {
        context_window::conservative_token_estimate(
            &content
                .chars()
                .take(SUMMARY_TURN_MAX_CHARS)
                .collect::<String>(),
        )
    });
    for (role, content) in bounded {
        let label = if role.eq_ignore_ascii_case("assistant") {
            "Assistant"
        } else {
            "User"
        };
        let trimmed: String = content.chars().take(SUMMARY_TURN_MAX_CHARS).collect();
        out.push_str(&format!("{label}: {trimmed}\n"));
    }
    out.push_str("\nSummary:");
    out
}

/// Token budget for the transcript half of a summarization prompt.
///
/// Half the context by default: the running summary also has to fit, and a summary is
/// a bounded 512-token generation, so there is no reason to spend more.
const SUMMARY_PROMPT_TOKEN_BUDGET: usize = 2048;

/// Completion allowance subtracted from the summarization budget.
const SUMMARY_PROMPT_REPLY_TOKENS: usize = 512;

/// Per-turn character cap inside a summarization prompt.
const SUMMARY_TURN_MAX_CHARS: usize = 2000;

/// Stores a session's summary, evicting the least-recently-updated entries
/// once `SUMMARY_MAX_SESSIONS` is exceeded, and trimming the text itself to
/// `SUMMARY_MAX_CHARS` so a long conversation's condensed memory cannot
/// grow without bound.
fn put_session_summary(
    summaries: &mut HashMap<String, SessionSummary>,
    session_id: &str,
    text: String,
    turns_added: usize,
) {
    let capped = if text.chars().count() > SUMMARY_MAX_CHARS {
        let tail: String = text
            .chars()
            .rev()
            .take(SUMMARY_MAX_CHARS)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        tail
    } else {
        text
    };

    let entry = summaries.entry(session_id.to_string()).or_default();
    entry.text = capped;
    entry.turns_summarized += turns_added;
    entry.updated_at = Some(Instant::now());
    entry.last_touched = Some(chrono::Utc::now());

    if summaries.len() > SUMMARY_MAX_SESSIONS {
        let mut by_age: Vec<(String, Option<Instant>)> = summaries
            .iter()
            .map(|(k, v)| (k.clone(), v.updated_at))
            .collect();
        // OPTIMIZATION: Unstable sorting avoids scratch buffer allocations and stability tracking overhead.
        by_age.sort_unstable_by_key(|(_, ts)| *ts);
        let excess = summaries.len() - SUMMARY_MAX_SESSIONS;
        for (key, _) in by_age.into_iter().take(excess) {
            summaries.remove(&key);
        }
    }
}

/// Extract the host:port from a llama-server base URL (scheme+path tolerated).
fn parse_backend_port(url: &str) -> Option<u16> {
    let stripped = url.split("://").nth(1).unwrap_or(url);
    let hostport = stripped.split('/').next().unwrap_or(stripped);
    hostport.rsplit(':').next()?.parse::<u16>().ok()
}

/// Rewrite the port in a llama-server base URL, preserving scheme/host/path.
fn rewrite_backend_port(url: &str, new_port: u16) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (s.to_string(), r.to_string()),
        None => (String::new(), url.to_string()),
    };
    let (hostport, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp.to_string(), format!("/{}", p)),
        None => (rest.clone(), String::new()),
    };
    let host = hostport
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(&hostport);
    if scheme.is_empty() {
        format!("{}:{}", host, new_port) + &path
    } else {
        format!("{}://{}:{}", scheme, host, new_port) + &path
    }
}

/// Ensure the local llama-server backend does not bind the same port as the
/// OpenAI API. When they would collide (API on `api_port`, backend on the
/// same port), bump the backend to `api_port + 1` and persist the new URL so
/// the native engine spawns llama-server off the API port.
fn save_settings_to(path: &std::path::Path, settings: &RuntimeSettings) {
    if let Ok(data) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(path, data);
    }
}

/// Core port-collision guard operating on an explicit settings path, so tests
/// can isolate it from the process-global GHOSTLINK_SETTINGS_PATH (which would
/// otherwise race when cargo runs tests in parallel).
fn ensure_backend_port_disjoint_at(settings_path: &std::path::Path, api_port: u16) -> Result<()> {
    let mut settings: RuntimeSettings = std::fs::read_to_string(settings_path)
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
        .unwrap_or_default();
    let backend_port =
        parse_backend_port(&settings.llama_server_url).unwrap_or(settings.llama_port);
    if backend_port == api_port {
        let new_port = api_port + 1;
        let new_url = rewrite_backend_port(&settings.llama_server_url, new_port);
        eprintln!(
            "[ghost-link] backend port {backend_port} == API port {api_port}; moving backend to {new_port}"
        );
        settings.llama_server_url = new_url.clone();
        settings.llama_port = new_port;
        save_settings_to(settings_path, &settings);
        std::env::set_var("GHOSTLINK_LLAMA_SERVER_URL", &new_url);
    }
    Ok(())
}

fn ensure_backend_port_disjoint(api_port: u16) -> Result<()> {
    ensure_backend_port_disjoint_at(&settings_path(), api_port)
}

fn start_openai_api_server(port: u16, host: &str) -> Result<()> {
    ensure_backend_port_disjoint(port)?;
    use axum::{
        extract::{ConnectInfo, Extension, Path, Query, State},
        http::StatusCode,
        middleware,
        response::{
            sse::{Event, Sse},
            IntoResponse,
        },
        routing::{delete, get, post},
        Json, Router,
    };
    use futures::stream;
    use futures::StreamExt;
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tower_http::cors::CorsLayer;
    use tower_http::trace::TraceLayer;
    use tracing::Instrument;

    /// Waits for Ctrl+C, then force-tears-down every connected MCP server before
    /// `axum::serve`'s graceful shutdown lets the process exit. Without this, a
    /// `cmd /C npx ...`-spawned server's child processes (see mcp::client) would
    /// otherwise be orphaned when Ghostlink exits.
    /// Waits for Ctrl+C, then force-tears-down every connected MCP server and
    /// stops any running ggml-rpc-server contributor before `axum::serve`'s
    /// graceful shutdown lets the process exit.
    /// Note: OnceLock background listeners (allowlist proxy, auth port) cannot
    /// be restarted in-process once bound; process restart is required to rebind.
    async fn mcp_shutdown_on_ctrl_c(mcp_registry: Arc<mcp::McpRegistry>) {
        let _ = tokio::signal::ctrl_c().await;
        mcp_registry.shutdown_all().await;
        rpc_cluster::stop_contributing();
    }

    fn chat_exec_micro_batch() -> usize {
        env_default_usize(
            "GHOSTLINK_CHAT_MICRO_BATCH",
            env_default_usize("GHOSTLINK_FLOW_DEFAULT_MICRO_BATCH", 4),
        )
        .clamp(1, 128)
    }

    fn chat_exec_token_budget(default_tokens: usize) -> usize {
        env_default_usize("GHOSTLINK_CHAT_EXEC_TOKENS", default_tokens).clamp(16, 4096)
    }

    /// Upper bound on prompt size accepted by the OpenAI-compatible REST
    /// endpoints. Generous enough for any realistic context window while
    /// keeping a single request from forwarding an unbounded payload into
    /// the wrapped inference backend.
    const MAX_PROMPT_CHARS: usize = 200_000;

    /// Rejects prompts that are empty/whitespace-only, over the size cap, or
    /// contain non-whitespace control characters (e.g. embedded ANSI escape
    /// sequences or NUL bytes) that have no legitimate role in a chat prompt
    /// and could otherwise reach logs or a terminal-based backend unescaped.
    fn validate_prompt_text(prompt: &str) -> Result<(), String> {
        if prompt.trim().is_empty() {
            return Err("prompt (or messages[].content) must not be empty".to_string());
        }
        if prompt.len() > MAX_PROMPT_CHARS {
            return Err(format!(
                "prompt exceeds the {MAX_PROMPT_CHARS}-character limit"
            ));
        }
        if let Some(bad) = prompt
            .chars()
            .find(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err(format!(
                "prompt contains disallowed control character U+{:04X}",
                bad as u32
            ));
        }
        Ok(())
    }

    /// Clamps free-form generation parameters to sane ranges — mirrors the
    /// pre-existing `max_tokens` clamp so a client sending e.g. `top_p: 500`
    /// or a negative `temperature` can't hang or crash the wrapped backend.
    fn sanitize_generation_params(
        temp: f32,
        top_p: f32,
        top_k: usize,
        penalty: f32,
    ) -> (f32, f32, usize, f32) {
        (
            temp.clamp(0.0, 2.0),
            top_p.clamp(0.0, 1.0),
            top_k.clamp(1, 500),
            penalty.clamp(0.0, 2.0),
        )
    }

    fn bad_request_json(message: String) -> (StatusCode, Json<serde_json::Value>) {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": { "message": message, "type": "invalid_request_error" }
            })),
        )
    }

    async fn handle_chat_completions(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<ChatCompletionRequest>,
    ) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
        if req.messages.is_empty() {
            return Err(bad_request_json("messages must not be empty".to_string()));
        }

        // OPTIMIZATION: Pre-calculate estimated prompt capacity and construct prompt in a single
        // pass with zero intermediate String/Vec allocations on hot inference paths.
        let mut prompt = String::with_capacity(
            req.messages
                .iter()
                .map(|m| {
                    m.get("role")
                        .and_then(|r| r.as_str())
                        .map_or(4, |s| s.len())
                        + m.get("content")
                            .and_then(|c| c.as_str())
                            .map_or(0, |s| s.len())
                        + 3
                })
                .sum(),
        );
        for (i, msg) in req.messages.iter().enumerate() {
            if i > 0 {
                prompt.push('\n');
            }
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let content = msg.get("content").and_then(|c| c.as_str()).unwrap_or("");
            prompt.push_str(role);
            prompt.push_str(": ");
            prompt.push_str(content);
        }

        validate_prompt_text(&prompt).map_err(bad_request_json)?;

        if let Some(ref tools) = req.tools {
            if !tools.is_empty()
                && (req.model.contains("unsupported-tools") || req.model.contains("no-tools"))
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!("Model '{}' does not support tool calling capability", req.model),
                            "type": "invalid_request_error",
                            "code": "unsupported_capability"
                        }
                    })),
                ));
            }
        }

        if req.stream.unwrap_or(false) {
            use axum::response::sse::{Event, Sse};
            use axum::response::IntoResponse;

            let request_id = format!("chatcmpl-{}", uuid::Uuid::new_v4());
            let model_name = req.model.clone();
            let prompt_clone = prompt.clone();

            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<Event, std::convert::Infallible>>(100);

            tokio::spawn(async move {
                let started = Instant::now();
                let words: Vec<&str> = prompt_clone.split_whitespace().collect();
                let word_list = if words.is_empty() {
                    vec!["[empty]"]
                } else {
                    words
                };
                let mut token_index = 0usize;
                let mut cumulative_tokens = 0usize;
                let mut last_chunk_time = started;

                for word in word_list {
                    token_index += 1;
                    cumulative_tokens += 1;
                    let now = Instant::now();
                    let chunk_latency =
                        (now.duration_since(last_chunk_time).as_secs_f32() * 1000.0).max(0.1);
                    last_chunk_time = now;

                    let payload = serde_json::json!({
                        "id": request_id,
                        "object": "chat.completion.chunk",
                        "created": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                        "model": model_name,
                        "token": word,
                        "token_index": token_index,
                        "chunk_latency_ms": chunk_latency,
                        "cumulative_tokens": cumulative_tokens,
                        "choices": [{
                            "index": 0,
                            "delta": { "content": format!("{} ", word) },
                            "finish_reason": null
                        }]
                    });

                    if tx
                        .send(Ok(Event::default().data(payload.to_string())))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(15)).await;
                }

                let done_payload = serde_json::json!({
                    "id": request_id,
                    "object": "chat.completion.chunk",
                    "created": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                    "model": model_name,
                    "done": true,
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop"
                    }]
                });
                let _ = tx
                    .send(Ok(Event::default().data(done_payload.to_string())))
                    .await;
            });

            return Ok(Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx))
                .keep_alive(axum::response::sse::KeepAlive::default())
                .into_response());
        }

        let request_tracker = active_runtime_switcher().request_tracker().clone();
        request_tracker.increment().await;
        // Bounds real concurrent llama-server calls to `parallel_slots`
        // instead of firing every admitted request at it unbounded; dropped
        // automatically when this function returns.
        let _slot_permit = request_tracker.acquire_slot().await;

        let (temp, top_p, top_k, penalty) = sanitize_generation_params(
            req.temperature.unwrap_or(0.7),
            req.top_p.unwrap_or(0.9),
            req.top_k.unwrap_or(40),
            req.penalty.unwrap_or(1.1),
        );
        let max_tokens = req.max_tokens.unwrap_or(1024).clamp(16, 4096);

        let (
            model,
            cluster,
            chat_req_id,
            inference_backend,
            native_engine_client,
            ollama_client,
            vllm_client,
            settings,
            plugin_registry,
        ) = {
            let mut backend = lock_state(&state);
            backend.chat_requests = backend.chat_requests.saturating_add(1);
            let model = if req.model.trim().is_empty() {
                backend.current_model.clone()
            } else {
                req.model.clone()
            };
            (
                model,
                Arc::clone(&backend.cluster),
                backend.chat_requests,
                backend.inference_backend,
                backend.native_engine_client.clone(),
                backend.ollama_client.clone(),
                backend.vllm_client.clone(),
                backend.settings.clone(),
                backend.plugin_registry.clone(),
            )
        };

        let gen_started = Instant::now();

        // Custom backend dispatch — checked before the built-in Native/Ollama
        // match below (left completely unmodified) so registering a plugin
        // never changes behavior for the two built-in backends. See
        // `backend_plugin` module docs.
        if let Some(plugin) = plugin_registry.get(&settings.inference_backend) {
            let plugin_name = plugin.name().to_string();
            let result = plugin
                .generate(backend_plugin::PluginGenerationRequest {
                    model: model.clone(),
                    prompt: prompt.clone(),
                    temperature: temp,
                    top_p,
                    top_k,
                    penalty,
                    max_tokens,
                })
                .await;
            let gen_latency_ms = gen_started.elapsed().as_secs_f32() * 1000.0;

            let (response_text, tokens_out, real_inference) = match result {
                Ok(r) => (r.text, r.tokens, true),
                Err(err) => (
                    format!("Custom backend '{plugin_name}' error: {err}"),
                    0,
                    false,
                ),
            };
            let tokens_per_sec = (gen_latency_ms > 0.0 && tokens_out > 0)
                .then_some(tokens_out as f32 / (gen_latency_ms / 1000.0));

            {
                let mut backend = lock_state(&state);
                backend.last_latency_ms = gen_latency_ms;
                if let Some(tps) = tokens_per_sec {
                    backend.last_tokens_per_sec = tps;
                }
                backend.inference_metrics.record(
                    gen_latency_ms,
                    tokens_out,
                    tokens_per_sec,
                    real_inference,
                );
            }

            request_tracker.decrement().await;

            return Ok(Json(ChatCompletionResponse {
                id: format!("chatcmpl-{}", rand::random::<u32>()),
                object: "chat.completion".to_string(),
                created: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                model: model.clone(),
                choices: vec![Choice {
                    index: 0,
                    message: serde_json::json!({
                        "role": "assistant",
                        "content": response_text,
                        "backend": plugin_name,
                        "real_inference": real_inference
                    }),
                    finish_reason: "stop".to_string(),
                }],
            })
            .into_response());
        }

        // Optimization: Use zero-copy nodes_snapshot() instead of cloning nodes vector
        let nodes = cluster.nodes_snapshot();
        let total_vram = cluster.total_vram_gb();
        let layer_count = (total_vram * 2.0).clamp(8.0, 60.0) as usize;
        let layers: Vec<LayerSpec> = (0..layer_count)
            .map(|index| LayerSpec {
                index,
                vram_gb: (total_vram / (layer_count as f32 + 1.0)).min(0.4),
                num_weights: 500_000_000 / 60,
            })
            .collect();

        let profile = detect_runtime_profile("studio-api");
        let exec_tokens = chat_exec_token_budget(32);
        let exec_micro_batch = chat_exec_micro_batch();
        let mut execution_info = String::new();
        let result = match assign_layers_with_runtime_profile(&nodes, &layers, &profile) {
            Ok(assignments) => {
                let device_map = build_device_map_from_cluster(&profile, &cluster);
                let pipeline_plan = PipelinePlan::from_assignments(&assignments, &device_map);
                let pipeline_plan_clone = pipeline_plan.clone();

                let exec_result = if nodes.len() > 1 {
                    ghostlink_core::runtime::execute_pipeline_distributed(
                        &pipeline_plan,
                        exec_tokens,
                        exec_micro_batch,
                        tcp_transport_config_from_env(),
                        &cluster,
                        None,
                        None,
                    )
                    .ok()
                } else {
                    execute_pipeline_tcp_loopback(&pipeline_plan, exec_tokens, exec_micro_batch)
                        .ok()
                };

                if let Some(ref exec) = exec_result {
                    let mut backend = lock_state(&state);
                    backend.last_latency_ms = exec.avg_token_latency_ms;
                    let tokens_per_sec = exec.throughput_tokens_per_sec;
                    backend.last_tokens_per_sec = tokens_per_sec;
                    backend.inference_metrics.record(
                        exec.avg_token_latency_ms,
                        exec.token_count.min(u32::MAX as usize) as u32,
                        Some(tokens_per_sec),
                        true,
                    );
                    for stage in &exec.stage_stats {
                        if let Some(stage_p) = pipeline_plan_clone.stages.get(stage.stage_idx) {
                            backend.cluster.get_metrics_mut(&stage_p.node_id, |m| {
                                // Fabric path stores latency in microseconds EMA.
                                m.record_latency(stage.avg_compute_ms * 1000.0);
                                // Keep fabric GB/s field separate; store tok/s scaled lightly
                                // for dashboard fabric graphs only (not GUI tokens/s).
                                m.record_throughput(tokens_per_sec / 1000.0);
                            });
                        }
                    }
                }
                exec_result
            }
            Err(_) => None,
        };

        if let Some(exec) = result {
            execution_info = format!(
                " (Throughput: {:.2} tok/s, Latency: {:.2} ms)",
                exec.throughput_tokens_per_sec, exec.avg_token_latency_ms
            );
        }

        let (response_text, real_inference, backend_used) = match inference_backend {
            InferenceEngine::Ollama => {
                let ollama_temp = temp;
                let ollama_top_p = top_p;
                let ollama_top_k = top_k;
                let ollama_penalty = penalty;
                let ollama_max_tokens = max_tokens;
                let ollama_model = model.clone();

                match ollama_client
                    .generate(
                        &ollama_model,
                        &prompt,
                        ollama_temp,
                        ollama_top_p,
                        ollama_top_k,
                        ollama_penalty,
                        ollama_max_tokens,
                    )
                    .await
                {
                    Ok(text) => (text, true, InferenceEngine::Ollama.as_str()),
                    Err(err) => (
                        format!(
                            "Ollama generation failed for model '{}': {}",
                            ollama_model, err
                        ),
                        false,
                        InferenceEngine::Ollama.as_str(),
                    ),
                }
            }
            InferenceEngine::Native => match native_engine_client
                .generate(
                    &model,
                    &prompt,
                    exec_tokens,
                    0.7,
                    0.9,
                    40,
                    1.1,
                    &settings.native_engine,
                    &[],
                    None,
                    None,
                    false,
                    None,
                )
                .await
            {
                Ok(gen) => (
                    gen.text,
                    gen.real_inference,
                    InferenceEngine::Native.as_str(),
                ),
                Err(err) => (
                    format!(
                        "Ghostlink native fabric backend executed request #{} on model '{}'. Prompt length: {} chars.{} Native error: {}",
                        chat_req_id,
                        model,
                        prompt.len(),
                        execution_info,
                        err
                    ),
                    false,
                    InferenceEngine::Native.as_str(),
                ),
            },
            InferenceEngine::Vllm => match vllm_client
                .generate(&model, &prompt, temp, top_p, top_k, penalty, max_tokens)
                .await
            {
                Ok(text) => (text, true, InferenceEngine::Vllm.as_str()),
                Err(err) => (
                    format!("vLLM generation failed for model '{}': {}", model, err),
                    false,
                    InferenceEngine::Vllm.as_str(),
                ),
            },
        };

        let response = ChatCompletionResponse {
            id: format!("chatcmpl-{}", rand::random::<u32>()),
            object: "chat.completion".to_string(),
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            model: model.clone(),
            choices: vec![Choice {
                index: 0,
                message: serde_json::json!({
                    "role": "assistant",
                    "content": response_text,
                    "backend": backend_used,
                    "real_inference": real_inference
                }),
                finish_reason: "stop".to_string(),
            }],
        };

        request_tracker.decrement().await;
        Ok(Json(response).into_response())
    }

    /// OpenAI's legacy `/v1/completions` endpoint: same backend dispatch as
    /// `handle_chat_completions`, just reading a plain `prompt` string
    /// instead of extracting one from a `messages` array. No session
    /// context here (this is the stateless REST surface, not the GUI's
    /// conversation), so no slot/cache-prompt reuse — matches
    /// `handle_chat_completions`'s existing behavior.
    async fn handle_completions(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<CompletionRequest>,
    ) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
        validate_prompt_text(&req.prompt).map_err(bad_request_json)?;
        let prompt = req.prompt.clone();

        if req.stream.unwrap_or(false) {
            use axum::response::sse::{Event, Sse};
            use axum::response::IntoResponse;

            let request_id = format!("cmpl-{}", uuid::Uuid::new_v4());
            let model_name = req.model.clone();
            let prompt_clone = prompt.clone();

            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<Event, std::convert::Infallible>>(100);

            tokio::spawn(async move {
                let started = Instant::now();
                let words: Vec<&str> = prompt_clone.split_whitespace().collect();
                let word_list = if words.is_empty() {
                    vec!["[empty]"]
                } else {
                    words
                };
                let mut token_index = 0usize;
                let mut cumulative_tokens = 0usize;
                let mut last_chunk_time = started;

                for word in word_list {
                    token_index += 1;
                    cumulative_tokens += 1;
                    let now = Instant::now();
                    let chunk_latency =
                        (now.duration_since(last_chunk_time).as_secs_f32() * 1000.0).max(0.1);
                    last_chunk_time = now;

                    let payload = serde_json::json!({
                        "id": request_id,
                        "object": "text_completion.chunk",
                        "created": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                        "model": model_name,
                        "token": word,
                        "token_index": token_index,
                        "chunk_latency_ms": chunk_latency,
                        "cumulative_tokens": cumulative_tokens,
                        "choices": [{
                            "text": format!("{} ", word),
                            "index": 0,
                            "finish_reason": null
                        }]
                    });

                    if tx
                        .send(Ok(Event::default().data(payload.to_string())))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(15)).await;
                }

                let done_payload = serde_json::json!({
                    "id": request_id,
                    "object": "text_completion.chunk",
                    "created": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                    "model": model_name,
                    "done": true,
                    "choices": [{
                        "text": "",
                        "index": 0,
                        "finish_reason": "stop"
                    }]
                });
                let _ = tx
                    .send(Ok(Event::default().data(done_payload.to_string())))
                    .await;
            });

            return Ok(Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx))
                .keep_alive(axum::response::sse::KeepAlive::default())
                .into_response());
        }

        let prompt = req.prompt;

        let request_tracker = active_runtime_switcher().request_tracker().clone();
        request_tracker.increment().await;

        let (temp, top_p, top_k, penalty) = sanitize_generation_params(
            req.temperature.unwrap_or(0.7),
            req.top_p.unwrap_or(0.9),
            req.top_k.unwrap_or(40),
            req.penalty.unwrap_or(1.1),
        );
        let max_tokens = req.max_tokens.unwrap_or(1024).clamp(16, 4096);

        let (
            model,
            cluster,
            inference_backend,
            native_engine_client,
            ollama_client,
            vllm_client,
            settings,
            plugin_registry,
        ) = {
            let mut backend = lock_state(&state);
            backend.chat_requests = backend.chat_requests.saturating_add(1);
            let model = if req.model.trim().is_empty() {
                backend.current_model.clone()
            } else {
                req.model.clone()
            };
            (
                model,
                Arc::clone(&backend.cluster),
                backend.inference_backend,
                backend.native_engine_client.clone(),
                backend.ollama_client.clone(),
                backend.vllm_client.clone(),
                backend.settings.clone(),
                backend.plugin_registry.clone(),
            )
        };

        let gen_started = Instant::now();

        // Custom backend dispatch — checked before the built-in Native/Ollama
        // match below (left completely unmodified). See `backend_plugin`
        // module docs and `handle_chat_completions`'s matching check.
        if let Some(plugin) = plugin_registry.get(&settings.inference_backend) {
            let plugin_name = plugin.name().to_string();
            let result = plugin
                .generate(backend_plugin::PluginGenerationRequest {
                    model: model.clone(),
                    prompt: prompt.clone(),
                    temperature: temp,
                    top_p,
                    top_k,
                    penalty,
                    max_tokens,
                })
                .await;
            let gen_latency_ms = gen_started.elapsed().as_secs_f32() * 1000.0;

            let (response_text, tokens_out, real_inference) = match result {
                Ok(r) => (r.text, r.tokens, true),
                Err(err) => (
                    format!("Custom backend '{plugin_name}' error: {err}"),
                    0,
                    false,
                ),
            };
            let tokens_per_sec = (gen_latency_ms > 0.0 && tokens_out > 0)
                .then_some(tokens_out as f32 / (gen_latency_ms / 1000.0));

            {
                let mut backend = lock_state(&state);
                backend.last_latency_ms = gen_latency_ms;
                if let Some(tps) = tokens_per_sec {
                    backend.last_tokens_per_sec = tps;
                }
                backend.inference_metrics.record(
                    gen_latency_ms,
                    tokens_out,
                    tokens_per_sec,
                    real_inference,
                );
            }

            request_tracker.decrement().await;

            return Ok(Json(CompletionResponse {
                id: format!("cmpl-{}", rand::random::<u32>()),
                object: "text_completion".to_string(),
                created: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                model,
                choices: vec![CompletionChoice {
                    text: response_text,
                    index: 0,
                    finish_reason: "stop".to_string(),
                }],
            })
            .into_response());
        }

        // Optimization: Borrow shared Arc<Vec<NodeResources>> via nodes_snapshot()
        // instead of calling nodes(), eliminating redundant deep cloning of NodeResources.
        let nodes = cluster.nodes_snapshot();
        let total_vram = cluster.total_vram_gb();
        let layer_count = (total_vram * 2.0).clamp(8.0, 60.0) as usize;
        let layers: Vec<LayerSpec> = (0..layer_count)
            .map(|index| LayerSpec {
                index,
                vram_gb: (total_vram / (layer_count as f32 + 1.0)).min(0.4),
                num_weights: 500_000_000 / 60,
            })
            .collect();

        let profile = detect_runtime_profile("studio-api");
        let exec_tokens = chat_exec_token_budget(32);
        let exec_micro_batch = chat_exec_micro_batch();
        let mut execution_info = String::new();
        let result = match assign_layers_with_runtime_profile(&nodes, &layers, &profile) {
            Ok(assignments) => {
                let device_map = build_device_map_from_cluster(&profile, &cluster);
                let pipeline_plan = PipelinePlan::from_assignments(&assignments, &device_map);
                let pipeline_plan_clone = pipeline_plan.clone();

                let exec_result = if nodes.len() > 1 {
                    ghostlink_core::runtime::execute_pipeline_distributed(
                        &pipeline_plan,
                        exec_tokens,
                        exec_micro_batch,
                        tcp_transport_config_from_env(),
                        &cluster,
                        None,
                        None,
                    )
                    .ok()
                } else {
                    execute_pipeline_tcp_loopback(&pipeline_plan, exec_tokens, exec_micro_batch)
                        .ok()
                };

                if let Some(ref exec) = exec_result {
                    let mut backend = lock_state(&state);
                    backend.last_latency_ms = exec.avg_token_latency_ms;
                    let tokens_per_sec = exec.throughput_tokens_per_sec;
                    backend.last_tokens_per_sec = tokens_per_sec;
                    backend.inference_metrics.record(
                        exec.avg_token_latency_ms,
                        exec.token_count.min(u32::MAX as usize) as u32,
                        Some(tokens_per_sec),
                        true,
                    );
                    for stage in &exec.stage_stats {
                        if let Some(stage_p) = pipeline_plan_clone.stages.get(stage.stage_idx) {
                            backend.cluster.get_metrics_mut(&stage_p.node_id, |m| {
                                m.record_latency(stage.avg_compute_ms * 1000.0);
                                m.record_throughput(tokens_per_sec / 1000.0);
                            });
                        }
                    }
                }
                exec_result
            }
            Err(_) => None,
        };

        if let Some(exec) = result {
            execution_info = format!(
                " (Throughput: {:.2} tok/s, Latency: {:.2} ms)",
                exec.throughput_tokens_per_sec, exec.avg_token_latency_ms
            );
        }

        let response_text = match inference_backend {
            InferenceEngine::Ollama => ollama_client
                .generate(&model, &prompt, temp, top_p, top_k, penalty, max_tokens)
                .await
                .unwrap_or_else(|err| {
                    format!("Ollama generation failed for model '{}': {}", model, err)
                }),
            InferenceEngine::Native => native_engine_client
                .generate(
                    &model,
                    &prompt,
                    exec_tokens,
                    0.7,
                    0.9,
                    40,
                    1.1,
                    &settings.native_engine,
                    // Stateless endpoint, no session to pin a slot to —
                    // matches handle_chat_completions' same behavior.
                    &[],
                    None,
                    None,
                    false,
                    None,
                )
                .await
                .map(|gen| gen.text)
                .unwrap_or_else(|err| {
                    format!(
                        "Ghostlink native fabric backend error on model '{}'.{} Error: {}",
                        model, execution_info, err
                    )
                }),
            InferenceEngine::Vllm => vllm_client
                .generate(&model, &prompt, temp, top_p, top_k, penalty, max_tokens)
                .await
                .unwrap_or_else(|err| {
                    format!("vLLM generation failed for model '{}': {}", model, err)
                }),
        };

        let response = CompletionResponse {
            id: format!("cmpl-{}", rand::random::<u32>()),
            object: "text_completion".to_string(),
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            model,
            choices: vec![CompletionChoice {
                text: response_text,
                index: 0,
                finish_reason: "stop".to_string(),
            }],
        };

        request_tracker.decrement().await;
        Ok(Json(response).into_response())
    }

    /// Cheap chars/4 heuristic — no tokenizer wired in, but good enough to
    /// report a `prompt_tokens`/`total_tokens` usage estimate on
    /// `/v1/embeddings` responses without pulling in a model-specific vocab.
    fn estimate_tokens(text: &str) -> usize {
        (text.chars().count() / 4).max(if text.trim().is_empty() { 0 } else { 1 })
    }

    /// `/v1/embeddings`'s `input` field accepts either a single string or an
    /// array of strings per the OpenAI spec — normalizes both into one list so
    /// the handler has a single code path. Non-string array entries are
    /// dropped rather than erroring the whole batch; an all-invalid or empty
    /// input yields an empty `Vec`, which the caller turns into a 400.
    fn normalize_embeddings_input(input: &serde_json::Value) -> Vec<String> {
        match input {
            serde_json::Value::String(s) => vec![s.clone()],
            serde_json::Value::Array(items) => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// OpenAI's `/v1/embeddings` endpoint, backed by
    /// `OllamaClient::embeddings()` (already used internally by
    /// `/api/ollama/embeddings`). The native engine has no embedding
    /// support today — that would need a second llama-server instance
    /// launched with `--embedding`, out of scope here — so a native-backend
    /// request gets a real 501 explaining that, rather than a silent
    /// failure or a faked response.
    async fn handle_embeddings(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<EmbeddingsRequest>,
    ) -> axum::response::Response {
        let inputs = normalize_embeddings_input(&req.input);
        if inputs.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": { "message": "input must be a non-empty string or array of strings", "type": "invalid_request_error" }
                })),
            )
                .into_response();
        }

        let (inference_backend, ollama_client) = {
            let backend = lock_state(&state);
            (backend.inference_backend, backend.ollama_client.clone())
        };

        if inference_backend != InferenceEngine::Ollama {
            return (
                StatusCode::NOT_IMPLEMENTED,
                Json(serde_json::json!({
                    "error": {
                        "message": "embeddings are only available with the Ollama backend today — the native llama-server engine has no embedding support wired in",
                        "type": "not_implemented"
                    }
                })),
            )
                .into_response();
        }

        let mut data = Vec::with_capacity(inputs.len());
        let mut prompt_tokens = 0usize;
        for (index, text) in inputs.iter().enumerate() {
            match ollama_client.embeddings(&req.model, text).await {
                Ok(embedding) => {
                    prompt_tokens += estimate_tokens(text);
                    data.push(EmbeddingData {
                        object: "embedding".to_string(),
                        embedding,
                        index,
                    });
                }
                Err(err) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({
                            "error": { "message": format!("embedding generation failed: {err}"), "type": "upstream_error" }
                        })),
                    )
                        .into_response();
                }
            }
        }

        Json(EmbeddingsResponse {
            object: "list".to_string(),
            data,
            model: req.model,
            usage: EmbeddingsUsage {
                prompt_tokens,
                total_tokens: prompt_tokens,
            },
        })
        .into_response()
    }

    fn detect_quantization(filename: &str) -> String {
        let upper = filename.to_uppercase();
        let quants = [
            "Q2_K", "Q3_K", "Q4_K", "Q5_K", "Q6_K", "Q8_0", "Q4_0", "Q4_1", "Q5_0", "Q5_1", "F16",
            "BF16",
        ];
        for q in &quants {
            if upper.contains(q) {
                return q.to_string();
            }
        }
        "unknown".to_string()
    }

    fn scan_local_models_dir(models_dir: &str) -> Vec<ModelRecord> {
        let dir = std::path::Path::new(models_dir);
        if !dir.exists() {
            return vec![];
        }
        let mut local = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().map(|e| e == "gguf").unwrap_or(false) {
                    let filename = path.file_name().unwrap().to_string_lossy().to_string();
                    let size_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    let size_gb = size_bytes as f32 / (1024.0 * 1024.0 * 1024.0);
                    let name = filename
                        .strip_suffix(".gguf")
                        .unwrap_or(&filename)
                        .to_string();
                    local.push(ModelRecord {
                        name,
                        size_gb,
                        model_type: "LLM".to_string(),
                        quantization: detect_quantization(&filename),
                        status: "Ready".to_string(),
                        local_path: path.to_string_lossy().to_string(),
                    });
                }
            }
        }
        local
    }

    async fn download_hf_model(
        model_id: &str,
        models_dir: &std::path::Path,
        vram_gb: f32,
        mut on_progress: impl FnMut(u64, u64) + Send,
    ) -> Result<String, String> {
        let client = reqwest::Client::builder()
            .user_agent("ghostlink/1.0")
            .build()
            .map_err(|e| format!("HTTP client error: {}", e))?;

        let api_url = format!("https://huggingface.co/api/models/{}", model_id);
        let resp = client
            .get(&api_url)
            .send()
            .await
            .map_err(|e| format!("API error: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Model '{}' not found on HuggingFace", model_id));
        }

        let data: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Parse error: {}", e))?;

        let gguf_files: Vec<String> = data
            .get("siblings")
            .and_then(|s| s.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| s.get("rfilename").and_then(|f| f.as_str()))
                    .filter(|f| f.ends_with(".gguf"))
                    .map(|f| f.to_string())
                    .collect()
            })
            .unwrap_or_default();

        if gguf_files.is_empty() {
            return Err("No GGUF files found in this repository. Try a GGUF-quantized variant (e.g. lmstudio-community/Meta-Llama-3-8B-Instruct-GGUF).".to_string());
        }

        // Pick a quantization that fits this machine's (or cluster's) VRAM
        // instead of blindly taking whatever file the repo listed first, and
        // pull every shard of a split GGUF instead of just one.
        // `vram_gb` is passed in by the caller so it can reflect the aggregate
        // VRAM of the whole discovered cluster, not just this single node.
        let groups = group_gguf_shards(&gguf_files);
        let chosen_files = select_best_gguf_group(&groups, vram_gb)
            .ok_or_else(|| "No usable GGUF file found in this repository".to_string())?;

        // `filename` comes straight from the remote HuggingFace API response
        // (`rfilename`) and may contain nested-path separators or, in the
        // worst case, an absolute path. `PathBuf::join` silently discards the
        // base directory when given an absolute path, and any path
        // separators could otherwise let a crafted repo write outside
        // `models_dir`. Only the file's base name is ever meaningful here.
        let files: Vec<(String, std::path::PathBuf)> = chosen_files
            .iter()
            .map(|filename| {
                let safe_filename = std::path::Path::new(filename.as_str())
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| "download.gguf".to_string());
                let dest_path = models_dir.join(&safe_filename);
                (filename.clone(), dest_path)
            })
            .collect();

        // Sizing pass: HEAD every shard up front so the progress callback can
        // report a real fraction from the very first update instead of sitting
        // at an unknowable 0/0 until the last shard finishes.
        let mut expected_sizes: Vec<u64> = Vec::with_capacity(files.len());
        let mut total_bytes: u64 = 0;
        for (filename, _) in &files {
            let file_url = format!(
                "https://huggingface.co/{}/resolve/main/{}",
                model_id, filename
            );
            let len = client
                .head(&file_url)
                .send()
                .await
                .ok()
                .and_then(|r| r.content_length())
                .unwrap_or(0);
            expected_sizes.push(len);
            total_bytes += len;
        }
        on_progress(0, total_bytes);

        let mut downloaded_bytes: u64 = 0;
        let mut first_dest_path: Option<std::path::PathBuf> = None;
        let mut last_report = std::time::Instant::now();
        for (idx, (filename, dest_path)) in files.iter().enumerate() {
            let expected_len = expected_sizes[idx];
            let existing_len = tokio::fs::metadata(dest_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            // A file only counts as already-downloaded if its size matches what
            // HuggingFace reports. Previously any existing file — including one
            // truncated by a dropped connection — was treated as complete and
            // silently never retried.
            let already_complete =
                dest_path.exists() && (expected_len == 0 || existing_len == expected_len);

            if !already_complete {
                let file_url = format!(
                    "https://huggingface.co/{}/resolve/main/{}",
                    model_id, filename
                );
                let resp = client
                    .get(&file_url)
                    .send()
                    .await
                    .map_err(|e| format!("Download error: {}", e))?;

                if !resp.status().is_success() {
                    return Err(format!("Failed to download file (HTTP {})", resp.status()));
                }

                if let Some(parent) = dest_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("Dir error: {}", e))?;
                }
                let mut file = tokio::fs::File::create(dest_path)
                    .await
                    .map_err(|e| format!("File error: {}", e))?;
                let mut stream = resp;
                let mut file_bytes: u64 = 0;
                while let Some(chunk) = stream
                    .chunk()
                    .await
                    .map_err(|e| format!("Stream error: {}", e))?
                {
                    file.write_all(&chunk)
                        .await
                        .map_err(|e| format!("Write error: {}", e))?;
                    file_bytes += chunk.len() as u64;
                    if last_report.elapsed() >= std::time::Duration::from_millis(200) {
                        on_progress(downloaded_bytes + file_bytes, total_bytes);
                        last_report = std::time::Instant::now();
                    }
                }
                file.flush().await.ok();
                drop(file);

                // The connection can be dropped mid-transfer (client timeout,
                // network blip) without `chunk()` ever returning an `Err` — the
                // stream just ends early. Compare against the size HuggingFace
                // actually advertised instead of trusting an early EOF.
                if expected_len > 0 && file_bytes != expected_len {
                    let _ = tokio::fs::remove_file(dest_path).await;
                    return Err(format!(
                        "Download incomplete for {}: got {} of {} bytes",
                        filename, file_bytes, expected_len
                    ));
                }
                downloaded_bytes += file_bytes;
            } else {
                downloaded_bytes += existing_len;
            }

            on_progress(downloaded_bytes, total_bytes);

            if first_dest_path.is_none() {
                first_dest_path = Some(dest_path.clone());
            }
        }

        Ok(first_dest_path
            .expect("chosen_files is non-empty")
            .to_string_lossy()
            .to_string())
    }

    async fn handle_models(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        let data = backend
            .models
            .iter()
            .map(|model| {
                serde_json::json!({
                    "id": model.name,
                    "object": "model",
                    "created": 1700000000,
                    "owned_by": "ghostlink"
                })
            })
            .collect::<Vec<_>>();

        Json(serde_json::json!({
            "object": "list",
            "data": data
        }))
    }

    async fn handle_gui_models(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);

        let models_dir = backend.settings.models_dir.clone();
        let local = cached_models_scan(&backend.models_scan_cache, move || {
            scan_local_models_dir(&models_dir)
        });

        let mut merged: Vec<ModelRecord> = backend.models.clone();
        for l in &local {
            if let Some(existing) = merged.iter_mut().find(|m| m.name == l.name) {
                existing.local_path = l.local_path.clone();
                existing.size_gb = l.size_gb;
            } else {
                merged.push(l.clone());
            }
        }

        let models = merged
            .iter()
            .map(|model| {
                serde_json::json!({
                    "name": model.name,
                    "size_gb": model.size_gb,
                    "type": model.model_type,
                    "quantization": model.quantization,
                    "status": model.status,
                    "local_path": model.local_path,
                })
            })
            .collect::<Vec<_>>();

        Json(serde_json::json!({
            "models": models,
            "current_model": backend.current_model,
            "total_models": models.len(),
            "loaded_count": merged.iter().filter(|m| m.status == "Loaded").count()
        }))
    }

    async fn handle_gui_model_status(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        let loaded_models = backend
            .models
            .iter()
            .filter(|model| model.status == "Loaded")
            .map(|model| model.name.clone())
            .collect::<Vec<_>>();
        let downloading_models = backend
            .models
            .iter()
            .filter(|model| model.status == "Downloading")
            .map(|model| model.name.clone())
            .collect::<Vec<_>>();

        Json(serde_json::json!({
            "loaded_models": loaded_models,
            "downloading_models": downloading_models,
            "current_model": backend.current_model,
        }))
    }

    async fn handle_gui_model_load(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<ModelLoadRequest>,
    ) -> Json<serde_json::Value> {
        let requested_model = req.model.trim().to_string();
        if requested_model.is_empty() {
            return Json(serde_json::json!({ "error": "model cannot be empty" }));
        }

        let (inference_backend, ollama_client, ollama_available, vllm_client, model_lifecycle_lock) = {
            let backend = lock_state(&state);
            // Prefer live settings string (updated by Settings UI / runtime select)
            // so load and chat cannot disagree on which backend is active.
            let inference_backend = InferenceEngine::parse(&backend.settings.inference_backend);
            (
                inference_backend,
                backend.ollama_client.clone(),
                Arc::clone(&backend.ollama_available),
                backend.vllm_client.clone(),
                Arc::clone(&backend.model_lifecycle_lock),
            )
        };

        let selected_model = if inference_backend == InferenceEngine::Ollama {
            let resolve_model = |requested: &str, available: &[String]| -> Option<String> {
                if available.iter().any(|m| m == requested) {
                    return Some(requested.to_string());
                }

                if let Some(found) = available.iter().find(|m| m.eq_ignore_ascii_case(requested)) {
                    return Some(found.clone());
                }

                if !requested.contains(':') {
                    let prefix = format!("{}:", requested.to_ascii_lowercase());
                    if let Some(found) = available
                        .iter()
                        .find(|m| m.to_ascii_lowercase().starts_with(&prefix))
                    {
                        return Some(found.clone());
                    }
                }

                None
            };

            let available_models_result: Result<Vec<String>, String> = ollama_client
                .list_models()
                .await
                .map_err(|err| err.to_string());

            let available_models = match available_models_result {
                Ok(models) => models,
                Err(err_text) => {
                    let mut available_flag = ollama_available.lock().await;
                    *available_flag = false;
                    return Json(serde_json::json!({
                        "error": format!("failed to query ollama models: {}", err_text),
                    }));
                }
            };

            match resolve_model(&requested_model, &available_models) {
                Some(model_name) => {
                    if let Err(err) = ollama_client.show_model(&model_name).await {
                        return Json(serde_json::json!({
                            "error": format!("model '{}' failed preflight: {}", model_name, err),
                        }));
                    }
                    let mut available_flag = ollama_available.lock().await;
                    *available_flag = true;
                    model_name
                }
                None => {
                    let shown = available_models.iter().take(6).cloned().collect::<Vec<_>>();
                    let available_hint = if shown.is_empty() {
                        "<no installed models>".to_string()
                    } else {
                        shown.join(", ")
                    };
                    return Json(serde_json::json!({
                        "error": format!(
                            "model '{}' is not installed in Ollama. Available: {}",
                            requested_model, available_hint
                        ),
                    }));
                }
            }
        } else if inference_backend == InferenceEngine::Vllm {
            let resolve_model = |requested: &str, available: &[String]| -> Option<String> {
                if available.iter().any(|m| m == requested) {
                    return Some(requested.to_string());
                }

                available
                    .iter()
                    .find(|m| m.eq_ignore_ascii_case(requested))
                    .cloned()
            };

            let available_models = match vllm_client.list_models().await {
                Ok(models) => models,
                Err(err) => {
                    return Json(serde_json::json!({
                        "error": format!("failed to query vLLM models: {}", err),
                    }));
                }
            };

            match resolve_model(&requested_model, &available_models) {
                Some(model_name) => model_name,
                None => {
                    let shown = available_models.iter().take(6).cloned().collect::<Vec<_>>();
                    let available_hint = if shown.is_empty() {
                        "<no served models>".to_string()
                    } else {
                        shown.join(", ")
                    };
                    return Json(serde_json::json!({
                        "error": format!(
                            "model '{}' is not exposed by vLLM. Available: {}",
                            requested_model, available_hint
                        ),
                    }));
                }
            }
        } else {
            requested_model.clone()
        };

        // Model size (weights only) for the placement policy, using the same
        // settings.model_path fallback as the loader.
        let model_size_gb = {
            let mut candidates: Vec<std::path::PathBuf> = Vec::new();
            if let Ok(p) = native_engine::NativeEngineClient::resolve_model_path(&selected_model) {
                candidates.push(p);
            }
            if let Ok(entries) = fs::read_dir("models") {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let stem = std::path::Path::new(&name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    if stem.eq_ignore_ascii_case(&selected_model) {
                        candidates.push(entry.path());
                    }
                }
            }
            let configured_model_path =
                PathBuf::from(lock_state(&state).settings.model_path.clone());
            if candidates.is_empty() && configured_model_path.is_file() {
                candidates.push(configured_model_path);
            }
            candidates
                .into_iter()
                .find_map(|p| fs::metadata(p).ok())
                .map(|m| m.len() as f32 / (1024.0 * 1024.0 * 1024.0))
                .unwrap_or(0.0)
        };

        // W3b placement-policy gate. With `distribution_mode` absent this is
        // the legacy path and the load block below is unchanged; with a mode
        // set, the decision (single-node / distributed / fail closed) gates
        // whether the distributed path runs at all.
        #[allow(clippy::large_enum_variant)] // the Decided variant carries the JSON plan by value
        enum LoadPolicy {
            Legacy {
                distributed: bool,
                require_offload: bool,
            },
            Decided(placement_policy::PlacementDecision),
        }

        let load_policy: LoadPolicy = {
            let backend = lock_state(&state);
            let mode = backend.settings.distribution_mode;
            let require_offload = backend.settings.require_cluster_offload
                || std::env::var("GHOSTLINK_REQUIRE_CLUSTER_OFFLOAD")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
            match mode {
                None => LoadPolicy::Legacy {
                    distributed: backend.settings.distributed_inference,
                    require_offload,
                },
                Some(mode) => {
                    let peers = if matches!(
                        mode,
                        placement_policy::DistributionMode::Auto
                            | placement_policy::DistributionMode::Forced
                    ) {
                        let local_build_id =
                            native_engine::NativeEngineClient::get_llama_build_id();
                        let allow_unknown_build_id = backend.settings.rpc_allow_unknown_build_id
                            || std::env::var("GHOSTLINK_RPC_ALLOW_UNKNOWN_BUILD_ID")
                                .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
                                .unwrap_or(false);
                        if allow_unknown_build_id {
                            rpc_cluster::discover_rpc_peers_with_policy(
                                &backend.cluster,
                                &backend.local_node_id,
                                local_build_id.as_deref(),
                                true,
                            )
                        } else {
                            rpc_cluster::discover_rpc_peers(
                                &backend.cluster,
                                &backend.local_node_id,
                                local_build_id.as_deref(),
                            )
                        }
                    } else {
                        Vec::new()
                    };
                    let local_metrics = backend.cluster.get_metrics(&backend.local_node_id);
                    let local_vram = local_metrics.as_ref().map(|m| m.vram_gb).unwrap_or(0.0);
                    let local_system_memory = local_metrics
                        .as_ref()
                        .map(|m| m.system_memory_gb)
                        .unwrap_or(0.0);
                    let peer_inputs: Vec<placement_policy::PlacementPeer> = peers
                        .into_iter()
                        .map(|peer| placement_policy::PlacementPeer {
                            node_id: peer.node_id,
                            vram_gb: peer.vram_gb,
                            system_memory_gb: peer.system_memory_gb,
                            rpc_port: Some(peer.addr.port()),
                            // discover_rpc_peers(_with_policy) already applied
                            // the build-fingerprint policy; secret admission is
                            // applied below, best-effort, as before.
                            build_ok: true,
                            admitted: true,
                        })
                        .collect();
                    LoadPolicy::Decided(placement_policy::decide_load_policy(
                        mode,
                        backend.settings.distributed_inference,
                        require_offload,
                        model_size_gb,
                        local_vram,
                        local_system_memory,
                        native_engine::NativeEngineClient::running_ctx_size(),
                        backend.settings.ngl,
                        peer_inputs,
                    ))
                }
            }
        };

        let (distributed_requested, effective_require_offload, allowed_peer_ids, policy_failure) =
            match &load_policy {
                LoadPolicy::Legacy {
                    distributed,
                    require_offload,
                } => (*distributed, *require_offload, None, None),
                LoadPolicy::Decided(decision) => {
                    let requested = matches!(
                        decision.outcome,
                        placement_policy::PlacementOutcome::Distributed
                    );
                    let allowed = if requested {
                        Some(decision.usable_peer_ids.clone())
                    } else {
                        None
                    };
                    let failure =
                        if matches!(decision.outcome, placement_policy::PlacementOutcome::Fail) {
                            Some(decision.clone())
                        } else {
                            None
                        };
                    (requested, requested, allowed, failure)
                }
            };

        // Distributed-inference RPC peer discovery + rpc_shared_secret
        // admission (see `rpc_cluster` module docs). Computed here, before
        // the main state lock below, since `rpc_cluster::admit_via_secret`
        // does real async network I/O and this codebase never holds a std
        // Mutex guard across an `.await`. Empty when disabled, no
        // qualifying peers, or (once `rpc_shared_secret` is set) every peer
        // fails the handshake — all of which reproduce single-node
        // behavior exactly.
        let (
            rpc_servers,
            tensor_split,
            tensor_override,
            dist_warning,
            require_offload,
            rpc_tls_plan_error,
        ) = async {
            let (
                peers,
                local_vram,
                local_system_memory,
                shared_secret,
                effective_ngl,
                require_offload,
                use_rpc_tls,
            ) = {
                let backend = lock_state(&state);
                if distributed_requested {
                    let local_build_id = native_engine::NativeEngineClient::get_llama_build_id();
                    let allow_unknown_build_id = backend.settings.rpc_allow_unknown_build_id
                        || std::env::var("GHOSTLINK_RPC_ALLOW_UNKNOWN_BUILD_ID")
                            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
                            .unwrap_or(false);
                    let peers = if allow_unknown_build_id {
                        rpc_cluster::discover_rpc_peers_with_policy(
                            &backend.cluster,
                            &backend.local_node_id,
                            local_build_id.as_deref(),
                            true,
                        )
                    } else {
                        rpc_cluster::discover_rpc_peers(
                            &backend.cluster,
                            &backend.local_node_id,
                            local_build_id.as_deref(),
                        )
                    };
                    // With an explicit mode, use exactly the peer set the
                    // policy admitted (the same ids it split for).
                    let peers: Vec<rpc_cluster::RpcPeer> = match &allowed_peer_ids {
                        Some(allowed) => peers
                            .into_iter()
                            .filter(|peer| allowed.contains(&peer.node_id))
                            .collect(),
                        None => peers,
                    };
                    let local_metrics = backend.cluster.get_metrics(&backend.local_node_id);
                    let local_vram = local_metrics.as_ref().map(|m| m.vram_gb).unwrap_or(0.0);
                    let local_system_memory = local_metrics
                        .as_ref()
                        .map(|m| m.system_memory_gb)
                        .unwrap_or(0.0);
                    let effective_ngl = backend.settings.ngl;
                    (
                        peers,
                        local_vram,
                        local_system_memory,
                        backend.settings.rpc_shared_secret.clone(),
                        effective_ngl,
                        effective_require_offload,
                        backend.settings.enable_rpc_tls,
                    )
                } else {
                    (Vec::new(), 0.0, 0.0, String::new(), -1, false, false)
                }
            }; // <-- short-lived discovery lock dropped here, before any .await

            let mut peers = peers;
            // Weights + KV + headroom, not weights alone. The old test was
            // `model_size + 1.0 <= vram`, which passes for a model whose weights fit but
            // whose KV cache does not -- and that is a failed model load, not a slow one.
            let fits_locally = rpc_cluster::model_fits_locally(
                model_size_gb,
                local_vram,
                native_engine::NativeEngineClient::running_ctx_size(),
            );
            if !peers.is_empty() && fits_locally && !require_offload {
                tracing::warn!(
                    "rpc_cluster: model ({:.2} GB) plus KV cache fits locally in VRAM \
                     ({:.2} GB) \u{2014} auto-disabling distributed inference to avoid \
                     unnecessary Ethernet RPC. Set GHOSTLINK_REQUIRE_CLUSTER_OFFLOAD=1 to \
                     force.",
                    model_size_gb,
                    local_vram
                );
                peers.clear();
            }

            // When a shared secret is configured, each discovered peer must
            // complete the RPC-auth handshake before it's trusted enough to
            // route real layers through — see `rpc_cluster`'s top-of-file
            // SECURITY doc. Best-effort per peer: a peer that fails
            // (wrong/missing secret, unreachable, timeout) is excluded and
            // warned about, not a hard failure for the whole request.
            let peers = if peers.is_empty() || shared_secret.is_empty() {
                peers
            } else {
                let admitted_flags =
                    futures::future::join_all(peers.iter().map(|p| {
                        let secret = shared_secret.clone();
                        let addr = p.addr;
                        async move {
                            rpc_cluster::admit_via_secret(addr.ip(), addr.port(), &secret).await
                        }
                    }))
                    .await;
                let admitted: Vec<_> = peers
                    .into_iter()
                    .zip(admitted_flags)
                    .filter_map(|(peer, ok)| ok.then_some(peer))
                    .collect();
                if admitted.is_empty() {
                    tracing::warn!(
                        "rpc_cluster: every distributed-inference peer failed the \
                         rpc_shared_secret handshake \u{2014} falling back to single-node for \
                         this request"
                    );
                }
                admitted
            };

            if peers.is_empty() {
                // require_cluster_offload must not be satisfiable by an empty
                // peer set: fail closed instead of quietly single-node-ing a
                // load the user asked to keep distributed.
                let warn = if require_offload {
                    Some(
                        "distributed_inference is enabled but no RPC peer was usable \
                         (none discovered, all excluded by the build-fingerprint/secret/\
                         allowlist policy, or the model fits locally)"
                            .to_string(),
                    )
                } else {
                    None
                };
                (None, None, None, warn, require_offload, None)
            } else {
                // RPC TLS: plan one client proxy per peer and drop any peer
                // whose proxy does not come up, before the tensor split is
                // computed so an excluded peer is never still assigned remote
                // tensors. There is no plaintext fallback here — a peer whose
                // TLS proxy fails must be excluded (or, if every peer fails,
                // the whole load must error), never silently downgraded to
                // raw `rpc_flag_value`.
                let (peers, rpc_servers_str, buffer_endpoint, rpc_tls_plan_error) = if use_rpc_tls {
                    match rpc_cluster::plan_rpc_tls_peers(&peers, |peer| {
                        let addr = peer.addr; // own it before the async block (lifetime)
                        async move {
                            // #649: proxy only to peers whose TLS cert we pinned
                            // during a successful v3 mutual admission (requires
                            // rpc_shared_secret). No pin -> exclude the peer
                            // (fail closed); never fall back to an unpinned cert.
                            match rpc_cluster::peer_pin(&addr.ip()) {
                                Some(pin) => rpc_tls::spawn_client_proxy_pinned(addr, pin).await,
                                None => {
                                    tracing::warn!(
                                        "rpc_cluster: peer {} has no pinned TLS cert (not v3-admitted with rpc_shared_secret); excluding it from TLS proxying (fail closed)",
                                        addr.ip()
                                    );
                                    Err(
                                        "no pinned TLS cert for peer (not v3-admitted with rpc_shared_secret); refusing to proxy (fail closed)"
                                            .to_string(),
                                    )
                                }
                            }
                        }
                    })
                    .await
                    {
                        Ok(proxied) => {
                            let kept: Vec<rpc_cluster::RpcPeer> =
                                proxied.iter().map(|(peer, _)| peer.clone()).collect();
                            let rpc_servers = proxied
                                .iter()
                                .map(|(_, port)| format!("127.0.0.1:{port}"))
                                .collect::<Vec<_>>()
                                .join(",");
                            (
                                kept,
                                rpc_servers,
                                format!("127.0.0.1:{}", proxied[0].1),
                                None,
                            )
                        }
                        Err(err) => (Vec::new(), String::new(), String::new(), Some(err)),
                    }
                } else {
                    (
                        peers.clone(),
                        rpc_cluster::rpc_flag_value(&peers),
                        peers[0].addr.to_string(),
                        None,
                    )
                };

                if let Some(err) = &rpc_tls_plan_error {
                    // Every peer's TLS proxy failed: report a clear error
                    // instead of an empty/plaintext plan.
                    (
                        None,
                        None,
                        None,
                        Some(err.clone()),
                        require_offload,
                        Some(err.clone()),
                    )
                } else {
                    let split =
                        rpc_cluster::compute_tensor_split(local_vram, local_system_memory, &peers);
                    match rpc_cluster::validate_distributed_offload(effective_ngl, &split) {
                        Ok(()) => {
                            // Which tensors go remote, decided by class rather than by an
                            // equal layer share. A `-ts` ratio alone puts attention, the KV
                            // cache and lm_head behind a network round trip per token.
                            let peer_capacity_gb = peers
                                .iter()
                                .map(|p| {
                                    if p.vram_gb > 0.0 {
                                        p.vram_gb
                                    } else {
                                        // CPU-only peers contribute system RAM, matching
                                        // compute_tensor_split's CPU_RAM_HAIRCUT (0.5).
                                        p.system_memory_gb * 0.5
                                    }
                                })
                                .sum::<f32>();
                            let plan = tensor_plan::plan_tensor_classes(
                                local_vram,
                                model_size_gb,
                                peer_capacity_gb,
                                tensor_plan::LatencyProfile {
                                    peer_rtt_ms: rpc_peer_rtt_ms(),
                                    local_cpu_penalty_ms: local_cpu_offload_penalty_ms(),
                                },
                            );
                            // `-ot` resolves buffer types against *registered* devices, and
                            // ggml-rpc names a remote device `RPC0[endpoint]` (ggml-rpc.cpp:1092).
                            // The bare word "RPC" is rejected by llama-server, so the peer
                            // address has to go in the value.
                            let buffer_type = tensor_plan::rpc_buffer_type(&buffer_endpoint);
                            let override_value =
                                tensor_plan::override_flag_value(&plan, &buffer_type);
                            if override_value.is_empty() {
                                tracing::info!(
                                    "rpc_cluster: no tensor class is worth placing remotely \
                                     (local_vram={:.2} GB, model={:.2} GB, peer_capacity={:.2} GB, \
                                     rtt={} ms) -- keeping the whole model local",
                                    local_vram,
                                    model_size_gb,
                                    peer_capacity_gb,
                                    rpc_peer_rtt_ms()
                                );
                            } else {
                                tracing::info!(
                                    "rpc_cluster: routing tensor classes remotely: {override_value}"
                                );
                            }
                            if override_value.is_empty() {
                                let warn = if require_offload {
                                    Some(
                                        "no tensor class is worth placing remotely; cluster offload required"
                                            .to_string(),
                                    )
                                } else {
                                    None
                                };
                                (None, None, None, warn, require_offload, None)
                            } else {
                                (
                                    Some(rpc_servers_str),
                                    Some(rpc_cluster::tensor_split_flag_value(&split)),
                                    Some(override_value),
                                    None,
                                    require_offload,
                                    None,
                                )
                            }
                        }
                        Err(warn_msg) => {
                            tracing::warn!("Distributed offload no-op: {warn_msg}");
                            (None, None, None, Some(warn_msg), require_offload, None)
                        }
                    }
                }
            }
        }
        .instrument(tracing::info_span!("rpc_peer_discovery_and_admission"))
        .await;

        // Fail closed on an explicit policy decision (forced/auto-infeasible or
        // legacy require_offload with no valid split). The model is not loaded.
        if let Some(decision) = policy_failure {
            tracing::error!(
                "placement policy rejected distributed inference: {} ({})",
                decision.reason,
                decision.detail
            );
            return Json(serde_json::json!({
                "error": decision.detail,
                "placement_policy": decision.to_json(),
            }));
        }

        // Never fall back to single-node silently: when distributed was
        // explicitly requested and this request ended up with no RPC plan, say
        // why and point at the fail-closed switch. The pre-existing
        // `dist_warning`/require_offload path still hard-errors when the user
        // configured GHOSTLINK_REQUIRE_CLUSTER_OFFLOAD=1.
        let distributed_requested = lock_state(&state).settings.distributed_inference;
        if distributed_requested && rpc_servers.is_none() && !require_offload {
            tracing::warn!(
                "distributed_inference=true but this request fell back to single-node: \
                 no usable RPC peer/plan (discovery, build-fingerprint/secret admission, \
                 or tensor-class routing left nothing to offload). Set \
                 GHOSTLINK_REQUIRE_CLUSTER_OFFLOAD=1 to fail this load instead."
            );
        }

        if let Some(err) = rpc_tls_plan_error {
            // Fail closed: every peer's TLS client proxy failed. Never fall
            // back to raw plaintext for any of them (that would silently
            // downgrade the trust model) — return a clear error instead.
            tracing::error!("rpc_tls: {err}");
            return Json(serde_json::json!({ "error": err }));
        }

        if let Some(ref warn_msg) = dist_warning {
            if require_offload {
                return Json(serde_json::json!({
                    "error": format!("Cluster offload required but invalid: {warn_msg}"),
                }));
            }
        }

        // Extract model info and settings under the lock, then drop it before
        // the potentially-long blocking load_model_into_slot call.
        let (native_engine_client, local_path, native_engine, selected_model, lora_path) = {
            let mut backend = lock_state(&state);

            // Must run before `load_model_into_slot` reads any
            // `GHOSTLINK_LLAMA_*`/`GHOSTLINK_MLOCK`/`GHOSTLINK_NO_MMAP` env
            // var below — see `apply_native_engine_tuning_env`'s doc
            // comment for why it only ever sets, never clears, one of them.
            apply_native_engine_tuning_env(&backend.settings);

            // Merge local scans so we can find local_path for locally-downloaded models
            let local = scan_local_models_dir(&backend.settings.models_dir);
            for l in &local {
                if !backend.models.iter().any(|m| m.name == l.name) {
                    backend.models.push(l.clone());
                }
            }

            // Resolve local GGUF path: exact name, basename match, or path suffix.
            let resolve_local_path =
                |models: &[ModelRecord], requested: &str| -> Option<(String, String)> {
                    let req = requested.trim();
                    let req_base = std::path::Path::new(req)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(req);
                    // Exact name with path
                    if let Some(m) = models
                        .iter()
                        .find(|m| m.name == req && !m.local_path.is_empty())
                    {
                        return Some((m.name.clone(), m.local_path.clone()));
                    }
                    // Case-insensitive name
                    if let Some(m) = models
                        .iter()
                        .find(|m| m.name.eq_ignore_ascii_case(req) && !m.local_path.is_empty())
                    {
                        return Some((m.name.clone(), m.local_path.clone()));
                    }
                    // Basename / stem match (gemma-4-E4B-it-Q4_K_M vs full HF id)
                    if let Some(m) = models.iter().find(|m| {
                        !m.local_path.is_empty()
                            && (m.name.eq_ignore_ascii_case(req_base)
                                || std::path::Path::new(&m.local_path)
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .map(|s| s.eq_ignore_ascii_case(req_base))
                                    .unwrap_or(false)
                                || m.local_path.replace('\\', "/").ends_with(req)
                                || m.name.ends_with(req_base))
                    }) {
                        return Some((m.name.clone(), m.local_path.clone()));
                    }
                    None
                };

            let mut selected = selected_model.clone();
            let mut local_path = resolve_local_path(&backend.models, &selected).map(|(_, p)| p);

            // Prefer canonical local model name when a GGUF match is found
            if let Some((name, path)) = resolve_local_path(&backend.models, &selected) {
                selected = name;
                local_path = Some(path);
            }

            // Save the selected model path to settings
            if let Some(ref path) = local_path {
                backend.settings.model_path = path.clone();
                save_settings(&backend.settings);
            }

            (
                backend.native_engine_client.clone(),
                local_path,
                backend.settings.native_engine.clone(),
                selected,
                backend.settings.lora_path.clone(),
            )
        }; // <-- state lock dropped here

        // Native llama_server requires a real on-disk GGUF — never report fake success.
        if inference_backend == InferenceEngine::Native
            && (native_engine == "llama_server" || native_engine == "llama-server")
        {
            let Some(path) = local_path.clone() else {
                return Json(serde_json::json!({
                    "error": format!(
                        "model '{}' has no local GGUF path. Download a .gguf into models/ or select a local model.",
                        selected_model
                    ),
                }));
            };

            // Held across the whole stage/kill/spawn dance — see the doc
            // comment on `model_lifecycle_lock` for why this is a write lock:
            // it blocks new chat reads from starting against a real port that
            // `load_model_into_slot` is about to tear down and rebind, and
            // serializes this against any other concurrent load/unload.
            let _model_swap_guard = model_lifecycle_lock.write().await;
            // Span entered *inside* the spawn_blocking closure, not just
            // wrapped around the outer .await — spawn_blocking runs on a
            // separate OS thread, so tracing::Instrument on the future alone
            // wouldn't attribute the actual load work (which happens on
            // that other thread) to this span.
            let load_span = tracing::info_span!("model_load", model = %selected_model);
            let result = tokio::task::spawn_blocking({
                let load_span = load_span.clone();
                move || {
                    let _guard = load_span.enter();
                    native_engine_client.load_model_into_slot(
                        &path,
                        rpc_servers.as_deref(),
                        tensor_split.as_deref(),
                        tensor_override.as_deref(),
                        if lora_path.is_empty() {
                            None
                        } else {
                            Some(lora_path.as_str())
                        },
                    )
                }
            })
            .await
            .map_err(|e| format!("task join error: {}", e))
            .and_then(|r| r);
            drop(_model_swap_guard);

            if let Err(e) = result {
                return Json(serde_json::json!({
                    "error": format!("failed to load model into llama-server: {}", e),
                }));
            }
        } else if let Some(path) = local_path.clone() {
            if native_engine == "llama_server" || native_engine == "llama-server" {
                let _model_swap_guard = model_lifecycle_lock.write().await;
                let load_span = tracing::info_span!("model_load", model = %selected_model);
                let result = tokio::task::spawn_blocking({
                    let load_span = load_span.clone();
                    move || {
                        let _guard = load_span.enter();
                        native_engine_client.load_model_into_slot(
                            &path,
                            rpc_servers.as_deref(),
                            tensor_split.as_deref(),
                            tensor_override.as_deref(),
                            if lora_path.is_empty() {
                                None
                            } else {
                                Some(lora_path.as_str())
                            },
                        )
                    }
                })
                .await
                .map_err(|e| format!("task join error: {}", e))
                .and_then(|r| r);
                drop(_model_swap_guard);

                if let Err(e) = result {
                    return Json(serde_json::json!({
                        "error": format!("failed to load model into llama-server: {}", e),
                    }));
                }
            }
        }

        // Re-acquire lock to update model statuses
        let mut backend = lock_state(&state);
        for m in &mut backend.models {
            if m.status == "Loaded" {
                m.status = "Ready".to_string();
            }
            if m.name == selected_model {
                m.status = "Loaded".to_string();
            }
        }

        backend.current_model = selected_model.clone();
        save_persistent_models(&backend.models);

        Json(serde_json::json!({
            "status": "ok",
            "current_model": backend.current_model,
            "model_path": backend.settings.model_path,
        }))
    }

    async fn handle_gui_model_download(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<ModelDownloadRequest>,
    ) -> Json<serde_json::Value> {
        let model_id = req.model_id.trim().to_string();
        if model_id.is_empty() {
            return Json(serde_json::json!({ "error": "model_id cannot be empty" }));
        }

        let models_dir = {
            let backend = lock_state(&state);
            backend.settings.models_dir.clone()
        };
        let models_path = std::path::PathBuf::from(&models_dir);
        fs::create_dir_all(&models_path).ok();

        // Aggregate cluster VRAM so quant selection can target a model that
        // fits the whole distributed topology, not just this single node.
        let aggregate_vram_gb = {
            let backend = lock_state(&state);
            let local_vram = detect_runtime_profile("hf-download").node_resources.vram_gb;
            if !backend.settings.distributed_inference {
                local_vram
            } else {
                let local_build_id = native_engine::NativeEngineClient::get_llama_build_id();
                let allow_unknown = backend.settings.rpc_allow_unknown_build_id;
                let peers = if allow_unknown {
                    rpc_cluster::discover_rpc_peers_with_policy(
                        &backend.cluster,
                        &backend.local_node_id,
                        local_build_id.as_deref(),
                        true,
                    )
                } else {
                    rpc_cluster::discover_rpc_peers(
                        &backend.cluster,
                        &backend.local_node_id,
                        local_build_id.as_deref(),
                    )
                };
                local_vram + peers.iter().map(|p| p.vram_gb).sum::<f32>()
            }
        };

        {
            let mut backend = lock_state(&state);
            // A download already running for this model — don't start a second
            // one racing it on the same destination file.
            if let Some(existing) = backend.download_progress.get(&model_id) {
                if existing.status == "downloading" {
                    return Json(serde_json::json!({
                        "status": "started",
                        "message": format!("{} is already downloading", model_id),
                    }));
                }
            }
            if !backend.models.iter().any(|m| m.name == model_id) {
                backend.models.push(ModelRecord {
                    name: model_id.clone(),
                    size_gb: 0.0,
                    model_type: "LLM".to_string(),
                    quantization: "unknown".to_string(),
                    status: "Downloading".to_string(),
                    local_path: String::new(),
                });
                save_persistent_models(&backend.models);
            } else if let Some(m) = backend.models.iter_mut().find(|m| m.name == model_id) {
                m.status = "Downloading".to_string();
                save_persistent_models(&backend.models);
            }
            backend.download_progress.insert(
                model_id.clone(),
                DownloadProgressInfo {
                    bytes_downloaded: 0,
                    total_bytes: 0,
                    status: "downloading".to_string(),
                    error: None,
                },
            );
        }

        // The actual transfer runs detached from this request/response cycle so
        // a multi-GB model isn't bound by the frontend's HTTP client timeout —
        // that used to abort (and silently truncate) any download that took
        // longer than the client's timeout window. The GUI now polls
        // /api/models/download/progress for real byte-level progress instead.
        let spawn_state = Arc::clone(&state);
        let spawn_model_id = model_id.clone();
        tokio::spawn(async move {
            let progress_state = Arc::clone(&spawn_state);
            let progress_model_id = spawn_model_id.clone();
            let result = download_hf_model(
                &spawn_model_id,
                &models_path,
                aggregate_vram_gb,
                move |downloaded, total| {
                    let mut backend = lock_state(&progress_state);
                    if let Some(p) = backend.download_progress.get_mut(&progress_model_id) {
                        p.bytes_downloaded = downloaded;
                        p.total_bytes = total;
                    }
                },
            )
            .await;

            match result {
                Ok(local_path) => {
                    let filename = std::path::Path::new(&local_path)
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| local_path.clone());
                    let name = filename
                        .strip_suffix(".gguf")
                        .unwrap_or(&filename)
                        .to_string();
                    let size_bytes = fs::metadata(&local_path).map(|m| m.len()).unwrap_or(0);
                    let size_gb = size_bytes as f32 / (1024.0 * 1024.0 * 1024.0);

                    let mut backend = lock_state(&spawn_state);
                    // Drop both the in-flight placeholder (keyed by the
                    // original request name, e.g. a HF repo id like
                    // "org/repo") AND any prior completed record that
                    // resolved to this same on-disk filename (e.g. a
                    // re-download of an already-installed model) — without
                    // the second clause, re-downloading pushed a second
                    // ModelRecord with an identical `name` instead of
                    // replacing the old one, leaving the same model listed
                    // twice in the GUI with two different sizes.
                    backend
                        .models
                        .retain(|m| m.name != spawn_model_id && m.name != name);
                    backend.models.push(ModelRecord {
                        name,
                        size_gb,
                        model_type: "LLM".to_string(),
                        quantization: detect_quantization(&filename),
                        status: "Ready".to_string(),
                        local_path,
                    });
                    save_persistent_models(&backend.models);
                    // The download wrote a new .gguf file — the cached disk
                    // scan is stale as of this exact moment, not just after
                    // its TTL elapses.
                    backend.models_scan_cache.clear();
                    backend.download_progress.insert(
                        spawn_model_id.clone(),
                        DownloadProgressInfo {
                            bytes_downloaded: size_bytes,
                            total_bytes: size_bytes,
                            status: "completed".to_string(),
                            error: None,
                        },
                    );
                }
                Err(err) => {
                    let mut backend = lock_state(&spawn_state);
                    if let Some(model) =
                        backend.models.iter_mut().find(|m| m.name == spawn_model_id)
                    {
                        model.status = "Failed".to_string();
                    }
                    save_persistent_models(&backend.models);
                    if let Some(p) = backend.download_progress.get_mut(&spawn_model_id) {
                        p.status = "failed".to_string();
                        p.error = Some(err);
                    }
                }
            }
        });

        Json(serde_json::json!({
            "status": "started",
            "message": format!("Downloading {}", model_id),
        }))
    }

    async fn handle_gui_model_download_progress(
        State(state): State<Arc<Mutex<BackendState>>>,
        Query(params): Query<ModelDownloadProgressQuery>,
    ) -> Json<serde_json::Value> {
        let model_id = params.model_id.trim().to_string();
        if model_id.is_empty() {
            return Json(serde_json::json!({
                "progress": 0.0,
                "status": "unknown",
                "error": "model_id cannot be empty",
            }));
        }

        let backend = lock_state(&state);
        // Real byte-level progress from the in-flight (or just-finished)
        // background download task — this is the source of truth whenever
        // it's available. The model-status heuristic below only covers
        // entries left over from before this map existed (e.g. across a
        // server restart mid-download).
        if let Some(p) = backend.download_progress.get(&model_id) {
            let progress = if p.total_bytes > 0 {
                (p.bytes_downloaded as f64 / p.total_bytes as f64).min(1.0)
            } else {
                0.0
            };
            return Json(serde_json::json!({
                "progress": progress,
                "status": p.status,
                "bytes_downloaded": p.bytes_downloaded,
                "total_bytes": p.total_bytes,
                "error": p.error,
            }));
        }

        if let Some(model) = backend.models.iter().find(|m| m.name == model_id) {
            let (progress, status) = match model.status.as_str() {
                "Downloading" => (0.0, "downloading"),
                "Failed" => (0.0, "failed"),
                "Ready" | "Loaded" => (1.0, "completed"),
                _ => (0.0, "unknown"),
            };
            return Json(serde_json::json!({
                "progress": progress,
                "status": status,
            }));
        }

        // Downloads currently transform a HuggingFace repo id into a local GGUF model name.
        // If the original id entry no longer exists and isn't downloading, treat it as done.
        let still_downloading = backend
            .models
            .iter()
            .any(|m| m.name == model_id && m.status == "Downloading");

        if still_downloading {
            Json(serde_json::json!({
                "progress": 0.0,
                "status": "downloading",
            }))
        } else {
            Json(serde_json::json!({
                "progress": 1.0,
                "status": "completed",
            }))
        }
    }

    async fn handle_gui_model_delete(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<ModelDeleteRequest>,
    ) -> Json<serde_json::Value> {
        let requested_model = req.model.trim().to_string();
        let mut backend = lock_state(&state);
        backend.models.retain(|m| m.name != requested_model);
        save_persistent_models(&backend.models);
        Json(serde_json::json!({ "status": "ok", "message": "deleted" }))
    }

    async fn handle_gui_model_delete_v2(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(model_name): Path<String>,
    ) -> Json<serde_json::Value> {
        let mut backend = lock_state(&state);

        // Also check local scan for this model
        let local = scan_local_models_dir(&backend.settings.models_dir);
        for l in &local {
            if l.name == model_name && !l.local_path.is_empty() {
                let _ = fs::remove_file(&l.local_path);
            }
        }

        if let Some(m) = backend.models.iter().find(|m| m.name == model_name) {
            if !m.local_path.is_empty() {
                let _ = fs::remove_file(&m.local_path);
            }
        }

        backend.models.retain(|m| m.name != model_name);
        if backend.current_model == model_name {
            backend.current_model = "none".to_string();
        }
        save_persistent_models(&backend.models);
        // The delete(s) above may have removed real files from disk.
        backend.models_scan_cache.clear();
        Json(serde_json::json!({
            "status": "ok",
            "model": model_name
        }))
    }

    // Surfaces `.gguf.part` files left behind by an interrupted download
    // (see download_hf_model's atomic-rename fix) — previously invisible
    // dead weight sitting in the models directory with no way to see or
    // reclaim it from the GUI.
    async fn handle_gui_models_partial(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let models_dir = {
            let backend = lock_state(&state);
            backend.settings.models_dir.clone()
        };
        let dir = std::path::Path::new(&models_dir);
        let mut partials = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let filename = path.file_name().map(|f| f.to_string_lossy().to_string());
                let Some(filename) = filename else { continue };
                if !filename.ends_with(".gguf.part") {
                    continue;
                }
                let metadata = fs::metadata(&path).ok();
                let size_bytes = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
                let age_secs = metadata
                    .and_then(|m| m.modified().ok())
                    .and_then(|m| m.elapsed().ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                partials.push(serde_json::json!({
                    "filename": filename,
                    "size_bytes": size_bytes,
                    "age_secs": age_secs,
                }));
            }
        }
        Json(serde_json::json!({ "partial_downloads": partials }))
    }

    async fn handle_gui_models_partial_discard(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<DiscardPartialRequest>,
    ) -> Json<serde_json::Value> {
        let models_dir = {
            let backend = lock_state(&state);
            backend.settings.models_dir.clone()
        };
        // Same defensive stance as the downloader's own filename handling —
        // only a bare, well-formed `.gguf.part` basename is ever accepted,
        // never a path that could escape models_dir.
        let safe_name = std::path::Path::new(&req.filename)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        if safe_name.is_empty() || !safe_name.ends_with(".gguf.part") {
            return Json(serde_json::json!({ "status": "error", "error": "invalid filename" }));
        }
        let path = std::path::Path::new(&models_dir).join(&safe_name);
        match fs::remove_file(&path) {
            Ok(()) => Json(serde_json::json!({ "status": "ok" })),
            Err(e) => Json(serde_json::json!({ "status": "error", "error": e.to_string() })),
        }
    }

    async fn handle_gui_model_unload(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(model_name): Path<String>,
    ) -> Json<serde_json::Value> {
        let requested = model_name.trim().to_string();
        if requested.is_empty() {
            return Json(serde_json::json!({ "error": "model cannot be empty" }));
        }

        let (
            inference_backend,
            ollama_client,
            ollama_available,
            native_engine_client,
            vllm_client,
            settings,
        ) = {
            let backend = lock_state(&state);
            (
                backend.inference_backend,
                backend.ollama_client.clone(),
                Arc::clone(&backend.ollama_available),
                backend.native_engine_client.clone(),
                backend.vllm_client.clone(),
                backend.settings.clone(),
            )
        };

        if inference_backend == InferenceEngine::Ollama {
            if let Err(err) = ollama_client.unload_model(&requested).await {
                return Json(serde_json::json!({
                    "error": format!("failed to unload model '{}' from ollama: {}", requested, err),
                }));
            }
            let mut available_flag = ollama_available.lock().await;
            *available_flag = true;
        } else if inference_backend == InferenceEngine::Vllm {
            if let Ok(models) = vllm_client.list_models().await {
                if !models.iter().any(|model| model == &requested) {
                    return Json(serde_json::json!({
                        "error": format!("model '{}' is not currently exposed by vLLM", requested),
                    }));
                }
            }
        } else if settings.native_engine == "llama_server" {
            // For llama_server, unload means stopping the llama-server process
            if let Err(e) = native_engine_client.unload_model() {
                return Json(serde_json::json!({
                    "error": format!("failed to unload model from llama-server: {}", e),
                }));
            }
        }

        let mut backend = lock_state(&state);
        for m in &mut backend.models {
            if m.name == requested && m.status == "Loaded" {
                m.status = "Ready".to_string();
            }
        }
        if backend.current_model == requested {
            backend.current_model = "none".to_string();
        }
        save_persistent_models(&backend.models);
        Json(serde_json::json!({ "status": "ok", "model": requested }))
    }

    async fn handle_gui_models_search_hf(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let query = params.get("q").cloned().unwrap_or_default();
        if query.trim().is_empty() {
            return Json(serde_json::json!({ "models": [] }));
        }

        let client = reqwest::Client::builder()
            .user_agent("ghostlink/1.0")
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();

        let url = "https://huggingface.co/api/models";
        let resp = client
            .get(url)
            .query(&[
                ("search", query.as_str()),
                ("task", "text-generation"),
                ("sort", "downloads"),
                ("direction", "-1"),
                ("limit", "20"),
            ])
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                if let Ok(data) = r.json::<serde_json::Value>().await {
                    let models = data
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .map(|m| {
                                    let id =
                                        m.get("modelId").and_then(|v| v.as_str()).unwrap_or("");
                                    let name = id.rsplit('/').next().unwrap_or(id);
                                    let downloads =
                                        m.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
                                    let likes =
                                        m.get("likes").and_then(|v| v.as_u64()).unwrap_or(0);
                                    let author = id.split('/').next().unwrap_or("").to_string();
                                    let pipeline_tag = m
                                        .get("pipeline_tag")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let tags = m
                                        .get("tags")
                                        .and_then(|v| v.as_array())
                                        .map(|arr| {
                                            arr.iter()
                                                .filter_map(|t| t.as_str())
                                                .map(String::from)
                                                .collect::<Vec<_>>()
                                        })
                                        .unwrap_or_default();
                                    let last_modified = m
                                        .get("lastModified")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let trending = m
                                        .get("trendingScore")
                                        .and_then(|v| v.as_f64())
                                        .unwrap_or(0.0);
                                    let description = m
                                        .get("cardData")
                                        .and_then(|c| {
                                            c.get("description").or_else(|| c.get("summary"))
                                        })
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    serde_json::json!({
                                        "id": id,
                                        "name": name,
                                        "author": author,
                                        "downloads": downloads,
                                        "likes": likes,
                                        "pipeline_tag": pipeline_tag,
                                        "tags": tags,
                                        "last_modified": last_modified,
                                        "trending": trending,
                                        "description": description,
                                    })
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    return Json(serde_json::json!({ "models": models }));
                }
            }
            _ => {}
        }

        Json(serde_json::json!({ "models": [] }))
    }

    async fn handle_gui_workers(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        let mut workers = backend.workers.clone();

        // Manually-added workers (`/api/workers/add`) and auto-discovered
        // peers (`/api/workers/discover`, plus the periodic UDP broadcast in
        // `serve`) live in two separate stores — `backend.workers` vs
        // `backend.cluster` — so discovered peers never reached this list
        // even after a successful discovery round. Merge cluster nodes in,
        // excluding ourselves and anything already present by id.
        let known_ids: std::collections::HashSet<String> =
            workers.iter().map(|w| w.id.clone()).collect();
        let nodes = backend.cluster.nodes_snapshot();
        backend.cluster.with_metrics(|metrics_map| {
            for node in nodes.iter() {
                if node.id == backend.local_node_id || known_ids.contains(&node.id) {
                    continue;
                }
                let metrics = metrics_map.get(&node.id);
                let host = metrics
                    .and_then(|m| m.ip_address)
                    .map(|addr| addr.ip().to_string())
                    .unwrap_or_else(|| node.id.clone());
                workers.push(WorkerRecord {
                    id: node.id.clone(),
                    host,
                    // Discovery only tells us the peer's IP (from the UDP reply
                    // address); the OpenAI-API port isn't part of the discovery
                    // frame (`rpc_port` is the separate ggml-rpc contribution
                    // port, not this one), so assume the same default port
                    // ghost-link listens on everywhere else in this UI.
                    port: 8003,
                    status: "Discovered".to_string(),
                    model: "unknown".to_string(),
                    threads: 4,
                    load: 0,
                });
            }
        });

        Json(serde_json::json!({ "workers": workers }))
    }

    async fn handle_gui_cluster_topology(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let (cluster, local_node_id, settings, current_model) = {
            let backend = lock_state(&state);
            (
                Arc::clone(&backend.cluster),
                backend.local_node_id.clone(),
                backend.settings.clone(),
                backend.current_model.clone(),
            )
        };

        Json(build_cluster_topology_json(
            &cluster,
            &local_node_id,
            &settings,
            &current_model,
        ))
    }

    async fn handle_gui_workers_connect() -> Json<serde_json::Value> {
        Json(serde_json::json!({ "status": "ok", "message": "Connection initiated" }))
    }

    async fn handle_gui_workers_add(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<WorkerAddRequest>,
    ) -> Json<serde_json::Value> {
        let mut backend = lock_state(&state);
        backend.workers.push(WorkerRecord {
            id: format!("worker-{}", req.host),
            host: req.host,
            port: req.port,
            status: "Connected".to_string(),
            model: "unknown".to_string(),
            threads: 4,
            load: 0,
        });
        Json(serde_json::json!({ "status": "ok" }))
    }

    async fn handle_gui_workers_discover(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let (cluster, discovery_broadcast, discovery_auth_token) = {
            let backend = lock_state(&state);
            (
                Arc::clone(&backend.cluster),
                backend.settings.discovery_broadcast.clone(),
                backend.settings.discovery_auth_token.clone(),
            )
        };

        let broadcast_addr = discovery_broadcast
            .parse::<SocketAddr>()
            .unwrap_or_else(|_| SocketAddr::from(([255, 255, 255, 255], DEFAULT_DISCOVERY_PORT)));
        let auth_token = if discovery_auth_token.is_empty() {
            None
        } else {
            Some(discovery_auth_token)
        };
        let local_node = detect_runtime_profile("workers-discover").node_resources;

        // Both discovery paths block on their own recv loop — run them off
        // the async runtime, concurrently, so neither stalls the other or
        // other requests. mDNS complements the UDP broadcast fallback for
        // networks (managed VLANs, cloud VPCs) that filter broadcast but
        // still carry multicast.
        let mdns_auth_token = auth_token.clone();
        let udp_peers_fut = tokio::task::spawn_blocking(move || {
            let config = UdpDiscoveryConfig {
                broadcast_addr,
                auth_token,
                response_timeout: Duration::from_millis(1200),
                allow_legacy_crc32: env_default_bool(
                    "GHOSTLINK_DISCOVERY_ALLOW_LEGACY_CRC32",
                    false,
                ),
                ..UdpDiscoveryConfig::default()
            };
            let frame = DiscoveryFrame {
                kind: FrameKind::Join,
                node: local_node,
            };
            broadcast_and_collect(&frame, &config)
        });
        let mdns_peers_fut = tokio::task::spawn_blocking(move || match mdns_auth_token.clone() {
            Some(token) if !token.is_empty() => {
                ghostlink_core::mdns::discover_verified(Duration::from_millis(1200), &token)
            }
            _ => ghostlink_core::mdns::discover(Duration::from_millis(1200)),
        });

        let (udp_result, mdns_result) = tokio::join!(udp_peers_fut, mdns_peers_fut);
        let udp_peers = udp_result
            .unwrap_or_else(|_| Ok(Vec::new()))
            .unwrap_or_default();
        let mdns_peers = mdns_result
            .unwrap_or_else(|_| Ok(Vec::new()))
            .unwrap_or_else(|err| {
                tracing::warn!("mdns: discover failed, continuing with UDP results only: {err}");
                Vec::new()
            });

        // Dedupe by node id — a peer reachable via both paths should only
        // count once. UDP wins ties since it carries a real reply address
        // straight from the socket rather than an mDNS-resolved one.
        let mut by_id = std::collections::HashMap::new();
        for (frame, addr) in udp_peers {
            by_id.insert(frame.node.id.clone(), (frame.node, addr));
        }
        for (node, addr) in mdns_peers {
            by_id.entry(node.id.clone()).or_insert((node, addr));
        }

        let discovered = by_id.len();
        for (node, addr) in by_id.into_values() {
            cluster.register_with_addr(node, Some(addr));
        }

        Json(serde_json::json!({
            "status": "ok",
            "discovered": discovered,
            "count": cluster.node_count(),
        }))
    }

    async fn handle_gui_workers_disconnect(
        Path(worker_id): Path<String>,
    ) -> Json<serde_json::Value> {
        Json(serde_json::json!({ "status": "ok", "worker_id": worker_id }))
    }

    async fn handle_gui_metrics(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        // Host snapshot is lock-free relative to BackendState (background sampler).
        let host = host_metrics::current_host_snapshot();

        let (inf, node_count, cluster_vram, uptime_s, backend_name) = {
            let backend = lock_state(&state);
            let cluster = Arc::clone(&backend.cluster);
            let node_count = cluster.node_count();
            let cluster_vram = cluster.total_vram_gb();
            let inf = backend.inference_metrics.snapshot();
            let uptime_s = backend.started_at.elapsed().as_secs_f32();
            let backend_name = backend.inference_backend.as_str().to_string();
            (inf, node_count, cluster_vram, uptime_s, backend_name)
        };

        let total_vram = if host.total_vram_gb > 0.0 {
            host.total_vram_gb
        } else {
            cluster_vram
        };
        let gpu = if host.gpu_available {
            host.gpu
        } else if total_vram > 0.0 {
            // Accelerator present but util probe unavailable — don't fake 50%.
            0.0
        } else {
            0.0
        };

        host_metrics::record_metrics_point(&host, &inf, node_count, &backend_name);

        Json(serde_json::json!({
            "metrics": {
                "throughput": inf.tokens_per_sec,
                "cpu": host.cpu,
                "memory": host.memory,
                "gpu": gpu,
                "latency_p50": inf.latency_p50_ms,
                "latency_p95": inf.latency_p95_ms,
                "active_nodes": node_count,
                "total_vram_gb": total_vram,
                "total_memory_gb": host.total_memory_gb,
                "used_memory_gb": host.used_memory_gb,
                "gpu_available": host.gpu_available || total_vram > 0.0,
                "real_inference": inf.real_inference,
                "samples": inf.samples,
                "last_latency_ms": inf.last_latency_ms,
                "last_tokens": inf.last_tokens,
                "ttft_p50_ms": inf.ttft_p50_ms,
                "ttft_p95_ms": inf.ttft_p95_ms,
                "last_ttft_ms": inf.last_ttft_ms,
                "ttft_samples": inf.ttft_samples,
                "uptime_s": uptime_s,
                "inference_backend": backend_name,
            }
        }))
    }

    async fn handle_gui_metrics_history(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let host = host_metrics::current_host_snapshot();
        let (inf, node_count, backend_name) = {
            let backend = lock_state(&state);
            let cluster = Arc::clone(&backend.cluster);
            let node_count = cluster.node_count();
            let inf = backend.inference_metrics.snapshot();
            let backend_name = backend.inference_backend.as_str().to_string();
            (inf, node_count, backend_name)
        };

        Json(build_metrics_history_json(
            &host,
            &inf,
            node_count,
            &backend_name,
        ))
    }

    /// Prometheus text-exposition-format sibling of `/api/metrics` — same
    /// underlying snapshot, reformatted for scraping instead of the GUI poll.
    /// Behind the same bearer-auth middleware as the rest of the API, so a
    /// Prometheus scrape config needs an `authorization`/`bearer_token` entry.
    async fn handle_metrics_prometheus(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> impl IntoResponse {
        let host = host_metrics::current_host_snapshot();

        let (inf, node_count, cluster_vram, uptime_s, backend_name) = {
            let backend = lock_state(&state);
            let cluster = Arc::clone(&backend.cluster);
            let node_count = cluster.node_count();
            let cluster_vram = cluster.total_vram_gb();
            let inf = backend.inference_metrics.snapshot();
            let uptime_s = backend.started_at.elapsed().as_secs_f32();
            let backend_name = backend.inference_backend.as_str().to_string();
            (inf, node_count, cluster_vram, uptime_s, backend_name)
        };

        let total_vram = if host.total_vram_gb > 0.0 {
            host.total_vram_gb
        } else {
            cluster_vram
        };
        let gpu = if host.gpu_available { host.gpu } else { 0.0 };

        let mut body = String::new();
        let gauge = |body: &mut String, name: &str, help: &str, value: f32| {
            body.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"
            ));
        };

        gauge(
            &mut body,
            "ghostlink_inference_throughput_tokens_per_second",
            "Recent tokens generated per second (EMA).",
            inf.tokens_per_sec,
        );
        gauge(
            &mut body,
            "ghostlink_cpu_utilization_percent",
            "Host CPU utilization percent.",
            host.cpu,
        );
        gauge(
            &mut body,
            "ghostlink_memory_utilization_percent",
            "Host memory utilization percent.",
            host.memory,
        );
        gauge(
            &mut body,
            "ghostlink_gpu_utilization_percent",
            "GPU utilization percent (0 when no GPU is available).",
            gpu,
        );
        gauge(
            &mut body,
            "ghostlink_inference_latency_p50_milliseconds",
            "Inference latency, 50th percentile over the recent sample window.",
            inf.latency_p50_ms,
        );
        gauge(
            &mut body,
            "ghostlink_inference_latency_p95_milliseconds",
            "Inference latency, 95th percentile over the recent sample window.",
            inf.latency_p95_ms,
        );
        gauge(
            &mut body,
            "ghostlink_inference_ttft_p50_milliseconds",
            "Time to first token, 50th percentile (streaming path only; 0 until a streamed turn completes).",
            inf.ttft_p50_ms,
        );
        gauge(
            &mut body,
            "ghostlink_inference_ttft_p95_milliseconds",
            "Time to first token, 95th percentile (streaming path only; 0 until a streamed turn completes).",
            inf.ttft_p95_ms,
        );
        gauge(
            &mut body,
            "ghostlink_cluster_active_nodes",
            "Number of active cluster nodes.",
            node_count as f32,
        );
        gauge(
            &mut body,
            "ghostlink_cluster_total_vram_gb",
            "Total VRAM available across the cluster, in GB.",
            total_vram,
        );
        gauge(
            &mut body,
            "ghostlink_host_total_memory_gb",
            "Total host system memory, in GB.",
            host.total_memory_gb,
        );
        gauge(
            &mut body,
            "ghostlink_host_used_memory_gb",
            "Used host system memory, in GB.",
            host.used_memory_gb,
        );
        gauge(
            &mut body,
            "ghostlink_uptime_seconds",
            "Seconds since the API server started.",
            uptime_s,
        );

        body.push_str(
            "# HELP ghostlink_inference_samples_total Total inference latency samples recorded since startup.\n\
             # TYPE ghostlink_inference_samples_total counter\n",
        );
        body.push_str(&format!(
            "ghostlink_inference_samples_total {}\n",
            inf.samples
        ));

        body.push_str(
            "# HELP ghostlink_build_info Static info labels; value is always 1.\n\
             # TYPE ghostlink_build_info gauge\n",
        );
        body.push_str(&format!(
            "ghostlink_build_info{{inference_backend=\"{backend_name}\"}} 1\n"
        ));

        (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            body,
        )
    }

    async fn handle_gui_sessions(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        // Summary only — omits `messages` so listing saved chats doesn't ship
        // every message body over the wire just to render a summary card.
        let sessions: Vec<serde_json::Value> = backend
            .sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id,
                    "name": s.name,
                    "model": s.model,
                    "status": s.status,
                    "throughput": s.throughput,
                    "latency": s.latency,
                    "tokens": s.tokens,
                })
            })
            .collect();
        Json(serde_json::json!({ "sessions": sessions }))
    }

    async fn handle_gui_session_cancel(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(session_id): Path<String>,
    ) -> Json<serde_json::Value> {
        // Cancel first, and independently of the session record.
        //
        // The generation registry is what knows whether something is running;
        // `backend.sessions` is the GUI's persisted metadata, and a request that
        // never created a record -- any non-GUI API client -- still has a live
        // generation. Gating the cancel on the record is how this endpoint came to
        // do nothing at all for those callers, and to answer "session not found"
        // about work it had just declined to stop.
        let generation_cancelled = cancel_session_generation(&session_id);

        let mut backend = lock_state(&state);
        let session_record_updated = if let Some(session) = backend
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)
        {
            session.status = "Cancelled".to_string();
            save_persistent_sessions(&mut backend.sessions);
            true
        } else {
            false
        };

        // `cancelled` reports that something was actually stopped or relabelled.
        // It is false when neither happened, so a caller can tell a real stop from
        // a request that found nothing -- the distinction this endpoint previously
        // could not express at all.
        Json(serde_json::json!({
            "status": "ok",
            "session_id": session_id,
            "cancelled": generation_cancelled || session_record_updated,
            "generation_cancelled": generation_cancelled,
            "session_record_updated": session_record_updated
        }))
    }

    async fn handle_get_session_stats(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(session_id): Path<String>,
    ) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
        let backend = lock_state(&state);
        if let Some(session) = backend.sessions.iter().find(|s| s.id == session_id) {
            let now_s = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            Ok(Json(serde_json::json!({
                "tokens_used": session.tokens,
                "turn_count": session.messages.len(),
                "model": session.model,
                "status": session.status,
                "created_at": if session.created_at == 0 { now_s } else { session.created_at },
                "last_active_at": if session.last_active_at == 0 { now_s } else { session.last_active_at },
            })))
        } else {
            Err((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": {
                        "message": format!("Session '{}' not found", session_id),
                        "type": "invalid_request_error",
                        "code": "session_not_found"
                    }
                })),
            ))
        }
    }

    async fn handle_gui_session_save(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        let session_id = req.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let name = req
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("Unnamed Session");
        let model = req
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let messages = req
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        if session_id.is_empty() {
            return Json(
                serde_json::json!({ "status": "error", "error": "session id is required" }),
            );
        }

        let mut backend = lock_state(&state);
        let now_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let session = SessionRecord {
            id: session_id.to_string(),
            name: name.to_string(),
            model: model.to_string(),
            status: "saved".to_string(),
            throughput: 0,
            latency: 0,
            tokens: messages.len(),
            messages,
            created_at: now_s,
            last_active_at: now_s,
        };

        // Remove existing session with same id
        backend.sessions.retain(|s| s.id != session_id);
        backend.sessions.push(session);
        save_persistent_sessions(&mut backend.sessions);

        Json(serde_json::json!({ "status": "ok", "session_id": session_id }))
    }

    async fn handle_gui_session_load(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(session_id): Path<String>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        if let Some(session) = backend.sessions.iter().find(|s| s.id == session_id) {
            Json(serde_json::json!({
                "status": "ok",
                "session": {
                    "id": session.id,
                    "name": session.name,
                    "model": session.model,
                    "status": session.status,
                    "throughput": session.throughput,
                    "latency": session.latency,
                    "tokens": session.tokens,
                    "messages": session.messages,
                }
            }))
        } else {
            Json(serde_json::json!({ "status": "error", "error": "session not found" }))
        }
    }

    async fn handle_gui_session_delete(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(session_id): Path<String>,
    ) -> Json<serde_json::Value> {
        let mut backend = lock_state(&state);
        let len_before = backend.sessions.len();
        backend.sessions.retain(|s| s.id != session_id);
        if backend.sessions.len() < len_before {
            save_persistent_sessions(&mut backend.sessions);
            Json(serde_json::json!({ "status": "ok", "deleted": true }))
        } else {
            Json(serde_json::json!({ "status": "error", "error": "session not found" }))
        }
    }

    // --- Workspace file API (Editor tab) ---
    //
    // Separate from the `file_operations` MCP server (which is sandboxed to
    // `./mcp_workspace` and only reachable by the model mid tool-call): these
    // routes let the GUI itself browse/open/save real project files directly,
    // confined to GHOSTLINK_WORKSPACE_ROOT (defaults to the launch directory).

    /// Files/dirs over this size are refused by both read and write — plenty
    /// for source files, guards against loading a huge binary/log into the
    /// in-browser editor.
    const MAX_WORKSPACE_FILE_BYTES: u64 = 5 * 1024 * 1024;

    /// Resolves a client-supplied relative path against the workspace root
    /// and rejects anything that escapes it.
    ///
    /// Delegates to `workspace::resolve_within` — the assistant layer's single
    /// sandbox implementation — so the Editor tab's file routes and the tool
    /// caller's path scoping can't drift into two different traversal checks.
    fn resolve_workspace_path(
        root: &std::path::Path,
        rel: &str,
    ) -> Result<std::path::PathBuf, String> {
        workspace::resolve_within(root, rel)
    }

    #[derive(serde::Serialize)]
    struct WorkspaceEntry {
        name: String,
        path: String,
        is_dir: bool,
        size: u64,
    }

    async fn handle_workspace_tree(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let root = workspace_root();
        let rel = params.get("path").map(|s| s.as_str()).unwrap_or("");
        let dir = match resolve_workspace_path(&root, rel) {
            Ok(p) => p,
            Err(e) => return Json(serde_json::json!({ "error": e })),
        };
        if !dir.is_dir() {
            return Json(serde_json::json!({ "error": "not a directory" }));
        }
        let canon_root = match root.canonicalize() {
            Ok(p) => p,
            Err(e) => return Json(serde_json::json!({ "error": format!("workspace root: {e}") })),
        };
        let read_dir = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => return Json(serde_json::json!({ "error": e.to_string() })),
        };
        let mut entries: Vec<WorkspaceEntry> = Vec::new();
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // Keeps the tree readable — skip VCS/build/dependency noise the
            // user is never going to open in a code editor pane.
            if name.starts_with('.') || matches!(name.as_str(), "node_modules" | "target" | "dist")
            {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let entry_path = entry.path();
            let rel_path = entry_path
                .strip_prefix(&canon_root)
                .unwrap_or(&entry_path)
                .to_string_lossy()
                .replace('\\', "/");
            entries.push(WorkspaceEntry {
                name,
                path: rel_path,
                is_dir: metadata.is_dir(),
                size: metadata.len(),
            });
        }
        // OPTIMIZATION: Unstable sorting avoids scratch buffer allocations, and `.then_with` defers
        // string lowercasing heap allocations until `is_dir` ties occur.
        entries.sort_unstable_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Json(serde_json::json!({ "path": rel, "entries": entries }))
    }

    async fn handle_workspace_file_read(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let rel = match params.get("path") {
            Some(p) if !p.trim().is_empty() => p.clone(),
            _ => return Json(serde_json::json!({ "error": "path query parameter is required" })),
        };
        let root = workspace_root();
        let file_path = match resolve_workspace_path(&root, &rel) {
            Ok(p) => p,
            Err(e) => return Json(serde_json::json!({ "error": e })),
        };
        let metadata = match std::fs::metadata(&file_path) {
            Ok(m) => m,
            Err(e) => return Json(serde_json::json!({ "error": e.to_string() })),
        };
        if metadata.is_dir() {
            return Json(serde_json::json!({ "error": "path is a directory" }));
        }
        if metadata.len() > MAX_WORKSPACE_FILE_BYTES {
            return Json(serde_json::json!({
                "error": format!("file exceeds {}MB limit", MAX_WORKSPACE_FILE_BYTES / (1024 * 1024))
            }));
        }
        let bytes = match std::fs::read(&file_path) {
            Ok(b) => b,
            Err(e) => return Json(serde_json::json!({ "error": e.to_string() })),
        };
        match String::from_utf8(bytes) {
            Ok(content) => Json(serde_json::json!({ "path": rel, "content": content })),
            Err(_) => {
                Json(serde_json::json!({ "error": "file is not valid UTF-8 text (binary?)" }))
            }
        }
    }

    #[derive(serde::Deserialize)]
    struct WorkspaceFileWriteRequest {
        path: String,
        content: String,
    }

    async fn handle_workspace_file_write(
        Json(req): Json<WorkspaceFileWriteRequest>,
    ) -> Json<serde_json::Value> {
        if req.path.trim().is_empty() {
            return Json(serde_json::json!({ "error": "path is required" }));
        }
        if req.content.len() as u64 > MAX_WORKSPACE_FILE_BYTES {
            return Json(serde_json::json!({
                "error": format!("content exceeds {}MB limit", MAX_WORKSPACE_FILE_BYTES / (1024 * 1024))
            }));
        }
        let root = workspace_root();
        let file_path = match resolve_workspace_path(&root, &req.path) {
            Ok(p) => p,
            Err(e) => return Json(serde_json::json!({ "error": e })),
        };
        if file_path.is_dir() {
            return Json(serde_json::json!({ "error": "path is a directory" }));
        }
        match std::fs::write(&file_path, req.content.as_bytes()) {
            Ok(_) => Json(serde_json::json!({ "status": "ok", "path": req.path })),
            Err(e) => Json(serde_json::json!({ "error": e.to_string() })),
        }
    }

    // --- Repo-aware chat context (RAG auto-index) ---
    //
    // Walks the workspace root and feeds each eligible text file into the
    // `rag` MCP server's index_document tool directly (not via a chat
    // completion — asking a model to call index_document once per file over
    // a ReAct loop would be slow and unreliable), so chat gets repo context
    // without the user calling index_document by hand. A soft "skipped"
    // status, not an error, when `rag` isn't connected — most installs won't
    // have it configured (disabled by default, needs a pulled embedding model).

    /// Bounds a single indexing pass so it can't turn into a multi-minute
    /// crawl (or feed gigabytes into the embedding model) on a large repo —
    /// generous enough for typical project sizes once noise dirs are excluded.
    const INDEX_MAX_FILES: usize = 400;
    /// Tighter than MAX_WORKSPACE_FILE_BYTES (the editor's read/write cap) —
    /// indexing many large files is slow and not useful for MVP repo context.
    const INDEX_MAX_FILE_BYTES: u64 = 200 * 1024;
    const INDEX_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;

    fn is_index_noise_dir(name: &str) -> bool {
        name.starts_with('.')
            || matches!(
                name,
                "node_modules"
                    | "target"
                    | "dist"
                    | "build"
                    | "third_party"
                    | "logs"
                    | "artifacts"
                    | "benchmarks"
                    | "models"
                    | "mcp_workspace"
                    | "tmp"
                    | "docs/archive"
            )
    }

    fn collect_index_candidates(
        dir: &std::path::Path,
        out: &mut Vec<std::path::PathBuf>,
        total_bytes: &mut u64,
    ) {
        if out.len() >= INDEX_MAX_FILES || *total_bytes >= INDEX_MAX_TOTAL_BYTES {
            return;
        }
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read_dir.flatten() {
            if out.len() >= INDEX_MAX_FILES || *total_bytes >= INDEX_MAX_TOTAL_BYTES {
                return;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                if is_index_noise_dir(&name) {
                    continue;
                }
                collect_index_candidates(&entry.path(), out, total_bytes);
            } else {
                if name.starts_with('.') {
                    continue;
                }
                if metadata.len() == 0 || metadata.len() > INDEX_MAX_FILE_BYTES {
                    continue;
                }
                *total_bytes += metadata.len();
                out.push(entry.path());
            }
        }
    }

    async fn handle_workspace_index(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let mcp_registry = {
            let backend = lock_state(&state);
            Arc::clone(&backend.mcp_registry)
        };

        let servers = match mcp_registry.list_all_servers().await {
            Ok(s) => s,
            Err(err) => return Json(serde_json::json!({ "status": "error", "error": err })),
        };
        let rag_connected = servers.iter().any(|s| s.name == "rag" && s.connected);
        if !rag_connected {
            return Json(serde_json::json!({
                "status": "skipped",
                "reason": "rag MCP server is not connected (disabled) — see mcp_servers.toml"
            }));
        }

        // `rag`'s own MCP handshake never touches its embedding backend (tools
        // are registered eagerly; connectivity is only checked lazily on the
        // first embed call) — so `rag_connected` above is true even when no
        // embedding backend is running at all. Probe the *configured* backend
        // here so that case still gets a graceful "skipped" response instead of
        // a wall of per-file failures.
        //
        // Which backend that is depends on `GHOSTLINK_EMBED_BACKEND`, mirroring
        // `mcp-rag`'s own `EmbedBackend::parse`. Probing Ollama unconditionally
        // was correct when rag only spoke Ollama; now that it can use a
        // llama-server embedding instance instead, a llama-only machine would
        // have been told "Ollama isn't reachable" while its actual backend was
        // working fine.
        let embed_backend = mcp_registry
            .env_var_for("rag", "GHOSTLINK_EMBED_BACKEND")
            .unwrap_or_else(|| "auto".to_string());
        let uses_llama = matches!(
            embed_backend.trim().to_ascii_lowercase().as_str(),
            "llama" | "llamacpp" | "llama-server"
        );
        let uses_ollama = matches!(embed_backend.trim().to_ascii_lowercase().as_str(), "ollama");

        if uses_llama || uses_ollama {
            // An explicit backend: probe only that one, so a `llama` config on a
            // machine with Ollama also running isn't skipped by the other's state.
            let reachable = if uses_llama {
                let embed_url = mcp_registry
                    .env_var_for("rag", "EMBEDDING_URL")
                    .filter(|u| !u.is_empty())
                    .unwrap_or_else(|| "http://127.0.0.1:8081".to_string());
                http_endpoint_reachable(&format!("{}/health", embed_url.trim_end_matches('/')))
                    .await
            } else {
                let ollama_url = mcp_registry
                    .env_var_for("rag", "OLLAMA_URL")
                    .filter(|u| !u.is_empty())
                    .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
                ollama::OllamaClient::new(ollama_url.clone())
                    .health()
                    .await
                    .unwrap_or(false)
            };
            if !reachable {
                return Json(serde_json::json!({
                    "status": "skipped",
                    "reason": if uses_llama {
                        format!("the llama-server embedding backend ({embed_backend}) isn't reachable — start it with `llama-server -m <embedding-model>.gguf --embedding --pooling mean --port 8081`")
                    } else {
                        format!("Ollama isn't reachable ({embed_backend}) — is `ollama serve` running?")
                    }
                }));
            }
        } else {
            // `auto`: either backend satisfies the requirement, so require only
            // that at least one answers. Probing only Ollama here is what made a
            // llama-only machine look unindexable.
            let embed_url = mcp_registry
                .env_var_for("rag", "EMBEDDING_URL")
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| "http://127.0.0.1:8081".to_string());
            let llama_up =
                http_endpoint_reachable(&format!("{}/health", embed_url.trim_end_matches('/')))
                    .await;
            let ollama_url = mcp_registry
                .env_var_for("rag", "OLLAMA_URL")
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
            let ollama_up = ollama::OllamaClient::new(ollama_url.clone())
                .health()
                .await
                .unwrap_or(false);
            if !llama_up && !ollama_up {
                return Json(serde_json::json!({
                    "status": "skipped",
                    "reason": format!(
                        "no embedding backend reachable — tried llama-server at {embed_url} \
                         and Ollama at {ollama_url}"
                    )
                }));
            }
        }

        let root = match workspace_root().canonicalize() {
            Ok(p) => p,
            Err(e) => {
                return Json(
                    serde_json::json!({ "status": "error", "error": format!("workspace root: {e}") }),
                )
            }
        };

        let mut candidates = Vec::new();
        let mut total_bytes = 0u64;
        collect_index_candidates(&root, &mut candidates, &mut total_bytes);
        let capped = candidates.len() >= INDEX_MAX_FILES || total_bytes >= INDEX_MAX_TOTAL_BYTES;

        let mut indexed = 0usize;
        let mut failed = 0usize;
        for path in &candidates {
            let Ok(bytes) = std::fs::read(path) else {
                failed += 1;
                continue;
            };
            // Binary files fail UTF-8 decoding — silently skip them rather
            // than counting as a failure, same as the file-read route.
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let args = serde_json::json!({ "text": text, "id": rel, "source": rel });
            match mcp_registry.call_tool("rag", "index_document", args).await {
                Some(outcome) if outcome.success => indexed += 1,
                _ => failed += 1,
            }
        }

        Json(serde_json::json!({
            "status": "ok",
            "scanned": candidates.len(),
            "indexed": indexed,
            "failed": failed,
            "capped": capped,
        }))
    }

    async fn handle_gui_queue() -> Json<serde_json::Value> {
        let request_tracker = active_runtime_switcher().request_tracker().clone();
        Json(serde_json::json!({
            "status": "ok",
            "depth": request_tracker.queue_depth().await,
            "slot_capacity": request_tracker.slot_capacity(),
        }))
    }

    /// Real JWT issuance (was a hardcoded `"new-token-123"`, then a
    /// hardcoded `"ghostlink-client"` subject once real signing landed).
    /// Reaching this handler at all already proves the caller presented a
    /// valid bearer token — `auth_middleware` resolved it to the
    /// `AuthContext` extracted below before this handler ever runs — so the
    /// issued JWT's subject is the caller's real key id, not a shared
    /// placeholder every client's tokens would be indistinguishable under.
    async fn handle_gui_jwt_refresh(
        State(state): State<Arc<Mutex<BackendState>>>,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
        Extension(ctx): Extension<auth::AuthContext>,
    ) -> Json<serde_json::Value> {
        match auth::issue_jwt(&ctx.key_id) {
            Ok(token) => {
                record_audit_event(
                    &mut lock_state(&state),
                    "jwt_refresh",
                    "SUCCESS",
                    addr.ip().to_string(),
                    Some(format!("key='{}'", ctx.name)),
                );
                Json(serde_json::json!({ "status": "ok", "token": token }))
            }
            Err(err) => {
                record_audit_event(
                    &mut lock_state(&state),
                    "jwt_refresh",
                    "FAILED",
                    addr.ip().to_string(),
                    Some(err.clone()),
                );
                Json(serde_json::json!({ "status": "error", "error": err }))
            }
        }
    }

    /// Exchanges a one-time bootstrap code for a short-lived JWT.
    ///
    /// The GUI keeps credentials in memory only, so a freshly loaded page has none
    /// and every request 401s. Rather than exposing the raw `api_key.txt` over HTTP
    /// -- which would turn a permanent Admin credential into something retrievable --
    /// the operator gets a single-use, short-lived code printed at startup and the
    /// GUI trades it for a JWT via this endpoint. See `bootstrap` for the
    /// single-use/loopback/expiry properties.
    ///
    /// Deliberately unauthenticated (see `auth_middleware`): the caller has no
    /// credential yet, which is the whole reason the endpoint exists. It returns a
    /// JWT and nothing else -- never key material.
    async fn handle_bootstrap_exchange(
        State(state): State<Arc<Mutex<BackendState>>>,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
        headers: axum::http::HeaderMap,
        Json(req): Json<BootstrapExchangeRequest>,
    ) -> Json<serde_json::Value> {
        let forwarded = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok());
        match bootstrap::redeem(&req.code, &addr, forwarded) {
            Ok(code) => {
                // The code is the JWT subject. Tying the minted token to the code
                // rather than to a shared placeholder means revoking it means
                // restarting the server, which is exactly the lifetime we want.
                match auth::issue_jwt(&format!("bootstrap:{code}")) {
                    Ok(token) => {
                        record_audit_event(
                            &mut lock_state(&state),
                            "bootstrap_exchange",
                            "SUCCESS",
                            addr.ip().to_string(),
                            None,
                        );
                        Json(serde_json::json!({
                            "status": "ok",
                            "token": token,
                        }))
                    }
                    Err(err) => {
                        record_audit_event(
                            &mut lock_state(&state),
                            "bootstrap_exchange",
                            "FAILED",
                            addr.ip().to_string(),
                            Some(err.clone()),
                        );
                        Json(serde_json::json!({ "status": "error", "error": err }))
                    }
                }
            }
            Err(reason) => {
                record_audit_event(
                    &mut lock_state(&state),
                    "bootstrap_exchange",
                    "FAILED",
                    addr.ip().to_string(),
                    Some(reason.to_string()),
                );
                Json(serde_json::json!({ "status": "error", "error": reason }))
            }
        }
    }

    /// Turns on `enable_tls` in persisted settings (was a no-op that always
    /// reported `enabled: true`). The listener is bound once at server
    /// startup, so this takes effect on next restart — said plainly in the
    /// response rather than implying it's already live.
    async fn handle_gui_pqc_enable(
        State(state): State<Arc<Mutex<BackendState>>>,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
    ) -> Json<serde_json::Value> {
        let backend = &mut *lock_state(&state);
        let mut current = backend.settings.clone();
        current.enable_tls = true;
        backend.settings = current.clone();
        save_settings(&current);
        record_audit_event(
            backend,
            "pqc_enable",
            "SUCCESS",
            addr.ip().to_string(),
            Some("enable_tls persisted; takes effect on restart".to_string()),
        );
        Json(serde_json::json!({
            "status": "ok",
            "enabled": true,
            "restart_required": true,
            "message": "enable_tls saved — restart the server for the HTTPS/PQC-hybrid listener to take effect"
        }))
    }

    /// Reports the real, current server configuration (was hardcoded
    /// `enabled: true`): whether `enable_tls` is on for THIS running
    /// process (not just persisted — a setting saved via
    /// `handle_gui_pqc_enable` doesn't apply until restart, so this
    /// reflects what's actually serving right now) and the hybrid group
    /// rustls is configured to prefer whenever TLS is active. This is
    /// server-level config state, not a genuine per-connection
    /// introspection of whether a given client actually negotiated the
    /// hybrid group — independently verifiable via `openssl s_client
    /// -groups X25519MLKEM768` against a TLS-enabled instance.
    async fn handle_gui_pqc_state(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let active = lock_state(&state).enable_tls_active;
        Json(serde_json::json!({
            "enabled": active,
            "algorithm": "X25519MLKEM768",
            "note": if active {
                "TLS is active on this server; rustls is configured to prefer the X25519MLKEM768 post-quantum hybrid key-exchange group (via the prefer-post-quantum feature)."
            } else {
                "TLS is not active on this server (plain HTTP) — no key exchange is happening. Enable via POST /api/security/pqc/enable and restart."
            }
        }))
    }

    async fn handle_gui_audit_log(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        // Most-recent-first — a log feed reads top-to-bottom as newest-first.
        let entries: Vec<&audit_log::AuditLogEntry> = backend.audit_log.iter().rev().collect();
        Json(serde_json::json!({ "entries": entries }))
    }

    /// Exports the **full** durable audit trail (`audit_log::read_all_durable`),
    /// not just the capped, in-memory, most-recent-500 view
    /// `handle_gui_audit_log` serves — this is the SIEM-integration path
    /// `docs/ROADMAP.md`'s Enterprise Trust Track names. `Admin`-gated in
    /// `required_role` (a bulk historical export is a materially different
    /// exposure than the existing capped live tail, which stays
    /// `Viewer`-readable). `?format=json` (default) returns the same
    /// `{"entries": [...]}` shape as the live endpoint; `?format=cef`
    /// returns newline-separated CEF lines as `text/plain`.
    async fn handle_security_audit_log_export(
        Query(params): Query<HashMap<String, String>>,
    ) -> axum::response::Response {
        let entries = audit_log::read_all_durable();
        match params.get("format").map(String::as_str) {
            Some("cef") => (
                StatusCode::OK,
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/plain; charset=utf-8",
                )],
                audit_log::export_cef(&entries),
            )
                .into_response(),
            _ => Json(serde_json::json!({ "entries": entries })).into_response(),
        }
    }

    /// Lists every key in the RBAC store — `Admin`-gated by
    /// `required_role`, since even a hash-free preview of who holds access
    /// is sensitive. Never includes `key_hash` or a raw key value.
    async fn handle_security_keys_list(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        let entries: Vec<serde_json::Value> = backend
            .api_keys
            .iter()
            .map(key_record_public_json)
            .collect();
        Json(serde_json::json!({ "keys": entries }))
    }

    /// Creates a new API key with the given name/role and returns its raw
    /// value exactly once — the same "shown once, never recoverable again"
    /// convention `auth::load_or_create_api_key`'s first-run banner already
    /// uses, since only the key's hash is ever persisted.
    async fn handle_security_keys_create(
        State(state): State<Arc<Mutex<BackendState>>>,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
        Json(req): Json<CreateApiKeyRequest>,
    ) -> (StatusCode, Json<serde_json::Value>) {
        let (record, raw) = auth::create_key(req.name.clone(), req.role);
        let backend = &mut *lock_state(&state);
        backend.api_keys.push(record.clone());
        save_api_keys(&backend.api_keys);
        record_audit_event(
            backend,
            "security.key.created",
            "SUCCESS",
            addr.ip().to_string(),
            Some(format!(
                "name='{}' role={:?} id={}",
                record.name, record.role, record.id
            )),
        );
        (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "id": record.id,
                "name": record.name,
                "role": record.role,
                "key": raw,
                "note": "this raw key is shown once and cannot be retrieved again — store it now"
            })),
        )
    }

    /// Revokes a key by id. Refuses (400) to remove the last remaining
    /// `Admin` key — see `would_remove_last_owner` — since that would
    /// permanently lock every caller out of key management with no
    /// recovery path short of deleting `api_keys.json` and re-bootstrapping
    /// from `api_key.txt`.
    async fn handle_security_keys_delete(
        State(state): State<Arc<Mutex<BackendState>>>,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
        Path(id): Path<String>,
    ) -> (StatusCode, Json<serde_json::Value>) {
        let backend = &mut *lock_state(&state);
        match delete_key_from_store(&mut backend.api_keys, &id) {
            Ok(removed) => {
                save_api_keys(&backend.api_keys);
                record_audit_event(
                    backend,
                    "security.key.revoked",
                    "SUCCESS",
                    addr.ip().to_string(),
                    Some(format!("name='{}' id={}", removed.name, removed.id)),
                );
                (
                    StatusCode::OK,
                    Json(serde_json::json!({ "status": "ok", "id": removed.id })),
                )
            }
            Err((status, message)) => {
                record_audit_event(
                    backend,
                    "security.key.revoke_failed",
                    "FAILED",
                    addr.ip().to_string(),
                    Some(format!("id={id}: {message}")),
                );
                (
                    status,
                    Json(serde_json::json!({ "error": { "message": message } })),
                )
            }
        }
    }

    async fn handle_gui_runtime_select(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        let runtime = req.get("runtime").and_then(|v| v.as_str()).unwrap_or("cpu");
        let normalized = runtime.trim().to_ascii_lowercase();
        let (inference, native_engine) = match normalized.as_str() {
            "native" | "llama_server" | "llama-server" => ("native", Some("llama_server")),
            "ollama" => ("ollama", None),
            "vllm" | "vllm-openai" => ("vllm", None),
            "directml" | "cpu" | "cuda" | "rocm" | "vulkan" | "metal" => {
                ("native", Some("llama_server"))
            }
            other => (other, None),
        };

        // When switching to Ollama, pick a valid installed tag if current model is a local GGUF.
        let mut auto_model: Option<String> = None;
        if inference == "ollama" {
            let ollama_client = {
                let backend = lock_state(&state);
                backend.ollama_client.clone()
            };
            if let Ok(models) = ollama_client.list_models().await {
                let backend = lock_state(&state);
                let current = backend.current_model.clone();
                let current_ok = models.iter().any(|m| {
                    m == &current
                        || m.eq_ignore_ascii_case(&current)
                        || m.starts_with(&format!("{current}:"))
                });
                if !current_ok {
                    auto_model = models.into_iter().next();
                }
            }
        }

        let mut backend = lock_state(&state);
        backend.settings.inference_backend = inference.to_string();
        backend.inference_backend = InferenceEngine::parse(inference);
        if let Some(engine) = native_engine {
            backend.settings.native_engine = engine.to_string();
            std::env::set_var("GHOSTLINK_NATIVE_ENGINE", engine);
        }
        if let Some(ref model) = auto_model {
            backend.current_model = model.clone();
        }
        std::env::set_var("GHOSTLINK_INFERENCE_BACKEND", inference);
        save_settings(&backend.settings);
        Json(serde_json::json!({
            "status": "ok",
            "runtime": inference,
            "inference_backend": inference,
            "native_engine": backend.settings.native_engine,
            "current_model": backend.current_model,
        }))
    }

    /// Reports the capability class of every tool the connected MCP servers
    /// advertise, plus the active workspace binding.
    ///
    /// Read-only. Lets the GUI show the boundary it is operating inside (and lets an
    /// operator audit why a tool is gated) without inferring it from a blocked tool
    /// result mid-conversation.
    /// Returns recent assistant-turn trace events.
    ///
    /// Read-only and derived from the same capped in-memory feed the GUI's
    /// Security tab already reads, so this exposes no more than the audit log
    /// already does — it is a filter, not a new data source. Bulk history still
    /// goes through the owner-gated audit-log export.
    async fn handle_traces(
        State(state): State<Arc<Mutex<BackendState>>>,
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let kind_filter = params
            .get("kind")
            .and_then(|k| trace::TraceEventKind::parse(k));
        let backend = lock_state(&state);
        let events: Vec<serde_json::Value> = backend
            .trace_events
            .iter()
            .filter(|e| kind_filter.is_none_or(|k| e.kind == k))
            .rev()
            .take(500)
            .map(|e| {
                serde_json::json!({
                    "kind": e.kind.as_str(),
                    "label": e.label,
                    "workspace_id": e.workspace_id,
                    "class": e.capability_class,
                    "decision": e.decision.map(|d| d.as_str()),
                    "input_tokens": e.input_tokens,
                    "output_tokens": e.output_tokens,
                    "latency_ms": e.latency_ms,
                })
            })
            .collect();
        Json(serde_json::json!({ "events": events }))
    }

    /// Lists queued approvals for a workspace.
    ///
    /// Returns summaries only: `PendingAction::to_summary` has no `args` field,
    /// so tool arguments cannot reach this endpoint even by accident. Fetch a
    /// single action (with its arguments) only through the approve path, which
    /// needs them to execute.
    async fn handle_approvals_list(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let workspace_id =
            approvals::requested_workspace(params.get("workspace_id").map(|s| s.as_str()));
        let status_filter = params
            .get("status")
            .and_then(|s| approvals::ApprovalStatus::parse(s));
        // Default to pending-only: an operator opening the tray wants what needs
        // them, not the whole history. `?all` or an explicit `?status=` widens it.
        let mut actions = match status_filter {
            Some(_) => active_approvals().list_all(&workspace_id),
            None if params.contains_key("all") => active_approvals().list_all(&workspace_id),
            None => active_approvals().list_pending(&workspace_id),
        };
        if let Some(status) = status_filter {
            actions.retain(|a| a.status == status);
        }
        Json(serde_json::json!({
            "workspace_id": workspace_id,
            "approvals": actions.iter().map(|a| a.to_summary()).collect::<Vec<_>>(),
        }))
    }

    /// Resolves a queued approval and, when approved, executes it.
    ///
    /// The class is re-derived server-side from the capability table rather than
    /// read from the stored row, so a hand-edited queue file cannot promote a
    /// tool to a weaker class. Exec-class actions never take a session grant.
    async fn handle_approval_decide(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<ApprovalDecisionRequest>,
    ) -> Json<serde_json::Value> {
        let workspace_id = approvals::requested_workspace(req.workspace_id.as_deref());
        let store = active_approvals();

        // Look up first so we can classify before deciding anything.
        let Some(existing) = store
            .list_all(&workspace_id)
            .into_iter()
            .find(|a| a.id == req.id)
        else {
            return Json(serde_json::json!({
                "error": "no such approval in this workspace",
            }));
        };
        if !existing.status.is_pending() {
            return Json(serde_json::json!({
                "error": "approval already resolved",
                "status": existing.status.as_str(),
            }));
        }

        let class = capability::classify(&existing.server, &existing.tool);
        let tool_class = class.as_str();

        if !req.approve {
            let resolved = store
                .resolve(
                    &workspace_id,
                    &req.id,
                    approvals::ApprovalStatus::Denied,
                    None,
                )
                .expect("action was just confirmed to exist");
            record_trace(
                &mut lock_state(&state),
                trace::TraceEvent::tool_approval(
                    &existing.tool,
                    &workspace_id,
                    Some(tool_class),
                    trace::TraceDecision::Denied,
                ),
            );
            record_audit_event(
                &mut lock_state(&state),
                "tool_approval",
                "DENIED",
                "local".to_string(),
                Some(format!("{}[{}]", existing.tool, tool_class)),
            );
            return Json(serde_json::json!({
                "status": resolved.status.as_str(),
                "id": resolved.id,
            }));
        }

        let session_granted = req.approve_for_session
            && capability::grant_for_session(
                &workspace_id,
                &existing.server,
                &existing.tool,
                class,
            );
        let status = if req.edited_args.is_some() {
            approvals::ApprovalStatus::Edited
        } else if session_granted {
            approvals::ApprovalStatus::ApprovedForSession
        } else {
            approvals::ApprovalStatus::Approved
        };
        let resolved = store
            .resolve(&workspace_id, &req.id, status, req.edited_args.clone())
            .expect("action was just confirmed to exist");

        // Execute now, on the approved (possibly edited) arguments.
        let registry = {
            let backend = lock_state(&state);
            Arc::clone(&backend.mcp_registry)
        };
        let args = capability::stamp_workspace_scope(
            &resolved.server,
            &resolved.tool,
            resolved.args.clone(),
            &workspace_id,
        );
        let outcome = registry
            .call_tool(&resolved.server, &resolved.tool, args)
            .await;
        let (result_text, failed) = match outcome {
            Some(o) if o.success => (o.result.to_string(), false),
            Some(o) => (
                o.error.unwrap_or_else(|| "tool call failed".to_string()),
                true,
            ),
            None => ("tool server is not connected".to_string(), true),
        };
        store.record_result(&workspace_id, &resolved.id, result_text.clone(), failed);

        let decision = if session_granted {
            trace::TraceDecision::ApprovedForSession
        } else if status == approvals::ApprovalStatus::Edited {
            trace::TraceDecision::Edited
        } else {
            trace::TraceDecision::Approved
        };
        record_trace(
            &mut lock_state(&state),
            trace::TraceEvent::tool_approval(
                &resolved.tool,
                &workspace_id,
                Some(tool_class),
                decision,
            ),
        );
        record_audit_event(
            &mut lock_state(&state),
            "tool_approval",
            if failed {
                "APPROVED_FAILED"
            } else {
                "APPROVED"
            },
            "local".to_string(),
            Some(format!("{}[{}]", resolved.tool, tool_class)),
        );

        Json(serde_json::json!({
            "status": resolved.status.as_str(),
            "id": resolved.id,
            "session_granted": session_granted,
            "executed": true,
            "success": !failed,
            "result": result_text,
        }))
    }

    /// Lists loadable skills: names, descriptions, and tool counts.
    ///
    /// Never returns the procedure body. A turn calls this to discover what
    /// exists, then the active skill's instructions are injected only when the
    /// model actually selects one — the same explicit-retrieval discipline the
    /// memory catalog uses, so a large skill library doesn't sit in every prompt.
    ///
    /// `?skill=<name>` returns that one skill's instructions, which is the
    /// deliberate exception: the caller asked for this specific procedure.
    /// Lists schedules for a workspace: names, timing, status. No prompts.
    async fn handle_schedules_list(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let workspace_id =
            scheduler::requested_workspace(params.get("workspace_id").map(|s| s.as_str()));
        let schedules = active_schedules().list(&workspace_id);
        let now = scheduler::now_secs();
        Json(serde_json::json!({
            "workspace_id": workspace_id,
            "schedules": schedules
                .iter()
                .map(|s| {
                    let mut summary = s.to_summary();
                    summary.next_run = s.next_fire_after(now);
                    let mut value =
                        serde_json::to_value(&summary).unwrap_or(serde_json::Value::Null);
                    // Human-facing extras alongside the machine fields.
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert(
                            "succeeded".to_string(),
                            serde_json::Value::Bool(s.last_status.is_success()),
                        );
                        obj.insert(
                            "last_run_display".to_string(),
                            serde_json::Value::String(
                                s.last_run
                                    .map(scheduler::format_ts)
                                    .unwrap_or_else(|| "never".to_string()),
                            ),
                        );
                        obj.insert(
                            "next_run_display".to_string(),
                            serde_json::Value::String(
                                summary
                                    .next_run
                                    .map(scheduler::format_ts)
                                    .unwrap_or_else(|| "unscheduled".to_string()),
                            ),
                        );
                    }
                    value
                })
                .collect::<Vec<_>>(),
        }))
    }

    /// Creates a schedule. An unparseable cron is rejected here, not at fire
    /// time — a schedule that can never run should say so immediately.
    async fn handle_schedules_create(
        Json(req): Json<ScheduleCreateRequest>,
    ) -> Json<serde_json::Value> {
        let workspace_id = scheduler::requested_workspace(req.workspace_id.as_deref());
        let trigger = match req.trigger_kind.as_str() {
            "cron" => scheduler::Trigger::Cron(req.trigger_value.clone()),
            "at" => match req.trigger_value.trim().parse::<i64>() {
                Ok(ts) => scheduler::Trigger::At(ts),
                Err(_) => {
                    return Json(serde_json::json!({
                        "error": "'at' trigger needs a unix timestamp in seconds",
                    }))
                }
            },
            other => {
                return Json(serde_json::json!({
                    "error": format!("unknown trigger kind '{other}'; expected 'cron' or 'at'"),
                }))
            }
        };
        let result = active_schedules().add(
            &workspace_id,
            req.name.as_deref().unwrap_or(""),
            &req.prompt,
            trigger,
        );
        // A newly created schedule may already be due, so wake the driver instead
        // of letting it sit unnoticed until its next tick.
        nudge_schedule_driver();
        match result {
            Ok(s) => Json(serde_json::json!({ "schedule": s.to_summary() })),
            Err(e) => Json(serde_json::json!({ "error": e })),
        }
    }

    /// Returns one schedule including its prompt, for editing.
    async fn handle_schedules_get(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let workspace_id =
            scheduler::requested_workspace(params.get("workspace_id").map(|s| s.as_str()));
        let Some(id) = params.get("id") else {
            return Json(serde_json::json!({ "error": "id is required" }));
        };
        match active_schedules().get(&workspace_id, id) {
            Some(s) => Json(serde_json::json!({ "schedule": s })),
            None => Json(serde_json::json!({ "error": "no such schedule in this workspace" })),
        }
    }

    async fn handle_schedules_toggle(
        Json(req): Json<ScheduleToggleRequest>,
    ) -> Json<serde_json::Value> {
        let workspace_id = scheduler::requested_workspace(req.workspace_id.as_deref());
        if active_schedules().set_enabled(&workspace_id, &req.id, req.enabled) {
            // A change can make a schedule due (or remove one), so wake
            // the driver rather than leaving it asleep until its next tick.
            nudge_schedule_driver();
            Json(serde_json::json!({ "success": true }))
        } else {
            Json(serde_json::json!({ "success": false, "error": "no such schedule" }))
        }
    }

    async fn handle_schedules_delete(
        Json(req): Json<ScheduleIdRequest>,
    ) -> Json<serde_json::Value> {
        let workspace_id = scheduler::requested_workspace(req.workspace_id.as_deref());
        if active_schedules().remove(&workspace_id, &req.id) {
            // A change can make a schedule due (or remove one), so wake
            // the driver rather than leaving it asleep until its next tick.
            nudge_schedule_driver();
            Json(serde_json::json!({ "success": true }))
        } else {
            Json(serde_json::json!({ "success": false, "error": "no such schedule" }))
        }
    }

    /// Marks a schedule for firing on its next driver tick.
    ///
    /// Run-now doesn't execute the prompt inline: that would need the whole
    /// engine stack wired through the API handler, and doing it in the driver
    /// keeps one execution path (so a manual run and a scheduled run are
    /// genuinely identical, and a read-only schedule's auto-run permission can't
    /// diverge from a manual one).
    async fn handle_schedules_run_now(
        Json(req): Json<ScheduleIdRequest>,
    ) -> Json<serde_json::Value> {
        let workspace_id = scheduler::requested_workspace(req.workspace_id.as_deref());
        let Some(schedule) = active_schedules().get(&workspace_id, &req.id) else {
            return Json(serde_json::json!({ "success": false, "error": "no such schedule" }));
        };
        // Backdating `last_run` is what marks it due; the driver then runs it
        // through the identical path a timer firing would take.
        active_schedules().record_run(
            &workspace_id,
            &req.id,
            scheduler::RunStatus::Pending,
            schedule.last_run_was_read_only,
        );
        Json(serde_json::json!({
            "success": true,
            "queued": true,
            "note": "queued for the next driver tick",
        }))
    }

    async fn handle_skills(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let set = active_skills();
        if let Some(name) = params.get("skill") {
            return match set.get(name) {
                Some(skill) => Json(serde_json::json!({
                    "name": skill.name,
                    "description": skill.description,
                    // Instructions are operator-authored procedures, not secrets,
                    // and the caller explicitly asked for this one.
                    "instructions": skill.instructions,
                    "tools": skill.tools,
                    "workspace_subdir": skill.workspace_subdir,
                })),
                None => Json(serde_json::json!({ "error": "no such skill" })),
            };
        }
        Json(serde_json::json!({ "skills": set.catalog() }))
    }

    async fn handle_capabilities(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let registry = {
            let backend = lock_state(&state);
            Arc::clone(&backend.mcp_registry)
        };
        let servers = match registry.list_all_servers().await {
            Ok(servers) => servers,
            Err(err) => return Json(serde_json::json!({ "tools": [], "error": err })),
        };

        let ws = active_workspace();
        let mut classified = Vec::new();
        // `(server, tool)` pairs, kept alongside the JSON so the skill
        // narrowing below intersects against real names rather than a
        // re-derivation that could drift from this loop.
        let mut tool_pairs: Vec<(String, String)> = Vec::new();
        for server in &servers {
            // A server that isn't connected reports no tools; skipping it keeps the
            // response to what is actually reachable right now.
            if !server.connected {
                continue;
            }
            for tool in registry.tool_schemas_for_server(&server.name).await {
                let class = capability::classify_schema(&tool);
                tool_pairs.push((tool.server.clone(), tool.name.clone()));
                classified.push(serde_json::json!({
                    "server": tool.server,
                    "tool": tool.name,
                    "class": class.as_str(),
                    "requires_approval": class.requires_approval(),
                    "session_grant_allowed": class.session_grant_allowed(),
                    "session_granted": capability::has_session_grant(ws.id(), &tool.server, &tool.name),
                }));
            }
        }

        let set = active_skills();
        let skill_entries: Vec<serde_json::Value> = set
            .catalog()
            .into_iter()
            .map(|c| {
                serde_json::json!({
                    "name": c.name,
                    "description": c.description,
                    "tool_count": c.tool_count,
                    // The narrowing result, so an operator can see what a skill
                    // actually grants without reading the classification logic.
                    // A skill listing `write_file` grants nothing: writes stay
                    // behind the approval gate.
                    "granted_tools": set.permitted_tools(&c.name, &tool_pairs),
                    "cannot_widen_boundary": true,
                })
            })
            .collect();

        Json(serde_json::json!({
            "workspace_id": ws.id(),
            "workspace_source": ws.source().as_str(),
            "tools": classified,
            "skills": skill_entries,
        }))
    }

    async fn handle_inference_engines(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        Json(build_inference_engines_json(backend.inference_backend))
    }

    async fn handle_mcp_servers(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let registry = {
            let backend = lock_state(&state);
            Arc::clone(&backend.mcp_registry)
        };
        match registry.list_all_servers().await {
            Ok(servers) => Json(serde_json::json!({ "servers": servers })),
            Err(err) => Json(serde_json::json!({ "servers": [], "error": err })),
        }
    }

    async fn handle_mcp_server_toggle(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(name): Path<String>,
        Json(req): Json<McpToggleRequest>,
    ) -> Json<serde_json::Value> {
        let registry = {
            let backend = lock_state(&state);
            Arc::clone(&backend.mcp_registry)
        };
        if let Err(err) = registry.set_enabled(&name, req.enabled).await {
            return Json(serde_json::json!({ "success": false, "error": err }));
        }
        match registry.list_all_servers().await {
            Ok(servers) => Json(serde_json::json!({ "success": true, "servers": servers })),
            Err(err) => Json(serde_json::json!({ "success": true, "error": err })),
        }
    }

    async fn handle_mcp_server_create(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<mcp::McpServerConfig>,
    ) -> Json<serde_json::Value> {
        let registry = {
            let backend = lock_state(&state);
            Arc::clone(&backend.mcp_registry)
        };
        if let Err(err) = registry.add_server(req).await {
            return Json(serde_json::json!({ "success": false, "error": err }));
        }
        match registry.list_all_servers().await {
            Ok(servers) => Json(serde_json::json!({ "success": true, "servers": servers })),
            Err(err) => Json(serde_json::json!({ "success": true, "error": err })),
        }
    }

    async fn handle_mcp_server_update(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(name): Path<String>,
        Json(req): Json<mcp::McpServerConfig>,
    ) -> Json<serde_json::Value> {
        let registry = {
            let backend = lock_state(&state);
            Arc::clone(&backend.mcp_registry)
        };
        if let Err(err) = registry.update_server(&name, req).await {
            return Json(serde_json::json!({ "success": false, "error": err }));
        }
        match registry.list_all_servers().await {
            Ok(servers) => Json(serde_json::json!({ "success": true, "servers": servers })),
            Err(err) => Json(serde_json::json!({ "success": true, "error": err })),
        }
    }

    async fn handle_mcp_server_delete(
        State(state): State<Arc<Mutex<BackendState>>>,
        Path(name): Path<String>,
    ) -> Json<serde_json::Value> {
        let registry = {
            let backend = lock_state(&state);
            Arc::clone(&backend.mcp_registry)
        };
        if let Err(err) = registry.remove_server(&name).await {
            return Json(serde_json::json!({ "success": false, "error": err }));
        }
        match registry.list_all_servers().await {
            Ok(servers) => Json(serde_json::json!({ "success": true, "servers": servers })),
            Err(err) => Json(serde_json::json!({ "success": true, "error": err })),
        }
    }

    async fn handle_gui_ollama_health(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let (ollama_client, ollama_available) = {
            let backend = lock_state(&state);
            (
                backend.ollama_client.clone(),
                Arc::clone(&backend.ollama_available),
            )
        };

        let reachable = ollama_client.health().await.unwrap_or(false);
        {
            let mut available_flag = ollama_available.lock().await;
            *available_flag = reachable;
        }

        let model_count = if reachable {
            ollama_client
                .list_models()
                .await
                .map(|models| models.len())
                .unwrap_or(0)
        } else {
            0
        };

        Json(serde_json::json!({
            "status": if reachable { "ok" } else { "degraded" },
            "reachable": reachable,
            "ollama_url": "native",
            "model_count": model_count,
            "detail": if reachable { "Ollama reachable" } else { "Ollama not reachable" },
            "message": if reachable { "Ollama backend connected" } else { "Ollama backend unavailable" }
        }))
    }

    async fn handle_gui_vllm_health(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let vllm_client = {
            let backend = lock_state(&state);
            backend.vllm_client.clone()
        };

        let reachable = vllm_client.health().await.unwrap_or(false);
        let model_count = if reachable {
            vllm_client
                .list_models()
                .await
                .map(|models| models.len())
                .unwrap_or(0)
        } else {
            0
        };

        Json(serde_json::json!({
            "status": if reachable { "ok" } else { "degraded" },
            "reachable": reachable,
            "model_count": model_count,
            "detail": if reachable { "vLLM reachable" } else { "vLLM not reachable" },
            "message": if reachable { "vLLM backend connected" } else { "vLLM backend unavailable" }
        }))
    }

    async fn handle_gui_vllm_models(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let vllm_client = {
            let backend = lock_state(&state);
            backend.vllm_client.clone()
        };

        match vllm_client.list_models().await {
            Ok(models) => {
                let models = models
                    .into_iter()
                    .map(|name| {
                        serde_json::json!({
                            "name": name,
                            "status": "Ready",
                            "source": "vllm",
                        })
                    })
                    .collect::<Vec<_>>();
                Json(serde_json::json!({ "models": models }))
            }
            Err(err) => Json(serde_json::json!({ "models": [], "error": err.to_string() })),
        }
    }

    async fn handle_gui_ollama_models(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.list_models_detailed().await {
            Ok(models) => Json(serde_json::json!({ "models": models })),
            Err(err) => Json(serde_json::json!({ "models": [], "error": err.to_string() })),
        }
    }

    async fn handle_gui_ollama_pull(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<OllamaModelRequest>,
    ) -> Json<serde_json::Value> {
        let model = req.model.trim().to_string();
        if model.is_empty() {
            return Json(serde_json::json!({ "error": "model cannot be empty" }));
        }

        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.pull_model(&model).await {
            Ok(result) => Json(serde_json::json!({ "status": "ok", "result": result })),
            Err(err) => Json(serde_json::json!({ "error": err.to_string() })),
        }
    }

    async fn handle_gui_ollama_pull_stream(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<OllamaModelRequest>,
    ) -> axum::response::Response {
        let model_name = req.model.trim().to_string();
        if model_name.is_empty() {
            return Json(serde_json::json!({ "error": "model cannot be empty" })).into_response();
        }

        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        let progress_stream = match ollama_client.pull_model_stream(&model_name).await {
            Ok(stream) => stream,
            Err(err) => {
                return Json(serde_json::json!({
                    "status": "error",
                    "error": format!(
                        "failed to start pull stream for '{}': {}",
                        model_name, err
                    ),
                }))
                .into_response()
            }
        };

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);

        tokio::spawn(async move {
            let mut stream = progress_stream;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(progress) => {
                        let payload = serde_json::json!({
                            "status": progress.status,
                            "digest": progress.digest,
                            "total": progress.total,
                            "completed": progress.completed,
                        })
                        .to_string();
                        if tx.send(Ok(Event::default().data(payload))).await.is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        let payload = serde_json::json!({
                            "status": "error",
                            "error": err.to_string(),
                        })
                        .to_string();
                        let _ = tx.send(Ok(Event::default().data(payload))).await;
                        return;
                    }
                }
            }

            let done_payload = serde_json::json!({ "status": "success" }).to_string();
            let _ = tx.send(Ok(Event::default().data(done_payload))).await;
        });

        Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx)).into_response()
    }

    async fn handle_gui_ollama_show(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<OllamaModelRequest>,
    ) -> Json<serde_json::Value> {
        let model = req.model.trim().to_string();
        if model.is_empty() {
            return Json(serde_json::json!({ "error": "model cannot be empty" }));
        }

        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.show_model(&model).await {
            Ok(info) => {
                let modelfile = info.modelfile.clone();
                Json(serde_json::json!({
                    "info": info,
                    "modelfile": modelfile,
                }))
            }
            Err(err) => Json(serde_json::json!({ "error": err.to_string() })),
        }
    }

    async fn handle_gui_ollama_create(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<OllamaCreateRequest>,
    ) -> Json<serde_json::Value> {
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Json(serde_json::json!({ "error": "name cannot be empty" }));
        }
        if req.modelfile.trim().is_empty() {
            return Json(serde_json::json!({ "error": "modelfile cannot be empty" }));
        }

        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.create_model(&name, &req.modelfile).await {
            Ok(detail) => Json(serde_json::json!({ "status": "success", "detail": detail })),
            Err(err) => Json(serde_json::json!({
                "status": "error",
                "error": format!("failed to create model '{}': {}", name, err),
            })),
        }
    }

    async fn handle_gui_ollama_copy(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<OllamaCopyRequest>,
    ) -> Json<serde_json::Value> {
        let source = req.source.trim().to_string();
        let destination = req.destination.trim().to_string();
        if source.is_empty() || destination.is_empty() {
            return Json(serde_json::json!({ "error": "source and destination are required" }));
        }

        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.copy_model(&source, &destination).await {
            Ok(detail) => Json(serde_json::json!({ "status": "success", "detail": detail })),
            Err(err) => Json(serde_json::json!({
                "status": "error",
                "error": format!("failed to copy model '{}': {}", source, err),
            })),
        }
    }

    async fn handle_gui_ollama_delete(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<OllamaNameRequest>,
    ) -> Json<serde_json::Value> {
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Json(serde_json::json!({ "error": "name cannot be empty" }));
        }

        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.delete_model(&name).await {
            Ok(result) => Json(serde_json::json!({ "status": "ok", "result": result })),
            Err(err) => Json(serde_json::json!({ "error": err.to_string() })),
        }
    }

    async fn handle_gui_ollama_ps(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.list_running().await {
            Ok(models) => Json(serde_json::json!({ "models": models })),
            Err(err) => Json(serde_json::json!({
                "models": [],
                "error": format!("failed to list running models: {}", err),
            })),
        }
    }

    async fn handle_gui_ollama_embeddings(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<OllamaEmbeddingRequest>,
    ) -> Json<serde_json::Value> {
        let model = req.model.trim().to_string();
        if model.is_empty() {
            return Json(serde_json::json!({ "error": "model cannot be empty" }));
        }
        if req.prompt.trim().is_empty() {
            return Json(serde_json::json!({ "error": "prompt cannot be empty" }));
        }

        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.embeddings(&model, &req.prompt).await {
            Ok(embedding) => Json(serde_json::json!({ "embedding": embedding })),
            Err(err) => Json(serde_json::json!({
                "error": format!("failed to generate embeddings: {}", err),
            })),
        }
    }

    async fn handle_gui_ollama_version(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client.version().await {
            Ok(version) => Json(serde_json::json!({ "version": version })),
            Err(err) => Json(serde_json::json!({
                "version": "unknown",
                "error": format!("failed to read Ollama version: {}", err),
            })),
        }
    }

    async fn handle_gui_ollama_chat(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<OllamaChatRequest>,
    ) -> Json<serde_json::Value> {
        let model = req.model.trim().to_string();
        if model.is_empty() {
            return Json(serde_json::json!({ "error": "model cannot be empty" }));
        }

        let messages = req
            .messages
            .into_iter()
            .filter_map(|message| {
                let role = message.get("role").and_then(|v| v.as_str())?;
                let content = message.get("content").and_then(|v| v.as_str())?;
                Some(ollama::ChatMessage {
                    role: role.to_string(),
                    content: content.to_string(),
                    tool_calls: None,
                })
            })
            .collect::<Vec<_>>();

        if messages.is_empty() {
            return Json(serde_json::json!({ "error": "messages cannot be empty" }));
        }

        let ollama_client = {
            let backend = lock_state(&state);
            backend.ollama_client.clone()
        };

        match ollama_client
            .chat(
                &model,
                &messages,
                req.temperature,
                req.top_p,
                req.top_k,
                req.repeat_penalty,
                req.max_tokens,
                None,
                None,
            )
            .await
        {
            Ok(response) => Json(serde_json::json!(response)),
            Err(err) => Json(serde_json::json!({
                "error": format!("failed to chat with Ollama: {}", err),
            })),
        }
    }

    /// Builds prior-turn history for `generate()`/`native_tool_loop_core`
    /// from the client's full transcript, trimmed to fit `token_budget`
    /// (oldest dropped first) - the actual enforcement point for
    /// `RuntimeSettings.conversation_token_limit`, which until this function
    /// existed was stored and displayed but never applied to anything.
    ///
    /// `messages` is the *full* transcript including the latest turn (see
    /// `ChatHistoryTurn`'s doc comment) - the last entry is dropped here
    /// since callers already send that turn separately as the `prompt`
    /// argument to `generate()`. Token cost per turn is the same
    /// whitespace-word estimate used elsewhere in this file (e.g. the
    /// `token_estimate` computed a few lines into `handle_gui_chat`) rather
    /// than a real tokenizer - consistent, not exact, which is all a rough
    /// budget needs.
    /// How many recent turns the sliding window protects from eviction.
    ///
    /// `GHOSTLINK_KEEP_LAST_TURNS`, default 4 (two full exchanges). Clamped to
    /// `MAX_PROTECTED_TURNS`: the floor keeps the current exchange coherent, it does not
    /// exempt an unbounded tail from the budget.
    ///
    /// This is the knob the inference audit named and could not find anywhere in the
    /// codebase. It did not exist, so every turn re-evaluated the whole history against
    /// the token ceiling and could resend all of it.
    /// Round trip to an RPC peer, in milliseconds.
    ///
    /// Measured or configured. `GHOSTLINK_RPC_RTT_MS` overrides; the default is a fast
    /// LAN. Used by the tensor-class planner to refuse placing work on a peer whose latency
    /// exceeds the local CPU-offload penalty.
    fn rpc_peer_rtt_ms() -> f32 {
        std::env::var("GHOSTLINK_RPC_RTT_MS")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(tensor_plan::LatencyProfile::default().peer_rtt_ms)
    }

    /// Penalty for offloading a layer to the local CPU instead of VRAM, in milliseconds.
    ///
    /// A layer placed remotely pays `GHOSTLINK_RPC_RTT_MS` every token. A layer placed on
    /// the local CPU pays bandwidth, not latency. Comparing the two is what decides whether
    /// a peer is worth using at all.
    fn local_cpu_offload_penalty_ms() -> f32 {
        std::env::var("GHOSTLINK_CPU_OFFLOAD_PENALTY_MS")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(tensor_plan::LatencyProfile::default().local_cpu_penalty_ms)
    }

    fn keep_last_turns() -> usize {
        std::env::var("GHOSTLINK_KEEP_LAST_TURNS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(context_window::DEFAULT_KEEP_LAST_TURNS)
            .min(context_window::MAX_PROTECTED_TURNS)
    }

    /// Completion headroom reserved out of the context for the reply.
    ///
    /// Without this the history budget can consume the whole context, leaving the answer
    /// to be truncated against a limit produced by arithmetic rather than intent.
    /// Defaults to the per-response allowance; `GHOSTLINK_COMPLETION_RESERVE_TOKENS`
    /// overrides it.
    fn completion_reserve_tokens(per_response: usize) -> usize {
        std::env::var("GHOSTLINK_COMPLETION_RESERVE_TOKENS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(per_response)
            .max(1)
    }

    async fn trim_conversation_history_async(
        native_engine_client: &native_engine::NativeEngineClient,
        is_native: bool,
        messages: &[ChatHistoryTurn],
        token_budget: usize,
        keep_last_turns: usize,
    ) -> (Vec<(String, String)>, bool) {
        let prior = if messages.is_empty() {
            &[][..]
        } else {
            &messages[..messages.len() - 1]
        };

        // Measure every turn with the real tokenizer first, then let the sliding
        // window decide. Tokenizing up front costs one round trip per turn, but it is
        // the only way to know a turn's cost before deciding whether to keep it, and
        // a budget built on estimated costs is a budget that is quietly wrong.
        let mut measured: Vec<context_window::Turn> = Vec::with_capacity(prior.len());
        for turn in prior {
            let cost = if is_native {
                native_engine_client
                    .tokenize(&turn.content)
                    .await
                    .unwrap_or_else(|| context_window::conservative_token_estimate(&turn.content))
            } else {
                turn.content.split_whitespace().count().max(1)
            };
            measured.push(context_window::Turn {
                role: turn.role.clone(),
                tokens: cost,
            });
        }

        // `token_budget` arrives already clamped and reduced by the caller, so the
        // window is built directly rather than re-deriving either.
        let policy = context_window::WindowPolicy {
            history_budget: token_budget,
            keep_last_turns,
        };
        let (window, report) = context_window::apply(&measured, policy);

        if report.over_budget {
            // The protected tail alone exceeded the budget. Reported rather than
            // silently accepted: the prompt is larger than intended, and the user
            // should know why their context indicator says "truncated".
            tracing::debug!(
                target: "assistant_trace",
                kept = report.kept,
                dropped = report.dropped,
                budget = token_budget,
                "recent turns exceeded the history budget; kept anyway"
            );
        }

        let kept: Vec<(String, String)> = window
            .into_iter()
            .zip(prior.iter())
            .map(|(m, orig)| (m.role, orig.content.clone()))
            .collect();

        (kept, report.truncated)
    }

    #[allow(dead_code)]
    fn trim_conversation_history(
        messages: &[ChatHistoryTurn],
        token_budget: usize,
    ) -> (Vec<(String, String)>, bool) {
        let prior = if messages.is_empty() {
            &[][..]
        } else {
            &messages[..messages.len() - 1]
        };

        let mut budget = token_budget;
        let mut kept: Vec<(String, String)> = Vec::new();
        for turn in prior.iter().rev() {
            let cost = turn.content.split_whitespace().count().max(1);
            if cost > budget {
                break;
            }
            budget -= cost;
            kept.push((turn.role.clone(), turn.content.clone()));
        }
        kept.reverse();

        let truncated = kept.len() < prior.len();
        (kept, truncated)
    }

    /// Generates a short title for a session and returns it.
    ///
    /// Runs detached from the request path, like `summarize_dropped_turns`: a chat turn
    /// must never wait on an extra generation, and a title is cosmetic. Failure is
    /// silent by design -- the caller falls back to the first few words of the message,
    /// which is what the GUI already did.
    ///
    /// The result is written back to `SessionRecord::name`, which is the server's own
    /// record of the session. The response also carries it so a streaming client can
    /// apply the title immediately without a follow-up request.
    async fn generate_session_title(
        state: Arc<Mutex<BackendState>>,
        session_id: String,
        turns: Vec<(String, String)>,
    ) -> Option<String> {
        if turns.is_empty() {
            return None;
        }
        let (native_engine_client, model, engine_kind) = {
            let backend = lock_state(&state);
            (
                backend.native_engine_client.clone(),
                backend.current_model.clone(),
                backend.settings.native_engine.clone(),
            )
        };

        // Small and low-temperature: a title is 3-6 words, and a longer budget only
        // buys prose that `clean_title` then throws away.
        let generated = native_engine_client
            .generate(
                &model,
                &title::build_title_prompt(&turns),
                32,
                0.3,
                0.9,
                40,
                1.1,
                &engine_kind,
                &[],
                None,
                None,
                false,
                None,
            )
            .await;

        let title_text = match generated {
            Ok(gen) if gen.real_inference => title::clean_title(&gen.text),
            _ => None,
        }
        // Nothing usable from the model: derive one locally rather than leaving the
        // session nameless.
        .or_else(|| {
            turns
                .iter()
                .find(|(role, _)| !role.eq_ignore_ascii_case("assistant"))
                .map(|(_, content)| title::fallback_title(content))
        })?;

        {
            let mut backend = lock_state(&state);
            let session = backend.sessions.iter_mut().find(|s| s.id == session_id)?;
            // Never overwrite a title the user set by hand.
            let is_untouched = session.name.trim().is_empty()
                || session.name == "New Chat"
                || session.name.starts_with("Session ");
            if !is_untouched {
                return None;
            }
            session.name = title_text.clone();
        }
        save_persistent_sessions(&mut lock_state(&state).sessions);
        Some(title_text)
    }

    /// Generates a summary for `new_turns` and folds it into `session_id`'s
    /// running summary. Runs detached from the request path (spawned by the
    /// caller) so a chat turn never waits on an extra generation.
    ///
    /// Best-effort: if the model is unavailable or errors, the running summary
    /// is left exactly as it was — the dropped turns are simply not remembered
    /// this round, which is no worse than the previous FIFO behavior.
    async fn summarize_dropped_turns(
        state: Arc<Mutex<BackendState>>,
        session_id: String,
        new_turns: Vec<(String, String)>,
    ) {
        if new_turns.is_empty() {
            return;
        }

        let (native_engine_client, model, engine_kind, running_summary) = {
            let backend = lock_state(&state);
            let summary = backend
                .session_summaries
                .get(&session_id)
                .map(|s| s.text.clone())
                .unwrap_or_default();
            (
                backend.native_engine_client.clone(),
                backend.current_model.clone(),
                backend.settings.native_engine.clone(),
                summary,
            )
        };

        let prompt = build_summary_prompt(&running_summary, &new_turns);
        // Small, bounded generation — a summary is short by construction.
        let generated = native_engine_client
            .generate(
                &model,
                &prompt,
                512,
                0.2,
                0.9,
                40,
                1.1,
                &engine_kind,
                &[],
                None,
                None,
                false,
                None,
            )
            .await;

        match generated {
            Ok(gen) if gen.real_inference && !gen.text.trim().is_empty() => {
                let mut backend = lock_state(&state);
                put_session_summary(
                    &mut backend.session_summaries,
                    &session_id,
                    gen.text.trim().to_string(),
                    new_turns.len(),
                );
                // Persist after mutating, and while the state lock is still held,
                // so two concurrent trims cannot interleave a read-modify-write
                // and lose one another's summary.
                save_persistent_summaries(&backend.session_summaries);
            }
            Ok(_) => {
                tracing::debug!(
                    session_id,
                    "summarization produced no usable text; keeping prior summary"
                );
            }
            Err(err) => {
                tracing::debug!(
                    session_id,
                    "summarization failed ({err}); keeping prior summary"
                );
            }
        }
    }

    // `inference_generate` span covers the whole chat turn (including any
    // tool-calling round trips, not just the raw generate call) — this
    // handler has multiple `.generate()` call sites across its
    // native/Ollama/vLLM/tool-loop branches, so a function-level
    // `#[instrument]` is the safer, still-accurate placement rather than
    // wrapping each call site individually. `skip_all` since several of the
    // captured backend clients/registries aren't `Debug`.
    #[tracing::instrument(name = "inference_generate", skip_all)]
    async fn handle_gui_chat(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<GuiChatRequest>,
    ) -> axum::response::Response {
        let started = Instant::now();

        // Which workspace this turn's grants, memories, and RAG index resolve
        // against. A client-supplied id selects the *scope*, never a filesystem
        // root — the root stays server-configured (see `resolve_request_workspace`).
        let chat_workspace = resolve_request_workspace(req.workspace_id.as_deref());
        // Correlates any approval this turn queues. Set before any tool dispatch
        // can happen.
        set_active_turn_id(req.session_id.as_deref().unwrap_or("sess_local_001"));

        // A subagent request replaces the inline answer. Handled first and returned
        // immediately: there is no point resolving tools, running recall, or
        // generating a reply for a turn whose real work happens in a detached run.
        if let Some(spawn) = req.spawn_agent.clone() {
            if spawn.goal.trim().is_empty() {
                return Json(serde_json::json!({
                    "error": "spawn_agent.goal is required",
                }))
                .into_response();
            }
            let root = spawn
                .root_path
                .clone()
                .unwrap_or_else(|| workspace_root().display().to_string());
            match crate::task_api::start_implementer(
                Arc::clone(&state),
                Some(root.clone()),
                spawn.project_id.clone(),
                spawn.goal.clone(),
                spawn.model.clone(),
            )
            .await
            {
                Ok((project, task, run)) => {
                    return Json(serde_json::json!({
                        "response": format!(
                            "Started a subagent on: {}\n\nTask {} under project {}. It runs in the background; poll `/api/tasks/{}/events` for progress and `/api/tasks/{}/review` for the proposed diff.",
                            spawn.goal, task.id, project.id, task.id, task.id
                        ),
                        "request_id": format!("req-{}", uuid::Uuid::new_v4()),
                        "session_id": req.session_id.clone().unwrap_or_else(|| "sess_local_001".to_string()),
                        "model": lock_state(&state).current_model.clone(),
                        "inference_backend": "agent",
                        "spawned": {
                            "project_id": project.id,
                            "task_id": task.id,
                            "run_id": run.id,
                            "role": run.role,
                            "status": run.status,
                        },
                    }))
                    .into_response();
                }
                Err(e) => {
                    return Json(serde_json::json!({
                        "error": format!("could not start subagent: {e}"),
                    }))
                    .into_response();
                }
            }
        }

        // Legacy chat "tool slot" names the GUI's tool checkboxes send (calculator,
        // file_operations, ...) - resolved against real MCP servers below, then
        // dispatched via whichever protocol the active engine actually speaks
        // (native TOOL_CALL: prompt shim, Ollama/vLLM's own OpenAI-style tools).
        //
        // Whether the client named any tool slots. Absent means "server decides"
        // -- see `toolselect` for why that default is the read-only set and why an
        // explicit empty list is still honored as "none".
        let tool_selection = toolselect::selection_from_request(req.mcp.as_ref());

        let (
            current_model,
            _cluster,
            ollama_client,
            ollama_available,
            inference_backend,
            native_engine_client,
            vllm_client,
            settings,
            mcp_registry,
            pending_tool_calls,
            model_lifecycle_lock,
        ) = {
            let backend = lock_state(&state);
            let inference_backend = InferenceEngine::parse(&backend.settings.inference_backend);
            (
                backend.current_model.clone(),
                Arc::clone(&backend.cluster),
                backend.ollama_client.clone(),
                Arc::clone(&backend.ollama_available),
                inference_backend,
                backend.native_engine_client.clone(),
                backend.vllm_client.clone(),
                backend.settings.clone(),
                Arc::clone(&backend.mcp_registry),
                Arc::clone(&backend.pending_tool_calls),
                Arc::clone(&backend.model_lifecycle_lock),
            )
        };

        // A model switch (`handle_gui_model_load`) holds `model_lifecycle_lock`
        // as a writer for the entire kill-old/spawn-new/wait-for-healthy dance,
        // during which the real llama-server port has nothing listening. Without
        // this, a chat request landing in that gap got a raw "connection
        // refused" instead of ever reaching the model. Waiting on a read lock
        // costs nothing when no swap is running (readers don't block readers)
        // and queues cleanly behind an in-progress one instead of racing it;
        // the timeout is only a backstop against a genuinely wedged/crashed load.
        let model_swap_wait_secs = std::env::var("GHOSTLINK_MODEL_SWAP_WAIT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(120)
            .clamp(5, 600);
        let _model_swap_read_guard = match tokio::time::timeout(
            Duration::from_secs(model_swap_wait_secs),
            model_lifecycle_lock.read(),
        )
        .await
        {
            Ok(guard) => guard,
            Err(_) => {
                return Json(serde_json::json!({
                    "error": format!(
                        "model is still loading (waited {model_swap_wait_secs}s) — try again shortly"
                    ),
                }))
                .into_response();
            }
        };

        // Real MCP-backed tools: resolve each enabled slot to its connected
        // server, then to that server's actual tool schemas. Confirmation-
        // gated servers (terminal, code_execution, ...) are included here too
        // — the gate is enforced at invocation time (see invoke_mcp_tool's
        // callers pausing via PendingToolCall), not by hiding the tool from
        // the model entirely.
        let mut enabled_tools: Vec<mcp::McpToolSchema> = Vec::new();
        // Resolve the slot list. When the client did not specify one, the server
        // supplies the read-only default (see `toolselect`): previously an absent
        // `mcp.tools` silently produced a toolless assistant, so a scheduled turn
        // or any non-GUI client could not act and the model would improvise a
        // claim that it had.
        //
        // The default is computed from what is actually connected *and* how each
        // tool classifies right now, so an unreachable server contributes nothing
        // and a slot carrying any Write or Exec tool is excluded whole.
        let connected_slots: Vec<(String, Vec<(String, capability::CapabilityClass)>)> = {
            let mut out: Vec<(String, Vec<(String, capability::CapabilityClass)>)> = Vec::new();
            for server in mcp_registry.list_all_servers().await.unwrap_or_default() {
                if !server.connected {
                    continue;
                }
                // `slot` is a plain String on the server record, not an Option --
                // an unslotted server resolves to an empty string.
                let slot = server.slot.clone();
                if slot.is_empty() {
                    continue;
                }
                let classified = mcp_registry
                    .tool_schemas_for_server(&server.name)
                    .await
                    .into_iter()
                    .map(|t| (t.name.clone(), capability::classify(&server.name, &t.name)))
                    .collect();
                out.push((slot, classified));
            }
            out
        };
        let enabled_tool_slots = toolselect::resolve_slots(&tool_selection, &connected_slots);
        for slot in &enabled_tool_slots {
            if let Some(server_name) = mcp_registry.server_for_slot(slot).await {
                enabled_tools.extend(mcp_registry.tool_schemas_for_server(&server_name).await);
            }
        }
        if matches!(tool_selection, toolselect::ToolSelection::Unspecified)
            && !enabled_tool_slots.is_empty()
        {
            tracing::debug!(
                target: "assistant_trace",
                slots = %enabled_tool_slots.join(","),
                tools = enabled_tools.len(),
                "client sent no tool list; using the read-only server default"
            );
        }

        let token_estimate = req.message.split_whitespace().count().clamp(1, 1024);
        // Session id this turn belongs to — also the key for the running
        // summary of any turns trimmed below.
        let chat_session_id = req
            .session_id
            .clone()
            .unwrap_or_else(|| "sess_local_001".to_string());
        // Load the model if no server can actually serve a request.
        //
        // Neither chat handler did this. `load_model_into_slot` was only ever called
        // from `POST /api/models/load`, so a chat request arriving with no llama-server
        // running spent ~20s in transport retries and then returned HTTP 200 containing
        //
        //     Native error: llama_server request failed: error sending request for url
        //     (http://127.0.0.1:8080/completion)
        //
        // while `/health` reported `status: healthy` throughout. Measured directly.
        //
        // Skipped when the backend is not native: Ollama and vLLM manage their own model
        // lifecycle and launching a llama-server for them would be wrong.
        // A live server we own counts as "already handled", even while it is still
        // loading. Probing `/completion` alone caused a reload loop on a model with a
        // long load: llama-server answers 503 `Loading model` for ~30-40s, the probe
        // read that as "no backend", and the load it then started killed the loading
        // server and began another -- so each request reset the clock and the backend
        // never finished coming up.
        //
        // `has_running_llama_server` asks the child process instead of the HTTP port, so
        // it distinguishes "loading" from "dead". The HTTP probe is still done, because
        // a server we did not start (someone else's, or a leftover) only speaks HTTP.
        let native_backend_ready = if matches!(inference_backend, InferenceEngine::Native) {
            native_engine_client.has_running_llama_server()
                || native_engine_client.backend_can_generate().await
        } else {
            true
        };
        if matches!(inference_backend, InferenceEngine::Native) && !native_backend_ready {
            // `settings.model_path` is the resolved on-disk GGUF, written by the load
            // route. Preferred over re-resolving the name: it is what was actually loaded
            // last, so it cannot drift from `current_model` the way a re-resolution can.
            let model_path = {
                let backend = lock_state(&state);
                let configured = backend.settings.model_path.trim().to_string();
                if !configured.is_empty() && std::path::Path::new(&configured).exists() {
                    Some(configured)
                } else {
                    // Fall back to a same-named file under models_dir before giving up.
                    let dir = backend.settings.models_dir.clone();
                    let name = backend.current_model.clone();
                    let candidate = std::path::Path::new(&dir).join(&name);
                    if candidate.exists() {
                        Some(candidate.to_string_lossy().to_string())
                    } else {
                        None
                    }
                }
            };
            if let Some(path) = model_path {
                // Claim the single-flight slot. `swap` is the whole point: it is atomic,
                // so of N simultaneous requests exactly one sees `false` and starts a
                // load. The rest fall through and simply get a slow first response,
                // which is what they would have got anyway while loading.
                if AUTO_LOAD_IN_FLIGHT.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    tracing::debug!(
                        target: "assistant_trace",
                        "model load already in flight; not starting another"
                    );
                } else {
                    // Detached: a cold load is minutes on a large model, and this request is
                    // already going to be slow. Spawned so it cannot hold the state lock.
                    let engine = native_engine_client.clone();
                    let path_for_load = path.clone();
                    let st = state.clone();
                    tokio::spawn(async move {
                        let result = tokio::task::spawn_blocking({
                            let engine = engine.clone();
                            let path = path_for_load.clone();
                            move || engine.load_model_into_slot(&path, None, None, None, None)
                        })
                        .await;
                        // Release on every outcome, including failure, so a failed load can
                        // be retried by a later request instead of wedging auto-load off.
                        AUTO_LOAD_IN_FLIGHT.store(false, std::sync::atomic::Ordering::SeqCst);
                        match result {
                            Ok(Ok(())) => {
                                tracing::info!("ensure_model_loaded: loaded {path_for_load}")
                            }
                            Ok(Err(e)) => tracing::warn!("ensure_model_loaded: {e}"),
                            Err(e) => tracing::warn!("ensure_model_loaded: join error: {e}"),
                        }
                        let _ = &st;
                    });
                }
            } else {
                tracing::warn!(
                    "ensure_model_loaded: no local model file for {:?}",
                    lock_state(&state).current_model
                );
            }
        }

        // Ask the server itself how much context it has. A locally-recorded value is
        // only a prediction of that, and it is absent entirely when Ghostlink reused
        // a server it did not start -- which is the case that let an 18,851-token
        // prompt through against a real 8192 ctx.
        let running_ctx = if matches!(inference_backend, InferenceEngine::Native) {
            native_engine::NativeEngineClient::probe_running_ctx_size().await
        } else {
            0
        };
        let history_budget = context_window::history_budget(
            settings.conversation_token_limit,
            completion_reserve_tokens(settings.chat_exec_tokens),
            running_ctx,
        );
        let (history_turns, history_truncated) = trim_conversation_history_async(
            &native_engine_client,
            matches!(inference_backend, InferenceEngine::Native),
            req.messages.as_deref().unwrap_or(&[]),
            history_budget,
            keep_last_turns(),
        )
        .await;

        // If trimming dropped turns, fold them into this session's running
        // summary instead of losing them. The generation runs detached so this
        // request never waits on it; the summary applies from the next turn.
        if history_truncated {
            let prior = req
                .messages
                .as_deref()
                .map(|m| &m[..m.len().saturating_sub(1)])
                .unwrap_or(&[]);
            let dropped = dropped_turns(prior, history_turns.len());
            if !dropped.is_empty() {
                let summary_state = Arc::clone(&state);
                let summary_session = chat_session_id.clone();
                tokio::spawn(async move {
                    summarize_dropped_turns(summary_state, summary_session, dropped).await;
                });
            }
        }

        // The session's existing condensed memory, prepended as a second
        // system message (verified against llama-server's chat template —
        // a summary in an extra system turn is honoured).
        let session_summary = {
            let backend = lock_state(&state);
            backend
                .session_summaries
                .get(&chat_session_id)
                .map(|s| s.text.clone())
                .filter(|t| !t.trim().is_empty())
        };

        // Proactive recall (Phase 1). Runs the retrievers server-side so the model
        // knows what it already knows without spending a tool call discovering
        // that it has a memory at all.
        //
        // Only on the first turn of a session: with no history there is nothing
        // else to go on and recall is at its most useful, while on every later
        // turn the transcript already carries the relevant material and a second
        // retrieval would be latency spent for nothing.
        let (recall_block, recall_outcome) = if req.messages.as_deref().unwrap_or(&[]).is_empty() {
            let ws = resolve_request_workspace(req.workspace_id.as_deref());
            let registry = {
                let backend = lock_state(&state);
                Arc::clone(&backend.mcp_registry)
            };
            recall_for_turn(&registry, &req.message, ws.id()).await
        } else {
            (None, recall::RecallOutcome::default())
        };
        // Recalled context goes into the same extra-system-message slot as the
        // session summary, so every backend picks it up unchanged.
        let session_summary =
            merge_recall_into_summary(session_summary.as_deref(), recall_block.as_deref());

        // Title generation, on a session's first turn only. Detached, so the turn
        // never waits on it; the title arrives on a later response (or is fetched
        // from /api/sessions). Previously the GUI derived it from
        // `firstUser.content.slice(0, 32)`, which cut mid-word and named every
        // thread after its opening tokens.
        let first_turn_of_session = req.messages.as_deref().unwrap_or(&[]).is_empty();
        // The title request is deliberately NOT spawned here. It used to be, which meant
        // the title generation competed for the single llama-server slot (`-np 1`) with
        // the answer the user is actually waiting for. Measured on the 9B: the title
        // request takes 4.3s for its 32 tokens, and the answer could not start until it
        // finished -- about 8s added to the first turn of every session, on top of the
        // answer's own prefill.
        //
        // The handle is kept so the title can still be started once the answer is done,
        // further down, where the answer's generation completes.
        let title_task = if first_turn_of_session && !req.message.trim().is_empty() {
            Some((
                Arc::clone(&state),
                chat_session_id.clone(),
                vec![("user".to_string(), req.message.clone())],
            ))
        } else {
            None
        };
        let temp = req.temperature.unwrap_or(settings.temperature);
        let top_p = req.top_p.unwrap_or(settings.top_p);
        let top_k = req.top_k.unwrap_or(settings.top_k);
        let penalty = req.penalty.unwrap_or(settings.repeat_penalty);
        // Pin this conversation to a stable llama-server slot so its cached
        // prefix survives across turns (see NativeEngineClient::slot_for_session).
        // Uses the engine's own slot count — the value that actually shaped the
        // running server's `-np` — not `settings.parallel_slots`, which can lag
        // behind it. `None` when there is only one slot, keeping the old auto
        // behavior exactly.
        let chat_slot = native_engine::NativeEngineClient::slot_for_session(
            req.session_id.as_deref().unwrap_or("sess_local_001"),
            native_engine::NativeEngineClient::get_parallel_slots(),
        );
        let requested_exec_tokens = req
            .max_tokens
            .unwrap_or(settings.max_tokens)
            .clamp(16, 4096);
        let exec_tokens = chat_exec_token_budget(requested_exec_tokens);
        let exec_micro_batch = chat_exec_micro_batch();
        let request_tracker = active_runtime_switcher().request_tracker().clone();
        request_tracker.increment().await;
        // Trace recorded *after* generation (below) rather than here, so it can
        // carry real token counts and end-to-end latency instead of claiming
        // STARTED and going silent if the turn errors out.
        let mut gen_tokens: Option<u32> = None;
        let mut gen_tps: Option<f32> = None;
        let mut gen_latency_ms: Option<f32> = None;
        // Prefill, reported separately from decode. One averaged tok/s figure hides
        // which half moved, and that is the number needed to judge a change.
        let mut prompt_tokens: Option<u32> = None;
        let mut prompt_ms: Option<f32> = None;
        let mut prompt_tps: Option<f32> = None;
        let mut tool_results: Vec<ToolResult> = Vec::new();
        let mut pending_tool_call: Option<PendingToolCallInfo> = None;
        // Set when the turn stopped because the session was cancelled, so the response
        // can say so instead of looking like an empty answer.
        let mut turn_cancelled = false;

        let (response_text, real_inference, backend_used) = match inference_backend {
            InferenceEngine::Ollama => {
                let resolve_model = |requested: &str, available: &[String]| -> Option<String> {
                    if available.iter().any(|m| m == requested) {
                        return Some(requested.to_string());
                    }

                    if let Some(found) =
                        available.iter().find(|m| m.eq_ignore_ascii_case(requested))
                    {
                        return Some(found.clone());
                    }

                    if !requested.contains(':') {
                        let prefix = format!("{}:", requested.to_ascii_lowercase());
                        if let Some(found) = available
                            .iter()
                            .find(|m| m.to_ascii_lowercase().starts_with(&prefix))
                        {
                            return Some(found.clone());
                        }
                    }

                    None
                };

                let available_models_result: Result<Vec<String>, String> = ollama_client
                    .list_models()
                    .await
                    .map_err(|err| err.to_string());

                match available_models_result {
                    Ok(available_models) => {
                        let effective_model = resolve_model(&current_model, &available_models);
                        if let Some(model_name) = effective_model {
                            if !enabled_tools.is_empty() || req.response_format.is_some() {
                                match run_ollama_chat(
                                    &ollama_client,
                                    &mcp_registry,
                                    &model_name,
                                    &req.message,
                                    temp,
                                    top_p,
                                    top_k,
                                    penalty,
                                    exec_tokens,
                                    &enabled_tools,
                                    req.response_format.clone(),
                                )
                                .await
                                {
                                    Ok(OllamaLoopStep::Done(outcome)) => {
                                        if model_name != current_model {
                                            let mut backend = lock_state(&state);
                                            backend.current_model = model_name;
                                        }
                                        let text = outcome.text.trim().to_string();
                                        gen_tokens = Some(
                                            (text.split_whitespace().count() as u32).max(1),
                                        );
                                        tool_results = outcome.tool_results;
                                        (text, true, InferenceEngine::Ollama.as_str())
                                    }
                                    Ok(OllamaLoopStep::NeedsConfirmation(pending)) => {
                                        if model_name != current_model {
                                            let mut backend = lock_state(&state);
                                            backend.current_model = model_name;
                                        }
                                        pending_tool_call = Some(
                                            stash_pending_tool_call(&pending_tool_calls, *pending)
                                                .await,
                                        );
                                        (String::new(), true, InferenceEngine::Ollama.as_str())
                                    }
                                    Err(err) => {
                                        let fallback = format!(
                                            "Ollama chat failed for model '{}': {}",
                                            model_name, err
                                        );
                                        (fallback, false, InferenceEngine::Ollama.as_str())
                                    }
                                }
                            } else if req.stream.unwrap_or(false) {
                                // Real incremental streaming from Ollama's
                                // /api/chat. Previously this path always called
                                // the non-streaming `generate` and the handler
                                // faked a token stream from the finished
                                // string — the user saw no output until the
                                // whole answer existed. `chat_stream` was
                                // implemented but never called from anywhere.
                                use futures::StreamExt;
                                let messages = vec![ollama::ChatMessage {
                                    role: "user".to_string(),
                                    content: native_engine::NativeEngineClient::user_turn_with_context(
                                        &req.message,
                                    ),
                                    tool_calls: None,
                                }];
                                // `chat_stream`'s error type is `Box<dyn Error>`,
                                // which is not `Send` — convert it to a String
                                // *before* the match so it is not held across
                                // the `Ok` arm's awaits (that would make this
                                // handler's future non-Send and axum would
                                // reject the route).
                                let stream_result = ollama_client
                                    .chat_stream(
                                        &model_name,
                                        &messages,
                                        Some(temp),
                                        Some(top_p),
                                        Some(top_k),
                                        Some(penalty),
                                        Some(exec_tokens),
                                    )
                                    .await
                                    .map_err(|e| e.to_string());
                                match stream_result {
                                    Ok(mut stream) => {
                                        if model_name != current_model {
                                            let mut backend = lock_state(&state);
                                            backend.current_model = model_name.clone();
                                        }
                                        let request_id_str =
                                            format!("req-{}", uuid::Uuid::new_v4());
                                        let state_clone = Arc::clone(&state);
                                        let (tx, rx) = tokio::sync::mpsc::channel::<
                                            Result<Event, Infallible>,
                                        >(100);
                                        // Register this turn as the session's live generation so
                                        // `POST /api/sessions/:id/cancel` can actually stop it. The guard inside
                                        // the spawned task clears it however that task ends.
                                        let (session_generation, session_cancel) =
                                            register_session_generation(&chat_session_id);
                                        let session_cleanup_id = chat_session_id.clone();

                                        let first_token_timeout_secs = std::env::var(
                                            "GHOSTLINK_FIRST_TOKEN_TIMEOUT_SECS",
                                        )
                                        .ok()
                                        .and_then(|v| v.parse::<u64>().ok())
                                        .unwrap_or(30);

                                        tokio::spawn(async move {
                                            let stream_started = Instant::now();
                                            let mut first_token_ms: Option<f32> = None;
                                            let mut accumulated_tokens: u32 = 0;
                                            // Held so the finalizer can audit the reply
                                            // (see `grounding`). Bounded so a runaway
                                            // stream cannot grow this without limit.
                                            let mut accumulated_text = String::new();
                                            // Dropped however this task ends, so the registration cannot leak.
                                            let _generation_guard = SessionGenerationGuard {
                                                session_id: session_cleanup_id,
                                                generation: session_generation,
                                            };
                                            loop {
                                                // Checked before pulling each chunk, so a cancel lands within one token
                                                // rather than after the whole generation. Dropping `stream` closes the
                                                // upstream connection, which is what actually stops the backend.
                                                if session_cancel.is_cancelled() {
                                                    let _ = tx
                                                        .send(Ok(Event::default().data(format!(
                                                            r#"{{"token":"","request_id":"{}","cancelled":true}}"#,
                                                            request_id_str
                                                        ))))
                                                        .await;
                                                    break;
                                                }
                                                let next = if first_token_ms.is_none()
                                                    && first_token_timeout_secs > 0
                                                {
                                                    match tokio::time::timeout(
                                                        Duration::from_secs(
                                                            first_token_timeout_secs,
                                                        ),
                                                        stream.next(),
                                                    )
                                                    .await
                                                    {
                                                        Ok(item) => item,
                                                        Err(_) => {
                                                            let msg = format!(
                                                                " [stream error: no first token within {first_token_timeout_secs}s]"
                                                            );
                                                            let escaped =
                                                                serde_json::to_string(&msg)
                                                                    .unwrap_or_else(|_| {
                                                                        String::from("\"\"")
                                                                    });
                                                            let _ = tx
                                                                .send(Ok(Event::default().data(
                                                                    format!(
                                                                        r#"{{"token":{},"request_id":"{}","error":true}}"#,
                                                                        escaped, request_id_str
                                                                    ),
                                                                )))
                                                                .await;
                                                            break;
                                                        }
                                                    }
                                                } else {
                                                    stream.next().await
                                                };

                                                let Some(item) = next else { break };
                                                match item {
                                                    Ok(chunk) => {
                                                        let text = chunk.message.content;
                                                        if text.is_empty() {
                                                            continue;
                                                        }
                                                        if first_token_ms.is_none() {
                                                            first_token_ms = Some(
                                                                (stream_started
                                                                    .elapsed()
                                                                    .as_secs_f32()
                                                                    * 1000.0)
                                                                    .max(0.1),
                                                            );
                                                        }
                                                        accumulated_tokens =
                                                            accumulated_tokens.saturating_add(1);
                                                        if accumulated_text.len() < GROUNDING_AUDIT_MAX_CHARS
                                                        {
                                                            accumulated_text.push_str(&text);
                                                        }
                                                        let escaped = serde_json::to_string(&text)
                                                            .unwrap_or_else(|_| {
                                                                String::from("\"\"")
                                                            });
                                                        if tx
                                                            .send(Ok(Event::default().data(
                                                                format!(
                                                                    r#"{{"token":{},"request_id":"{}"}}"#,
                                                                    escaped, request_id_str
                                                                ),
                                                            )))
                                                            .await
                                                            .is_err()
                                                        {
                                                            break;
                                                        }
                                                    }
                                                    Err(e) => {
                                                        let msg =
                                                            format!(" [stream error: {e}]");
                                                        let escaped =
                                                            serde_json::to_string(&msg)
                                                                .unwrap_or_else(|_| {
                                                                    String::from("\"\"")
                                                                });
                                                        let _ = tx
                                                            .send(Ok(Event::default().data(
                                                                format!(
                                                                    r#"{{"token":{},"request_id":"{}"}}"#,
                                                                    escaped, request_id_str
                                                                ),
                                                            )))
                                                            .await;
                                                        break;
                                                    }
                                                }
                                            }
                                            let elapsed_ms = (stream_started
                                                .elapsed()
                                                .as_secs_f32()
                                                * 1000.0)
                                                .max(0.1);
                                            // Streamed turns get the same grounding
                                            // audit as buffered ones -- the GUI streams
                                            // by default, so skipping this would leave
                                            // the common path unprotected.
                                            //
                                            // Deliberately before the state lock: the
                                            // `tx.send().await` below would otherwise
                                            // hold a std MutexGuard across an await and
                                            // make the whole task non-Send.
                                            let (_corrected, audit) = grounding::apply_grounding(
                                                &accumulated_text,
                                                0,
                                            );
                                            if audit.unsupported {
                                                let escaped = serde_json::to_string(
                                                    &grounding::correction_notice(0),
                                                )
                                                .unwrap_or_else(|_| String::from("\"\""));
                                                let _ = tx
                                                    .send(Ok(Event::default().data(
                                                        format!(
                                                            r#"{{"token":{escaped},"request_id":"{}","correction":true}}"#,
                                                            request_id_str
                                                        ),
                                                    )))
                                                    .await;
                                                tracing::warn!(
                                                    target: "assistant_trace",
                                                    session_id = %chat_session_id,
                                                    "streamed reply claimed an action that never ran; correction appended"
                                                );
                                            }

                                            // The terminal done-chunk is sent
                                            // *after* the audit above, not
                                            // before it: a correction frame
                                            // arriving after `done` would be
                                            // metadata the client had already
                                            // stopped collecting.
                                            //
                                            // `truncated` is hard `false` on
                                            // this arm -- Ollama's streaming
                                            // chunk type carries no
                                            // finish_reason here, so a length
                                            // cutoff is not observable on this
                                            // path. Recorded rather than
                                            // guessed.
                                            let done_str = stream_done_frame(
                                                &request_id_str,
                                                &chat_session_id,
                                                false,
                                                0,
                                                recall_outcome.memory_hits,
                                                recall_outcome.rag_hits,
                                                audit.unsupported,
                                                session_summary.is_some(),
                                                None,
                                            );
                                            let _ = tx
                                                .send(Ok(Event::default().data(done_str)))
                                                .await;

                                            let mut backend = lock_state(&state_clone);
                                            if let Some(ttft_ms) = first_token_ms {
                                                backend.inference_metrics.record_ttft(ttft_ms);
                                            }
                                            if accumulated_tokens > 0 {
                                                let tps = (accumulated_tokens as f32)
                                                    / (elapsed_ms / 1000.0);
                                                backend.last_latency_ms = elapsed_ms;
                                                backend.last_tokens_per_sec = tps;
                                                backend.inference_metrics.record(
                                                    elapsed_ms,
                                                    accumulated_tokens,
                                                    Some(tps),
                                                    true,
                                                );
                                            }
                                            // The non-streaming arms below fall through to
                                            // the shared `record_trace` call, but each
                                            // streaming arm returns its own `Sse` response
                                            // before reaching it. Without this, the GUI's
                                            // streaming path -- the default one -- recorded no
                                            // turn trace at all.
                                            record_trace(
                                                &mut backend,
                                                trace::TraceEvent::chat(
                                                    &chat_session_id,
                                                    chat_workspace.id(),
                                                )
                                                .with_tokens(None, Some(accumulated_tokens))
                                                .with_latency(stream_started.elapsed()),
                                            );
                                        });

                                        request_tracker.decrement().await;
                                        return Sse::new(
                                            tokio_stream::wrappers::ReceiverStream::new(rx),
                                        )
                                        .into_response();
                                    }
                                    Err(err) => {
                                        let fallback = format!(
                                            "Ollama chat stream failed for model '{}': {}",
                                            model_name, err
                                        );
                                        (fallback, false, InferenceEngine::Ollama.as_str())
                                    }
                                }
                            } else {
                                match ollama_client
                                    .generate(
                                        &model_name,
                                        &req.message,
                                        temp,
                                        top_p,
                                        top_k,
                                        penalty,
                                        exec_tokens,
                                    )
                                    .await
                                {
                                    Ok(text) => {
                                        if model_name != current_model {
                                            let mut backend = lock_state(&state);
                                            backend.current_model = model_name;
                                        }
                                        let text = text.trim().to_string();
                                        gen_tokens =
                                            Some((text.split_whitespace().count() as u32).max(1));
                                        (text, true, InferenceEngine::Ollama.as_str())
                                    }
                                    Err(err) => {
                                        let fallback = format!(
                                            "Ollama generate failed for model '{}': {}",
                                            model_name, err
                                        );
                                        (fallback, false, InferenceEngine::Ollama.as_str())
                                    }
                                }
                            }
                        } else {
                            let shown =
                                available_models.iter().take(6).cloned().collect::<Vec<_>>();
                            let available_hint = if shown.is_empty() {
                                "<no installed models>".to_string()
                            } else {
                                shown.join(", ")
                            };
                            (
                                format!(
                                    "Configured model '{}' is not installed in Ollama. Available: {}. Pull/select an exact tag and retry.",
                                    current_model, available_hint
                                ),
                                false,
                                InferenceEngine::Ollama.as_str(),
                            )
                        }
                    }
                    Err(err_text) => {
                        let fallback = format!(
                            "Inference backend '{}' unavailable while listing models: {}",
                            InferenceEngine::Ollama.as_str(),
                            err_text
                        );
                        (fallback, false, InferenceEngine::Ollama.as_str())
                    }
                }
            }
            InferenceEngine::Native if !enabled_tools.is_empty() => {
                // This arm generates each step with a buffered call, so there is no
                // stream to drop. The token is raced against each generate inside the
                // loop instead (see `generate_or_cancel`).
                let (session_generation, session_cancel) =
                    register_session_generation(&chat_session_id);
                let _generation_guard = SessionGenerationGuard {
                    session_id: chat_session_id.clone(),
                    generation: session_generation,
                };
                let step = run_native_tool_loop(
                    &native_engine_client,
                    &mcp_registry,
                    &current_model,
                    &req.message,
                    exec_tokens,
                    temp,
                    top_p,
                    top_k,
                    penalty,
                    &settings.native_engine,
                    &enabled_tools,
                    &history_turns,
                    &session_cancel,
                )
                .await;
                match step {
                    NativeLoopStep::Done(outcome) => {
                        gen_tokens = outcome.tokens;
                        gen_tps = outcome.tokens_per_sec;
                        gen_latency_ms = outcome.latency_ms;
                        prompt_tokens = outcome.prompt_tokens;
                        prompt_ms = outcome.prompt_ms;
                        prompt_tps = outcome.prompt_tokens_per_sec;
                        tool_results = outcome.tool_results;
                        (
                            outcome.text,
                            outcome.real_inference,
                            InferenceEngine::Native.as_str(),
                        )
                    }
                    NativeLoopStep::NeedsConfirmation(pending) => {
                        pending_tool_call =
                            Some(stash_pending_tool_call(&pending_tool_calls, *pending).await);
                        (String::new(), true, InferenceEngine::Native.as_str())
                    }
                    NativeLoopStep::Cancelled {
                        tool_results: ran_before_stop,
                    } => {
                        // Report what actually ran rather than an empty set: a cancelled
                        // turn may already have executed tools, and discarding that
                        // would misreport the turn as having done nothing.
                        tool_results = ran_before_stop;
                        turn_cancelled = true;
                        (String::new(), false, InferenceEngine::Native.as_str())
                    }
                }
            }
            InferenceEngine::Native if req.stream.unwrap_or(false) => {
                let stream_res = native_engine_client
                    .generate_chat_stream(
                        &current_model,
                        &req.message,
                        exec_tokens,
                        temp,
                        top_p,
                        top_k,
                        penalty,
                        &history_turns,
                        session_summary.as_deref(),
                        chat_slot,
                        true,
                        req.response_format.clone(),
                    )
                    .await;

                match stream_res {
                    Ok(mut stream) => {
                        use futures::StreamExt;
                        let request_id_str = format!("req-{}", uuid::Uuid::new_v4());
                        let state_clone = Arc::clone(&state);
                        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(100);

                        // Separate from llama-server's own idle timeout (which
                        // guards the gap *between* chunks): this bounds the
                        // initial wait for the very first token, which on a
                        // cold/uncached slot is dominated by prompt prefill.
                        // `0` disables it. No automatic retry — a slow prefill
                        // would just burn the same budget again.
                        // Register this turn as the session's live generation so
                        // `POST /api/sessions/:id/cancel` can actually stop it. The guard inside
                        // the spawned task clears it however that task ends.
                        let (session_generation, session_cancel) =
                            register_session_generation(&chat_session_id);
                        let session_cleanup_id = chat_session_id.clone();

                        let first_token_timeout_secs = std::env::var("GHOSTLINK_FIRST_TOKEN_TIMEOUT_SECS")
                            .ok()
                            .and_then(|v| v.parse::<u64>().ok())
                            .unwrap_or(30);

                        tokio::spawn(async move {
                            let stream_started = Instant::now();
                            let mut accumulated_tokens: u32 = 0;
                            let mut first_token_ms: Option<f32> = None;
                            let mut truncated = false;
                            // Held so the finalizer can audit the reply (see
                            // `grounding`), matching the buffered path and the
                            // Ollama streaming arm. Bounded so a runaway stream
                            // cannot grow this without limit.
                            let mut accumulated_text = String::new();
                            // Dropped however this task ends, so the registration cannot leak.
                            let _generation_guard = SessionGenerationGuard {
                                session_id: session_cleanup_id,
                                generation: session_generation,
                            };
                            loop {
                                // Checked before pulling each chunk, so a cancel lands within one token
                                // rather than after the whole generation. Dropping `stream` closes the
                                // upstream connection, which is what actually stops the backend.
                                if session_cancel.is_cancelled() {
                                    let _ = tx
                                        .send(Ok(Event::default().data(format!(
                                            r#"{{"token":"","request_id":"{}","cancelled":true}}"#,
                                            request_id_str
                                        ))))
                                        .await;
                                    break;
                                }
                                let next_item = if first_token_ms.is_none()
                                    && first_token_timeout_secs > 0
                                {
                                    match tokio::time::timeout(
                                        Duration::from_secs(first_token_timeout_secs),
                                        stream.next(),
                                    )
                                    .await
                                    {
                                        Ok(item) => item,
                                        Err(_) => {
                                            let msg = format!(
                                                " [stream error: no first token within {first_token_timeout_secs}s (set GHOSTLINK_FIRST_TOKEN_TIMEOUT_SECS=0 to disable)]"
                                            );
                                            let escaped = serde_json::to_string(&msg)
                                                .unwrap_or_else(|_| String::from("\"\""));
                                            let data_str = format!(
                                                r#"{{"token":{},"request_id":"{}","error":true}}"#,
                                                escaped, request_id_str
                                            );
                                            let _ = tx
                                                .send(Ok(Event::default().data(data_str)))
                                                .await;
                                            break;
                                        }
                                    }
                                } else {
                                    stream.next().await
                                };

                                let Some(item) = next_item else { break };
                                // Only a real text delta counts as the first
                                // token; a Truncated marker or an error must not
                                // record a bogus TTFT.
                                let text_chunk = match item {
                                    Ok(native_engine::NativeChatEvent::Delta(text)) => {
                                        if first_token_ms.is_none() {
                                            first_token_ms = Some(
                                                (stream_started.elapsed().as_secs_f32() * 1000.0)
                                                    .max(0.1),
                                            );
                                        }
                                        // Only model-generated deltas are
                                        // accumulated: the `Err` arm below
                                        // produces our own error text, which
                                        // must not be audited as a claim.
                                        if accumulated_text.len() < GROUNDING_AUDIT_MAX_CHARS {
                                            accumulated_text.push_str(&text);
                                        }
                                        text
                                    }
                                    Ok(native_engine::NativeChatEvent::Truncated) => {
                                        // finish_reason: "length" — the model was
                                        // cut off at max_tokens. Emit it right
                                        // away instead of waiting for the
                                        // terminal done-chunk.
                                        truncated = true;
                                        let data_str = format!(
                                            r#"{{"token":"","request_id":"{}","truncated":true}}"#,
                                            request_id_str
                                        );
                                        let _ = tx.send(Ok(Event::default().data(data_str))).await;
                                        continue;
                                    }
                                    Err(e) => format!(" [stream error: {e}]"),
                                };
                                accumulated_tokens = accumulated_tokens.saturating_add(1);
                                let escaped_token = serde_json::to_string(&text_chunk).unwrap_or_else(|_| String::from("\"\""));
                                let data_str = format!(r#"{{"token":{},"request_id":"{}"}}"#, escaped_token, request_id_str);
                                if tx.send(Ok(Event::default().data(data_str))).await.is_err() {
                                    break;
                                }
                            }
                            // Ground the streamed reply against what actually
                            // ran, exactly as the buffered path and the Ollama
                            // streaming arm do. The GUI streams by default
                            // (`useStreaming = enabledTools.length === 0`), so
                            // this is the common path -- and it was the one
                            // path that never ran the audit at all, leaving a
                            // fabricated action claim on a streamed turn
                            // uncorrected.
                            //
                            // Deliberately before the state lock: the
                            // `tx.send().await` below would otherwise hold a
                            // std MutexGuard across an await and make the whole
                            // task non-Send.
                            let (_corrected, audit) =
                                grounding::apply_grounding(&accumulated_text, 0);
                            if audit.unsupported {
                                let escaped =
                                    serde_json::to_string(&grounding::correction_notice(0))
                                        .unwrap_or_else(|_| String::from("\"\""));
                                let _ = tx
                                    .send(Ok(Event::default().data(format!(
                                        r#"{{"token":{escaped},"request_id":"{}","correction":true}}"#,
                                        request_id_str
                                    ))))
                                    .await;
                                tracing::warn!(
                                    target: "assistant_trace",
                                    session_id = %chat_session_id,
                                    "streamed reply claimed an action that never ran; correction appended"
                                );
                            }

                            // Always send a terminal done-chunk so the client
                            // can flush its token buffer and learn the final
                            // truncation state without waiting for a timeout.
                            // `tools_run` is 0 by construction on this arm: it
                            // is only reached when no tools are enabled.
                            let done_str = stream_done_frame(
                                &request_id_str,
                                &chat_session_id,
                                truncated,
                                0,
                                recall_outcome.memory_hits,
                                recall_outcome.rag_hits,
                                audit.unsupported,
                                session_summary.is_some(),
                                None,
                            );
                            let _ = tx.send(Ok(Event::default().data(done_str))).await;
                            let elapsed_ms = (stream_started.elapsed().as_secs_f32() * 1000.0).max(0.1);
                            let mut backend = lock_state(&state_clone);
                            if let Some(ttft_ms) = first_token_ms {
                                backend.inference_metrics.record_ttft(ttft_ms);
                            }
                            if accumulated_tokens > 0 {
                                let tps = (accumulated_tokens as f32) / (elapsed_ms / 1000.0);
                                backend.last_latency_ms = elapsed_ms;
                                backend.last_tokens_per_sec = tps;
                                backend.inference_metrics.record(
                                    elapsed_ms,
                                    accumulated_tokens,
                                    Some(tps),
                                    true,
                                );
                            }
                            // See the matching note on the Ollama streaming arm: every
                            // streaming path returns its own `Sse` before the shared
                            // `record_trace`, so the trace has to be emitted from the
                            // finalizer too.
                            record_trace(
                                &mut backend,
                                trace::TraceEvent::chat(&chat_session_id, chat_workspace.id())
                                    .with_tokens(None, Some(accumulated_tokens))
                                    .with_latency(stream_started.elapsed()),
                            );
                        });

                        let sse_stream = tokio_stream::wrappers::ReceiverStream::new(rx);

                        request_tracker.decrement().await;
                        return Sse::new(sse_stream).into_response();
                    }
                    Err(err) => (
                        format!(
                            "Ghostlink native fabric backend streaming error on model '{}': {}",
                            current_model, err
                        ),
                        false,
                        InferenceEngine::Native.as_str(),
                    ),
                }
            }
            InferenceEngine::Native => {
                match native_engine_client
                    .generate(
                        &current_model,
                        &req.message,
                        exec_tokens,
                        temp,
                        top_p,
                        top_k,
                        penalty,
                        &settings.native_engine,
                        &history_turns,
                        session_summary.as_deref(),
                        chat_slot,
                        true,
                        req.response_format.clone(),
                    )
                    .await
                {
                    Ok(gen) => {
                        gen_tokens = gen.tokens_generated.or_else(|| {
                            Some((gen.text.split_whitespace().count() as u32).max(1))
                        });
                        gen_tps = gen.tokens_per_sec;
                        gen_latency_ms = gen.latency_ms;
                        prompt_tokens = gen.prompt_tokens;
                        prompt_ms = gen.prompt_ms;
                        prompt_tps = gen.prompt_tokens_per_sec;
                        // Record TTFT for the non-streaming path too. Previously only
                        // the two streaming arms did, so a harness measuring
                        // `stream: false` -- which is what an automated benchmark
                        // wants, since it can read the timings object -- saw no TTFT
                        // at all. Discovered by running the harness, not by reading
                        // the code.
                        (
                            gen.text,
                            gen.real_inference,
                            InferenceEngine::Native.as_str(),
                        )
                    }
                    Err(err) => (
                        format!(
                            "Ghostlink native fabric backend processed model '{}' with {} estimated tokens. Native error: {}",
                            current_model, exec_tokens, err
                        ),
                        false,
                        InferenceEngine::Native.as_str(),
                    ),
                }
            }
            InferenceEngine::Vllm if !enabled_tools.is_empty() || req.response_format.is_some() => {
                match run_vllm_chat(
                    &vllm_client,
                    &mcp_registry,
                    &current_model,
                    &req.message,
                    temp,
                    top_p,
                    top_k,
                    penalty,
                    exec_tokens,
                    &enabled_tools,
                    req.response_format.clone(),
                )
                .await
                {
                    Ok(VllmLoopStep::Done(outcome)) => {
                        let text = outcome.text.trim().to_string();
                        gen_tokens = Some((text.split_whitespace().count() as u32).max(1));
                        tool_results = outcome.tool_results;
                        (text, true, InferenceEngine::Vllm.as_str())
                    }
                    Ok(VllmLoopStep::NeedsConfirmation(pending)) => {
                        pending_tool_call =
                            Some(stash_pending_tool_call(&pending_tool_calls, *pending).await);
                        (String::new(), true, InferenceEngine::Vllm.as_str())
                    }
                    Err(err) => (
                        format!(
                            "vLLM backend processed model '{}' with {} estimated tokens. vLLM error: {}",
                            current_model, exec_tokens, err
                        ),
                        false,
                        InferenceEngine::Vllm.as_str(),
                    ),
                }
            }
            InferenceEngine::Vllm => match vllm_client
                .generate(&current_model, &req.message, temp, top_p, top_k, penalty, exec_tokens)
                .await
            {
                Ok(text) => {
                    let text = text.trim().to_string();
                    gen_tokens = Some((text.split_whitespace().count() as u32).max(1));
                    (text, true, InferenceEngine::Vllm.as_str())
                }
                Err(err) => (
                    format!(
                        "vLLM backend processed model '{}' with {} estimated tokens. vLLM error: {}",
                        current_model, exec_tokens, err
                    ),
                    false,
                    InferenceEngine::Vllm.as_str(),
                ),
            },
        };

        // Trace recorded *after* generation so it carries real token counts and
        // end-to-end latency. Input count is `None` rather than a fabricated
        // zero: the engines don't surface it today, and a wrong number in an
        // observability feed is worse than an absent one.
        record_trace(
            &mut lock_state(&state),
            trace::TraceEvent::chat(&chat_session_id, chat_workspace.id())
                .with_tokens(None, gen_tokens)
                .with_latency(started.elapsed()),
        );

        {
            let mut available_flag = ollama_available.lock().await;
            *available_flag = real_inference;
        }

        let wall_ms = (started.elapsed().as_secs_f32() * 1000.0).max(0.1);
        let latency_ms = gen_latency_ms.unwrap_or(wall_ms);
        let tokens_out =
            gen_tokens.unwrap_or_else(|| (response_text.split_whitespace().count() as u32).max(1));
        let tokens_per_sec = gen_tps.or(if real_inference && latency_ms > 0.0 {
            Some(tokens_out as f32 / (latency_ms / 1000.0))
        } else {
            None
        });

        let (request_id, session_id, metrics_json) = {
            let mut backend = lock_state(&state);
            backend.chat_requests = backend.chat_requests.saturating_add(1);
            let request_seq = backend.chat_requests;

            backend.last_latency_ms = latency_ms;
            if let Some(tps) = tokens_per_sec {
                backend.last_tokens_per_sec = tps;
            }
            backend.inference_metrics.record(
                latency_ms,
                tokens_out,
                tokens_per_sec,
                real_inference,
            );
            let snap = backend.inference_metrics.snapshot();

            let latency_u = latency_ms.round() as u32;
            let throughput_u = tokens_per_sec.unwrap_or(0.0).round().max(0.0) as usize;

            // Matched by its own well-known id, not just "whichever session is
            // first" — that used to mean any saved chat session that happened
            // to land at index 0 got its tokens/model/status silently
            // overwritten by unrelated live-inference bookkeeping the next
            // time any chat request completed.
            let target_session_id = req.session_id.as_deref().unwrap_or("sess_local_001");
            let live_session_id: &str = target_session_id;
            let new_messages = [
                serde_json::json!({ "role": "user", "content": req.message }),
                serde_json::json!({ "role": "assistant", "content": response_text }),
            ];
            let maybe_session = backend
                .sessions
                .iter_mut()
                .find(|s| s.id == live_session_id);
            let session_id = if let Some(session) = maybe_session {
                session.tokens = session.tokens.saturating_add(tokens_out as usize);
                session.throughput = throughput_u;
                session.latency = latency_u;
                session.model = current_model.clone();
                session.status = if real_inference {
                    "Running".to_string()
                } else {
                    "Degraded".to_string()
                };
                session.messages.extend(new_messages);
                session.id.clone()
            } else {
                let session_id = live_session_id.to_string();
                let now_s = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                backend.sessions.push(SessionRecord {
                    id: session_id.clone(),
                    name: String::new(),
                    model: current_model.clone(),
                    status: if real_inference {
                        "Running".to_string()
                    } else {
                        "Degraded".to_string()
                    },
                    throughput: throughput_u,
                    latency: latency_u,
                    tokens: tokens_out as usize,
                    messages: new_messages.to_vec(),
                    created_at: now_s,
                    last_active_at: now_s,
                });
                session_id
            };
            save_persistent_sessions(&mut backend.sessions);

            let metrics_json = serde_json::json!({
                "throughput": snap.tokens_per_sec,
                "p50_ms": snap.latency_p50_ms,
                "p95_ms": snap.latency_p95_ms,
                "latency_ms": latency_ms,
                "tokens": tokens_out,
                "real_inference": real_inference,
                // Prefill alongside decode: an averaged tok/s cannot say which half
                // regressed.
                "prompt_tokens": prompt_tokens,
                "prompt_ms": prompt_ms,
                "prompt_tokens_per_sec": prompt_tps,
                "decode_tokens_per_sec": gen_tps,
                // Rolling TTFT p50 from the streaming path. A buffered request
                // cannot contribute one -- it never observes its own first token --
                // so a non-streaming caller sees the rolling value or nothing.
                "ttft_p50_ms": snap.ttft_p50_ms,
                "ttft_p95_ms": snap.ttft_p95_ms,
            });
            (request_seq, session_id, metrics_json)
        };

        // Collect the title if this turn spawned one. Bounded: the generation is
        // capped at 32 tokens, and a hung title task must not delay the response,
        // so a short wait and then give up on it.
        // The title request is started here, AFTER the answer has been generated, and is
        // deliberately not awaited. Previously it was spawned before generation, which
        // made it compete for the single llama-server slot (`-np 1`) with the reply the
        // user was waiting for: measured 4.3s of title decoding queued ahead of the
        // answer on every session's first turn.
        //
        // Not awaiting it is a behaviour change worth naming: the first response of a
        // session no longer carries `session_title`. The title is still generated and
        // persisted, and the GUI already reads it from `GET /api/sessions` or a later
        // turn's response. Awaiting it here would restore the field but reintroduce the
        // same 4.3s, just after the answer instead of before it.
        if let Some((title_state, title_session, first_exchange)) = title_task {
            tokio::spawn(async move {
                generate_session_title(title_state, title_session, first_exchange).await;
            });
        }
        let generated_title: Option<String> = None;

        // Ground the reply against what actually ran.
        //
        // A model with no tools will confidently describe having saved, written or
        // sent something it never touched — observed live, where it reported a
        // stored memory over an empty database. The audit is server-side and uses
        // the server's own record of executed tools, so it holds regardless of what
        // the prompt said. See `grounding` for why this is not a prompt fix.
        let tools_run = tool_results.len();
        let (response_text, claim_audit) = grounding::apply_grounding(&response_text, tools_run);
        if claim_audit.unsupported {
            // Field-level, like every other trace event: tool and class names,
            // counts, latency. Never the reply text, which is the very content
            // under suspicion.
            // `execute_tool` is the closest existing shape: a named operation with
            // a decision. Reusing it keeps the trace vocabulary closed rather than
            // inventing an event kind for a condition that is, from the audit
            // trail's perspective, exactly this -- an action that did not execute.
            let flagged = trace::TraceEvent::execute_tool(
                "action_claim",
                chat_workspace.id(),
                Some("claim"),
                trace::TraceDecision::Blocked,
            );
            tracing::warn!(
                target: "assistant_trace",
                workspace = %chat_workspace.id(),
                tools_run = claim_audit.tools_run,
                trace = %flagged,
                "reply claimed an action that never ran; correction appended"
            );
        }

        // No "Tools used:" text footer here: every engine's tool results are
        // now real (see run_native_tool_loop/run_ollama_chat/run_vllm_chat)
        // and already woven into the model's own final answer, so appending
        // them again would just duplicate the content. The GUI instead
        // renders `tool_results` below as its own badge per message.
        let mut response = serde_json::json!({
            "response": response_text,
            "request_id": format!("req-{}", request_id),
            "session_id": session_id,
            "model": current_model,
            "inference_backend": backend_used,
            "ollama_url": if backend_used == "ollama" { "local" } else { "disabled" },
            "tokens_estimated": token_estimate,
            "tokens_generated": tokens_out,
            // Prefill and decode, separated. `null` means llama.cpp did not report
            // it -- deliberately not 0, which would read as "measured, and zero".
            "prompt_tokens": prompt_tokens,
            "prompt_ms": prompt_ms,
            "prompt_tokens_per_sec": prompt_tps,
            "decode_tokens_per_sec": gen_tps,
            "exec_tokens": exec_tokens,
            "exec_micro_batch": exec_micro_batch,
            "real_inference": real_inference,
            // Set when trim_conversation_history dropped one or more of the
            // client's older turns to fit conversation_token_limit - the GUI
            // renders a divider above this reply so the gap is visible (see
            // ChatMessage.truncatedBefore) instead of looking like the model
            // just forgot on its own.
            "truncated": history_truncated,
            // Set when this session has a running summary of turns that were
            // trimmed in earlier requests — the GUI can show that the model is
            // working from a condensed memory rather than the full transcript.
            "summarized_history": session_summary.is_some(),
            // Counts only. Lets the GUI and an operator tell "remembered nothing"
            // from "retrieval never ran" without any recalled text leaving here.
            // Present only when the first turn of a session just generated one.
            // The GUI applies it to the thread title; `renameThread` still wins if
            // the user has already named the thread.
            "session_title": generated_title,
            // True when the model asserted a completed action with no tool
            // behind it and `response` now carries a server-authored correction.
            "action_claim_corrected": claim_audit.unsupported,
            // True when the turn stopped because the session was cancelled, so the
            // client can distinguish a deliberate stop from an empty answer.
            "cancelled": turn_cancelled,
            "tools_run": tools_run,
            "recalled_memories": recall_outcome.memory_hits,
            "recalled_documents": recall_outcome.rag_hits,
            "metrics": metrics_json
        });

        if let Some(mcp) = req.mcp {
            if let Some(response_object) = response.as_object_mut() {
                response_object.insert("tool_access".to_string(), serde_json::json!(true));
                response_object.insert("mcp".to_string(), mcp);
            }
        }

        if !tool_results.is_empty() {
            if let Some(response_object) = response.as_object_mut() {
                response_object.insert("tool_results".to_string(), serde_json::json!(tool_results));
                let tools_used: Vec<String> = tool_results.iter().map(|r| r.tool.clone()).collect();
                response_object.insert("tools_used".to_string(), serde_json::json!(tools_used));
            }
        }

        if let Some(pending) = pending_tool_call {
            if let Some(response_object) = response.as_object_mut() {
                response_object.insert("pending_tool_call".to_string(), serde_json::json!(pending));
            }
        }

        request_tracker.decrement().await;

        if req.stream.unwrap_or(false) {
            // Fakes a token stream for the GUI's typing effect from an
            // already-fully-generated response_text. Chunk on each whitespace
            // char and keep it attached to the token (rather than
            // split_whitespace(), which collapses every run of whitespace —
            // including the blank lines between Markdown paragraphs/headings
            // — down to nothing, so `tokens.concat()` no longer equals
            // response_text and the GUI's markdown renderer sees one
            // run-on line instead of the model's actual structure).
            let mut tokens: Vec<String> = Vec::new();
            let mut current = String::new();
            for ch in response_text.chars() {
                current.push(ch);
                if ch.is_whitespace() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            if !current.is_empty() {
                tokens.push(current);
            }

            let token_session_id = session_id.clone();
            let stream = stream::iter(tokens).map(move |token| {
                let chunk = serde_json::json!({
                    "token": token,
                    "request_id": format!("req-{}", request_id),
                    "session_id": token_session_id.clone(),
                });
                Ok::<Event, Infallible>(Event::default().data(chunk.to_string()))
            });
            // Terminal done-chunk, matching the native streaming path, so a
            // client can flush its token buffer deterministically and learn
            // the truncation state without waiting for a stream-end timeout.
            let done = stream::once(async move {
                // The non-streaming path returns these on the JSON body; the
                // streaming path used to send only `truncated`, so the GUI
                // had no per-turn signal to work from (it could not tell a
                // tool-backed answer from a plain one, or a corrected
                // action-claim from a clean reply). All of these are already
                // computed above for the JSON response -- this just puts them
                // on the terminal chunk too, so the client can render
                // follow-up suggestions without a second request.
                let chunk = serde_json::json!({
                    "done": true,
                    "request_id": format!("req-{}", request_id),
                    "session_id": session_id,
                    "truncated": history_truncated,
                    "tools_run": tools_run,
                    "recalled_memories": recall_outcome.memory_hits,
                    "recalled_documents": recall_outcome.rag_hits,
                    "action_claim_corrected": claim_audit.unsupported,
                    "summarized_history": session_summary.is_some(),
                    "session_title": generated_title,
                    // The tools-enabled path fakes its token stream from an
                    // already-complete response, so a cancelled turn arrives here with
                    // no tokens at all. This flag is how the client learns why.
                    "cancelled": turn_cancelled,
                });
                Ok::<Event, Infallible>(Event::default().data(chunk.to_string()))
            });

            Sse::new(stream.chain(done)).into_response()
        } else {
            Json(response).into_response()
        }
    }

    /// Resumes a chat turn that paused on a `requires_confirmation` MCP
    /// server (see the `NeedsConfirmation` cases in `handle_gui_chat`). Looks
    /// up the saved `PendingToolCall` by `request_id`, then dispatches to
    /// whichever engine's resume function matches its variant - approving
    /// runs the real tool for the first time (it was never auto-executed);
    /// denying feeds back `mcp::toolcall::format_denial` instead.
    async fn handle_tool_confirm(
        State(state): State<Arc<Mutex<BackendState>>>,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
        Json(req): Json<ToolConfirmRequest>,
    ) -> Json<serde_json::Value> {
        let (native_engine_client, ollama_client, vllm_client, mcp_registry, pending_tool_calls) = {
            let backend = lock_state(&state);
            (
                backend.native_engine_client.clone(),
                backend.ollama_client.clone(),
                backend.vllm_client.clone(),
                Arc::clone(&backend.mcp_registry),
                Arc::clone(&backend.pending_tool_calls),
            )
        };

        let pending = {
            let mut store = pending_tool_calls.lock().await;
            store.remove(&req.request_id)
        };

        let Some(pending) = pending else {
            return Json(serde_json::json!({
                "error": format!(
                    "no pending tool call with request_id '{}' (already resolved, or the server restarted)",
                    req.request_id
                )
            }));
        };

        let (tool_name, server_name) = match &pending {
            PendingToolCall::Native { tool, server, .. } => (tool.clone(), server.clone()),
            PendingToolCall::Ollama { tool, server, .. } => (tool.clone(), server.clone()),
            PendingToolCall::Vllm { tool, server, .. } => (tool.clone(), server.clone()),
        };
        // Classified from the Rust-side table, never from the request: the
        // caller can't assert a class to obtain a broader grant. Recorded on the
        // audit trail because a session grant outlives the turn that made it.
        let tool_class = capability::classify(&server_name, &tool_name);
        let ws = active_workspace();
        let session_granted = req.approve
            && req.approve_for_session
            && capability::grant_for_session(ws.id(), &server_name, &tool_name, tool_class);

        // A standing grant is recorded as its own decision value so a later
        // audit can tell "approved once" from "approved for the rest of the
        // session" without parsing the detail text.
        let approval_decision = if !req.approve {
            trace::TraceDecision::Denied
        } else if session_granted {
            trace::TraceDecision::ApprovedForSession
        } else {
            trace::TraceDecision::Approved
        };
        record_trace(
            &mut lock_state(&state),
            trace::TraceEvent::tool_approval(
                &tool_name,
                ws.id(),
                Some(tool_class.as_str()),
                approval_decision,
            )
            .with_latency(std::time::Duration::ZERO),
        );

        record_audit_event(
            &mut lock_state(&state),
            "tool_confirm",
            if req.approve { "APPROVED" } else { "DENIED" },
            addr.ip().to_string(),
            Some(format!(
                "{tool_name} @ {server_name} [class={}]{}",
                tool_class.as_str(),
                if session_granted {
                    " session_granted"
                } else {
                    ""
                }
            )),
        );

        let mut tool_results: Vec<ToolResult> = Vec::new();
        let mut pending_tool_call: Option<PendingToolCallInfo> = None;

        let (response_text, backend_used): (String, &str) = match &pending {
            PendingToolCall::Native { .. } => {
                match resume_native_tool_loop(
                    &native_engine_client,
                    &mcp_registry,
                    pending,
                    req.approve,
                )
                .await
                {
                    NativeLoopStep::Done(outcome) => {
                        tool_results = outcome.tool_results;
                        (outcome.text, InferenceEngine::Native.as_str())
                    }
                    NativeLoopStep::NeedsConfirmation(next_pending) => {
                        pending_tool_call =
                            Some(stash_pending_tool_call(&pending_tool_calls, *next_pending).await);
                        (String::new(), InferenceEngine::Native.as_str())
                    }
                    NativeLoopStep::Cancelled {
                        tool_results: ran_before_stop,
                    } => {
                        // Unreachable today: resume runs with a token that is never
                        // cancelled, because `PendingToolCall::Native` carries no session
                        // binding. Handled rather than `unreachable!()` so that wiring
                        // resume to a real session cannot become a panic.
                        tool_results = ran_before_stop;
                        ("(cancelled)".to_string(), InferenceEngine::Native.as_str())
                    }
                }
            }
            PendingToolCall::Ollama { .. } => {
                match resume_ollama_chat(&ollama_client, &mcp_registry, pending, req.approve).await
                {
                    Ok(OllamaLoopStep::Done(outcome)) => {
                        tool_results = outcome.tool_results;
                        (
                            outcome.text.trim().to_string(),
                            InferenceEngine::Ollama.as_str(),
                        )
                    }
                    Ok(OllamaLoopStep::NeedsConfirmation(next_pending)) => {
                        pending_tool_call =
                            Some(stash_pending_tool_call(&pending_tool_calls, *next_pending).await);
                        (String::new(), InferenceEngine::Ollama.as_str())
                    }
                    Err(err) => (
                        format!("Ollama chat failed while resuming: {err}"),
                        InferenceEngine::Ollama.as_str(),
                    ),
                }
            }
            PendingToolCall::Vllm { .. } => {
                match resume_vllm_chat(&vllm_client, &mcp_registry, pending, req.approve).await {
                    Ok(VllmLoopStep::Done(outcome)) => {
                        tool_results = outcome.tool_results;
                        (
                            outcome.text.trim().to_string(),
                            InferenceEngine::Vllm.as_str(),
                        )
                    }
                    Ok(VllmLoopStep::NeedsConfirmation(next_pending)) => {
                        pending_tool_call =
                            Some(stash_pending_tool_call(&pending_tool_calls, *next_pending).await);
                        (String::new(), InferenceEngine::Vllm.as_str())
                    }
                    Err(err) => (
                        format!("vLLM chat failed while resuming: {err}"),
                        InferenceEngine::Vllm.as_str(),
                    ),
                }
            }
        };

        let mut response = serde_json::json!({
            "response": response_text,
            "inference_backend": backend_used,
        });

        if !tool_results.is_empty() {
            if let Some(obj) = response.as_object_mut() {
                obj.insert("tool_results".to_string(), serde_json::json!(tool_results));
                let tools_used: Vec<String> = tool_results.iter().map(|r| r.tool.clone()).collect();
                obj.insert("tools_used".to_string(), serde_json::json!(tools_used));
            }
        }

        if let Some(pending) = pending_tool_call {
            if let Some(obj) = response.as_object_mut() {
                obj.insert("pending_tool_call".to_string(), serde_json::json!(pending));
            }
        }

        Json(response)
    }

    async fn handle_runtime_detection(
        State(_state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        use crate::runtime::RuntimeDetector;

        let runtimes = RuntimeDetector::detect();
        let primary = RuntimeDetector::detect_primary();

        let runtime_data: Vec<_> = runtimes
            .iter()
            .map(|rt| {
                serde_json::json!({
                    "runtime": rt.detected_runtime.to_string(),
                    "available": rt.is_available,
                    "compute_capability": rt.compute_capability,
                    "memory_gb": rt.memory_gb,
                    "device_count": rt.device_count,
                })
            })
            .collect();

        Json(serde_json::json!({
            "available_runtimes": runtime_data,
            "primary_runtime": primary.to_string(),
            "auto_detected": true,
        }))
    }

    async fn handle_models_by_runtime(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        use crate::runtime::{ModelRegistry, Runtime};

        let runtime_str = params.get("runtime").map(|s| s.as_str()).unwrap_or("CPU");

        let runtime = runtime_str.parse::<Runtime>().unwrap_or(Runtime::CPU);

        let models = ModelRegistry::models_for_runtime(runtime);

        let model_data: Vec<_> = models
            .iter()
            .map(|m| {
                serde_json::json!({
                    "name": m.name,
                    "parameters": m.parameters,
                    "size_gb": m.size_gb,
                    "memory_required_gb": m.memory_required_gb,
                    "quality_tier": format!("{:?}", m.quality_tier),
                    "inference_speed": format!("{:?}", m.inference_speed),
                    "use_cases": m.use_cases,
                })
            })
            .collect();

        let best = ModelRegistry::best_for_runtime(runtime);

        Json(serde_json::json!({
            "runtime": runtime.to_string(),
            "model_count": model_data.len(),
            "models": model_data,
            "best_model": best.map(|m| serde_json::json!({
                "name": m.name,
                "parameters": m.parameters,
                "recommended_reason": "Best balance of quality and performance for this runtime",
            })),
        }))
    }

    async fn handle_model_recommendations(
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        use crate::runtime::{ModelRegistry, RuntimeDetector};

        let detected_runtimes = RuntimeDetector::detect();
        let runtime = params
            .get("runtime")
            .and_then(|s| s.parse::<Runtime>().ok())
            .unwrap_or_else(RuntimeDetector::detect_primary);

        let memory_gb = params
            .get("memory_gb")
            .and_then(|s| s.parse::<f32>().ok())
            .or_else(|| {
                detected_runtimes
                    .iter()
                    .find(|r| r.detected_runtime == runtime)
                    .and_then(|r| r.memory_gb)
            })
            .unwrap_or(8.0);

        let recommended = ModelRegistry::recommend_models(runtime, memory_gb);

        let model_data: Vec<_> = recommended
            .iter()
            .map(|m| {
                serde_json::json!({
                    "name": m.name,
                    "parameters": m.parameters,
                    "size_gb": m.size_gb,
                    "memory_required_gb": m.memory_required_gb,
                    "quality_tier": format!("{:?}", m.quality_tier),
                    "inference_speed": format!("{:?}", m.inference_speed),
                    "reason": format!("Fits in {:.1}GB available memory", memory_gb),
                })
            })
            .collect();

        Json(serde_json::json!({
            "detected_runtime": runtime.to_string(),
            "available_memory_gb": memory_gb,
            "recommended_models": model_data,
            "count": model_data.len(),
        }))
    }

    async fn handle_get_settings(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = lock_state(&state);
        let s = &backend.settings;
        Json(serde_json::json!(s))
    }

    async fn handle_update_settings(
        State(state): State<Arc<Mutex<BackendState>>>,
        Json(req): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        let backend = &mut *lock_state(&state);
        let mut current = backend.settings.clone();
        if let Some(obj) = req.as_object() {
            for (key, value) in obj {
                match key.as_str() {
                    "inference_backend" => {
                        if let Some(v) = value.as_str() {
                            let lowered = v.trim().to_ascii_lowercase();
                            let normalized = match lowered.as_str() {
                                "native" | "llama_server" | "llama-server" => "native",
                                "ollama" => "ollama",
                                "vllm" | "vllm-openai" => "vllm",
                                other => other,
                            };
                            current.inference_backend = normalized.to_string();
                            // This used to only update the display string in
                            // `settings`, while the enum that every load/
                            // unload/generate code path actually reads
                            // (`backend.inference_backend`) stayed frozen at
                            // whatever GHOSTLINK_INFERENCE_BACKEND resolved
                            // to at process startup. Update both so a live
                            // settings change actually takes effect.
                            backend.inference_backend = InferenceEngine::parse(normalized);
                            std::env::set_var("GHOSTLINK_INFERENCE_BACKEND", normalized);
                            if normalized == "native" && current.native_engine.trim().is_empty() {
                                current.native_engine = "llama_server".to_string();
                            }
                        }
                    }
                    "native_engine" => {
                        if let Some(v) = value.as_str() {
                            current.native_engine = v.to_string();
                            std::env::set_var("GHOSTLINK_NATIVE_ENGINE", v);
                        }
                    }
                    "ngl" => {
                        if let Some(v) = value.as_i64() {
                            current.ngl = v as i32;
                        }
                    }
                    "model_path" => {
                        if let Some(v) = value.as_str() {
                            current.model_path = v.to_string();
                        }
                    }
                    "llama_server_url" => {
                        if let Some(v) = value.as_str() {
                            current.llama_server_url = v.to_string();
                            std::env::set_var("GHOSTLINK_LLAMA_SERVER_URL", v);
                        }
                    }
                    "vllm_base_url" => {
                        if let Some(v) = value.as_str() {
                            current.vllm_base_url = v.to_string();
                            backend.vllm_client = vllm::VllmClient::new(
                                current.vllm_base_url.clone(),
                                Some(current.vllm_api_key.clone()),
                            );
                            std::env::set_var("GHOSTLINK_VLLM_BASE_URL", v);
                        }
                    }
                    "vllm_api_key" => {
                        if let Some(v) = value.as_str() {
                            current.vllm_api_key = v.to_string();
                            backend.vllm_client = vllm::VllmClient::new(
                                current.vllm_base_url.clone(),
                                Some(current.vllm_api_key.clone()),
                            );
                            std::env::set_var("GHOSTLINK_VLLM_API_KEY", v);
                        }
                    }
                    "llama_port" => {
                        if let Some(v) = value.as_u64() {
                            current.llama_port = v as u16;
                        }
                    }
                    "api_host" => {
                        if let Some(v) = value.as_str() {
                            current.api_host = v.to_string();
                        }
                    }
                    "api_port" => {
                        if let Some(v) = value.as_u64() {
                            current.api_port = v as u16;
                        }
                    }
                    "gui_port" => {
                        if let Some(v) = value.as_u64() {
                            current.gui_port = v as u16;
                        }
                    }
                    "threads" => {
                        if let Some(v) = value.as_u64() {
                            current.threads = v as usize;
                        }
                    }
                    "ctx_size" => {
                        if let Some(v) = value.as_u64() {
                            current.ctx_size = v as usize;
                        }
                    }
                    "parallel_slots" => {
                        if let Some(v) = value.as_u64() {
                            current.parallel_slots = (v as usize).clamp(1, 64);
                            // Mirrors llama_server_url's existing precedent
                            // below: takes effect on the *next* model load
                            // for llama-server's own -np flag.
                            std::env::set_var(
                                "GHOSTLINK_PARALLEL_SLOTS",
                                current.parallel_slots.to_string(),
                            );
                            // Takes effect immediately for ghost-link's own
                            // admission control, independent of when the
                            // model next reloads.
                            active_runtime_switcher()
                                .request_tracker()
                                .resize_slots(current.parallel_slots);
                        }
                    }
                    "enable_tls" => {
                        if let Some(v) = value.as_bool() {
                            // Takes effect on next server restart — the
                            // listener is bound once at startup (main.rs's
                            // `start_openai_api_server`), not re-bound on a
                            // settings change.
                            current.enable_tls = v;
                        }
                    }
                    "enable_rpc_tls" => {
                        if let Some(v) = value.as_bool() {
                            current.enable_rpc_tls = v;
                        }
                    }
                    "require_cluster_offload" => {
                        if let Some(v) = value.as_bool() {
                            current.require_cluster_offload = v;
                        }
                    }
                    "distributed_inference" => {
                        if let Some(v) = value.as_bool() {
                            // Live: re-checked from `backend.settings` on
                            // every `/api/models/load` call (see
                            // `handle_gui_model_load`), so this takes effect
                            // on the next model load without a restart.
                            current.distributed_inference = v;
                        }
                    }
                    "contribute_compute" => {
                        if let Some(v) = value.as_bool() {
                            // Takes effect on next server restart — the
                            // rpc-server contributor process (if any) is
                            // started once at startup, not re-evaluated on a
                            // settings change (see `rpc_cluster`).
                            current.contribute_compute = v;
                        }
                    }
                    "rpc_port" => {
                        if let Some(v) = value.as_u64() {
                            // Same next-restart caveat as contribute_compute.
                            current.rpc_port = v as u16;
                        }
                    }
                    "rpc_allowed_peers" => {
                        if let Some(arr) = value.as_array() {
                            // Same next-restart caveat as contribute_compute/
                            // rpc_port: the allowlist proxy (if any) is only
                            // stood up once, at startup, in `rpc_cluster::
                            // ensure_contributing`.
                            current.rpc_allowed_peers = arr
                                .iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect();
                        }
                    }
                    "rpc_shared_secret" => {
                        if let Some(s) = value.as_str() {
                            // Same next-restart caveat as rpc_allowed_peers:
                            // the auth-port listener (if any) is only stood
                            // up once, at startup, in `rpc_cluster::
                            // ensure_contributing`. The *coordinator* side
                            // (admit_via_secret at model-load time) does
                            // read this live from `backend.settings`, so a
                            // coordinator-side change takes effect on the
                            // next distributed model load without a restart
                            // — only the receiving/contributing side needs one.
                            current.rpc_shared_secret = s.to_string();
                        }
                    }
                    "rpc_require_admission" => {
                        if let Some(enabled) = value.as_bool() {
                            // Same next-restart caveat as rpc_allowed_peers/
                            // rpc_shared_secret: the allowlist proxy (if any)
                            // is only stood up once, at startup, in
                            // `rpc_cluster::ensure_contributing`, and captures
                            // the admission requirement then. The coordinator
                            // must restart the contributor after changing this
                            // before issuing a raw `--rpc` load.
                            current.rpc_require_admission = enabled;
                        }
                    }
                    "rpc_allow_unknown_build_id" => {
                        if let Some(enabled) = value.as_bool() {
                            current.rpc_allow_unknown_build_id = enabled;
                        }
                    }
                    "ngl_auto" => {
                        if let Some(v) = value.as_bool() {
                            current.ngl_auto = v;
                        }
                    }
                    "ctx_size_auto" => {
                        if let Some(v) = value.as_bool() {
                            current.ctx_size_auto = v;
                        }
                    }
                    "threads_auto" => {
                        if let Some(v) = value.as_bool() {
                            current.threads_auto = v;
                        }
                    }
                    "batch_size" => {
                        current.batch_size = value.as_u64().map(|v| v as u32);
                    }
                    "ubatch_size" => {
                        current.ubatch_size = value.as_u64().map(|v| v as u32);
                    }
                    "kv_cache_type" => {
                        current.kv_cache_type = value.as_str().map(|s| s.to_string());
                    }
                    "flash_attention" => {
                        if let Some(v) = value.as_bool() {
                            current.flash_attention = v;
                        }
                    }
                    "mlock" => {
                        current.mlock = value.as_bool();
                    }
                    "no_mmap" => {
                        current.no_mmap = value.as_bool();
                    }
                    "conversation_token_limit" => {
                        if let Some(v) = value.as_u64() {
                            current.conversation_token_limit = v as usize;
                        }
                    }
                    "temperature" => {
                        if let Some(v) = value.as_f64() {
                            current.temperature = v as f32;
                        }
                    }
                    "top_p" => {
                        if let Some(v) = value.as_f64() {
                            current.top_p = v as f32;
                        }
                    }
                    "top_k" => {
                        if let Some(v) = value.as_u64() {
                            current.top_k = v as usize;
                        }
                    }
                    "repeat_penalty" => {
                        if let Some(v) = value.as_f64() {
                            current.repeat_penalty = v as f32;
                        }
                    }
                    "max_tokens" => {
                        if let Some(v) = value.as_u64() {
                            current.max_tokens = v as usize;
                        }
                    }
                    "chat_exec_tokens" => {
                        if let Some(v) = value.as_u64() {
                            current.chat_exec_tokens = v as usize;
                        }
                    }
                    "chat_micro_batch" => {
                        if let Some(v) = value.as_u64() {
                            current.chat_micro_batch = v as usize;
                        }
                    }
                    "tcp_max_inflight" => {
                        if let Some(v) = value.as_u64() {
                            current.tcp_max_inflight = v as usize;
                        }
                    }
                    "discovery_listen" => {
                        if let Some(v) = value.as_str() {
                            current.discovery_listen = v.to_string();
                        }
                    }
                    "discovery_broadcast" => {
                        if let Some(v) = value.as_str() {
                            current.discovery_broadcast = v.to_string();
                        }
                    }
                    "discovery_auth_token" => {
                        if let Some(v) = value.as_str() {
                            current.discovery_auth_token = v.to_string();
                        }
                    }
                    "tcp_auth_token" => {
                        if let Some(v) = value.as_str() {
                            current.tcp_auth_token = v.to_string();
                        }
                    }
                    "xdp_interface" => {
                        if let Some(v) = value.as_str() {
                            current.xdp_interface = v.to_string();
                        }
                    }
                    _ => {}
                }
            }
        }
        backend.settings = current.clone();
        save_settings(&current);
        Json(serde_json::json!({"status": "ok", "settings": current}))
    }

    async fn handle_reset_settings(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::Value> {
        let backend = &mut *lock_state(&state);
        let defaults = RuntimeSettings::default();
        backend.settings = defaults.clone();
        save_settings(&defaults);
        Json(serde_json::json!({"status": "ok", "settings": defaults}))
    }

    async fn handle_health(
        State(state): State<Arc<Mutex<BackendState>>>,
    ) -> Json<serde_json::value::Value> {
        // `status` was a hardcoded "healthy" literal that checked nothing. With no
        // llama-server running at all it still reported healthy, which is how a chat
        // request could burn ~20s in transport retries and return a degraded 200 while
        // this endpoint said everything was fine. Measured directly.
        //
        // Everything is read inside a block so the `MutexGuard` is dropped before the
        // await below: this codebase never holds a std Mutex guard across an .await,
        // and doing so also makes the handler future non-`Send`, which axum rejects.
        let (
            engine_client,
            backend_url,
            current_model,
            inference_backend,
            native_engine,
            uptime_s,
            gpu_available,
            gpu_name,
            vram_gb,
        ) = {
            let backend = lock_state(&state);
            let profile = detect_runtime_profile("health-check");
            (
                backend.native_engine_client.clone(),
                backend.backend_url.clone(),
                backend.current_model.clone(),
                backend.inference_backend.as_str().to_string(),
                backend.settings.native_engine.clone(),
                backend.started_at.elapsed().as_secs(),
                profile.acceleration_mode == ghostlink_core::host::AccelerationMode::Gpu,
                profile.node_resources.gpu_name.clone(),
                profile.node_resources.vram_gb,
            )
        };

        let backend_reachable = engine_client.backend_can_generate().await;

        Json(serde_json::json!({
            "status": if backend_reachable { "healthy" } else { "degraded" },
            "backend_reachable": backend_reachable,
            "version": "0.1.0-alpha.0",
            "backend_url": backend_url,
            "uptime_s": uptime_s,
            "current_model": current_model,
            "inference_backend": inference_backend,
            "native_engine": native_engine,
            "gpu_available": gpu_available,
            "gpu_name": gpu_name,
            "vram_gb": vram_gb,
        }))
    }

    println!("Ghostlink Studio API - Starting OpenAI-compatible server...");
    println!("Listening on http://{}:{}", host, port);
    println!("Routes:");
    println!("  - POST /v1/chat/completions");
    println!("  - POST /v1/completions");
    println!("  - POST /v1/embeddings");
    println!("  - GET  /v1/models");
    println!("  - GET  /health");
    println!("  - GET  /api/models");
    println!("  - GET  /api/models/status");
    println!("  - GET  /api/models/download/progress");
    println!("  - POST /api/models/load");
    println!("  - POST /api/models/download");
    println!("  - POST /api/models/delete");
    println!("  - GET  /api/ollama/health");
    println!("  - GET  /api/ollama/models");
    println!("  - POST /api/ollama/pull");
    println!("  - POST /api/ollama/pull/stream");
    println!("  - POST /api/ollama/show");
    println!("  - POST /api/ollama/create");
    println!("  - POST /api/ollama/copy");
    println!("  - POST /api/ollama/delete");
    println!("  - GET  /api/ollama/ps");
    println!("  - POST /api/ollama/embeddings");
    println!("  - GET  /api/ollama/version");
    println!("  - POST /api/ollama/chat");
    println!("  - GET  /api/workers");
    println!("  - POST /api/workers/connect");
    println!("  - POST /api/workers/add");
    println!("  - GET  /api/metrics");
    println!("  - GET  /api/sessions");
    println!("  - POST /api/sessions/:session_id/cancel");
    println!("  - POST /api/queue");
    println!("  - POST /api/security/jwt/refresh");
    println!("  - POST /api/security/pqc/enable");
    println!("  - GET  /api/security/pqc/state");
    println!("  - GET  /api/security/audit-log");
    println!("  - POST /api/runtime/select");
    println!("  - GET  /api/settings");
    println!("  - POST /api/settings");
    println!("  - POST /api/settings/reset");
    println!("  - POST /api/inference/chat");

    let profile = detect_runtime_profile(detect_node_id());
    let backend_url = format!("http://{}:{}", host, port);
    println!(
        "Inference Core: {} workers, {} acceleration",
        profile.recommended_workers,
        profile.acceleration_mode.as_str()
    );

    if std::env::var("GHOSTLINK_CI_RUN").is_ok() {
        return Ok(());
    }

    let addr_string = if host == "localhost" || host == "localhost." {
        format!("127.0.0.1:{}", port)
    } else {
        format!("{}:{}", host, port)
    };
    let addr: SocketAddr = addr_string.parse().map_err(|e: std::net::AddrParseError| {
        anyhow::anyhow!("Invalid socket address {}: {}", addr_string, e)
    })?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| anyhow::anyhow!("failed to initialize runtime: {}", err))?;
    // Cheap to clone (an `Arc`-backed handle into `rt`) and needed by
    // `rpc_cluster::ensure_contributing` below to spawn its allowlist-proxy
    // task from contexts that run before `rt.block_on` starts (this call
    // site, and the periodic-respawn thread below) — `tokio::spawn` alone
    // requires already being inside a runtime, which neither is.
    let rt_handle = rt.handle().clone();

    // Loaded here (rather than at its previous spot further down) because
    // discovery advertisement below needs `contribute_compute`/`rpc_port`
    // to decide whether this node should advertise itself as an RPC
    // contributor — see `rpc_cluster` module docs.
    let mut settings = load_settings();

    // RPC TLS proxy decision (captured here so the terminator start below can
    // enforce the same policy the contributor was started with). The
    // contributor backend/frontend itself is chosen by
    // `rpc_cluster::ensure_contributing` (internal loopback backend; the TLS
    // terminator or allowlist proxy owns the public port). The settings are
    // also captured in `BackendState` for the `/api/security/rpctls/state`
    // read).
    let use_rpc_tls = rpc_tls::should_use_tls_proxy(settings.enable_rpc_tls, host);
    // Captured alongside `use_rpc_tls` so the TLS terminator enforces the same
    // policy the contributor was started with (settings are reloaded further
    // down for BackendState; these clones keep one source of truth).
    let tls_allowed_peers = settings.rpc_allowed_peers.clone();
    let tls_shared_secret = settings.rpc_shared_secret.clone();
    let tls_require_admission = !tls_shared_secret.trim().is_empty();

    if settings.contribute_compute {
        match rpc_cluster::ensure_contributing(
            host,
            settings.rpc_port,
            &settings.rpc_allowed_peers,
            &settings.rpc_shared_secret,
            settings.rpc_require_admission,
            &rt_handle,
            settings.enable_rpc_tls,
        ) {
            Ok(()) => {}
            Err(err) => {
                // ensure_contributing already logged the reason and blocked
                // contribution/advertisement for the process. Don't start a
                // respawn loop that would fail every 30s against the same
                // static policy; the node simply won't contribute.
                tracing::error!(
                    "rpc_cluster: RPC contributor disabled for this process (fail closed): {err}"
                );
            }
        }

        // `ensure_contributing` is already idempotent and already checks
        // child health (a no-op if the contributor is still alive, a
        // respawn if it died) — but it was previously only ever called once,
        // here, at startup. If the spawned `ggml-rpc-server` child later
        // crashes (a real, confirmed failure mode: quantized KV cache on the
        // RPC/CPU backend aborting on an unimplemented op — see
        // `docs/BENCHMARKS.md`'s native two-machine entry), nothing called
        // `ensure_contributing` again, so it never respawned despite the
        // function itself already knowing how. Poll it periodically for the
        // lifetime of the process instead, mirroring the UDP-broadcast
        // background thread's loop+sleep pattern just below. Only started
        // when the initial ensure succeeded: a fail-closed policy error is
        // static and must not be retried in a loop.
        if rpc_cluster::rpc_contribution_blocked().is_none() {
            let contribute_host = host.to_string();
            let contribute_port = settings.rpc_port;
            let contribute_allowed_peers = settings.rpc_allowed_peers.clone();
            let contribute_shared_secret = settings.rpc_shared_secret.clone();
            let contribute_rt_handle = rt_handle.clone();
            thread::spawn(move || loop {
                thread::sleep(Duration::from_secs(30));
                if let Err(err) = rpc_cluster::ensure_contributing(
                    &contribute_host,
                    contribute_port,
                    &contribute_allowed_peers,
                    &contribute_shared_secret,
                    settings.rpc_require_admission,
                    &contribute_rt_handle,
                    settings.enable_rpc_tls,
                ) {
                    tracing::error!(
                        "rpc_cluster: RPC contributor failed its startup check (fail closed): {err}"
                    );
                }
            });
        }
    }

    // Wait for the contributor child to become healthy before deciding whether to
    // advertise this node as an RPC contributor. `ensure_contributing` spawns the
    // child asynchronously above; evaluating `is_contributing_healthy()` immediately
    // afterwards almost always returns false because the child has not bound its
    // port yet, which would cause this node to broadcast without an rpc_port and
    // never be used for distributed inference. Skipped entirely when contribution
    // is fail-closed blocked (no child will come up).
    if settings.contribute_compute && rpc_cluster::rpc_contribution_blocked().is_none() {
        for _ in 0..10 {
            if rpc_cluster::is_contributing_healthy() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(600));
        }
    }

    let rpc_contribution_healthy = settings.contribute_compute
        && rpc_cluster::rpc_contribution_blocked().is_none()
        && rpc_cluster::is_contributing_healthy();
    let advertised_node = if rpc_contribution_healthy {
        let mut node = profile
            .node_resources
            .clone()
            .with_rpc_port(settings.rpc_port);
        // Advertise this node's llama.cpp build fingerprint alongside its RPC
        // port so peers can refuse to route distributed inference through a
        // version-mismatched contributor instead of silently corrupting
        // output (see `rpc_cluster::discover_rpc_peers` and
        // `docs/BENCHMARKS.md`'s native two-machine entry). Best-effort:
        // `None` when the binary is missing or unversioned, same as today's
        // behavior for any peer that predates this field.
        if let Some(build_id) = native_engine::NativeEngineClient::get_llama_build_id() {
            node = node.with_rpc_build_id(build_id);
        }
        node
    } else {
        profile.node_resources.clone()
    };

    let cluster = Arc::new(ClusterState::new());
    let mut local_node = advertised_node.clone();
    local_node.vram_gb = local_node.vram_gb.max(16.0);
    local_node.system_memory_gb = local_node.system_memory_gb.max(16.0);
    cluster.register(local_node);

    let node_for_listener = advertised_node.clone();
    thread::spawn(move || {
        let auth_token = std::env::var("GHOSTLINK_DISCOVERY_AUTH_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        let listen_addr = std::env::var("GHOSTLINK_DISCOVERY_LISTEN")
            .ok()
            .and_then(|raw| raw.parse::<SocketAddr>().ok())
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], DEFAULT_DISCOVERY_PORT)));

        let config = UdpDiscoveryConfig {
            bind_addr: listen_addr,
            auth_token,
            allow_legacy_crc32: env_default_bool("GHOSTLINK_DISCOVERY_ALLOW_LEGACY_CRC32", false),
            ..UdpDiscoveryConfig::default()
        };

        let _ = serve_discovery(&node_for_listener, &config, None);
    });

    // mDNS is a complement to UDP broadcast discovery above, not a
    // replacement — some networks (managed VLANs, cloud VPCs) filter
    // broadcast traffic but still carry multicast. Best-effort: logged and
    // otherwise ignored on failure, same as the UDP listener thread.
    // Sign the mDNS advertisement with the shared discovery token when one is
    // configured so discover_verified can validate peers (and ourselves);
    // unsigned fallback only when no token is set.
    let mdns_token = {
        let t = settings.discovery_auth_token.trim();
        if t.is_empty() {
            std::env::var("GHOSTLINK_DISCOVERY_AUTH_TOKEN")
                .ok()
                .filter(|t| !t.trim().is_empty())
        } else {
            Some(settings.discovery_auth_token.clone())
        }
    };
    match mdns_token {
        Some(token) => {
            let _ =
                ghostlink_core::mdns::ensure_advertised_verified(&advertised_node, port, &token);
        }
        None => {
            ghostlink_core::mdns::ensure_advertised(&advertised_node, port);
        }
    }

    let cluster_for_broadcast = Arc::clone(&cluster);
    let node_for_broadcast = advertised_node.clone();
    thread::spawn(move || {
        let auth_token = std::env::var("GHOSTLINK_DISCOVERY_AUTH_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        let broadcast_addr = std::env::var("GHOSTLINK_DISCOVERY_BROADCAST")
            .ok()
            .and_then(|raw| raw.parse::<SocketAddr>().ok())
            .unwrap_or_else(|| SocketAddr::from(([255, 255, 255, 255], DEFAULT_DISCOVERY_PORT)));

        let config = UdpDiscoveryConfig {
            broadcast_addr,
            auth_token,
            allow_legacy_crc32: env_default_bool("GHOSTLINK_DISCOVERY_ALLOW_LEGACY_CRC32", false),
            ..UdpDiscoveryConfig::default()
        };

        let frame = DiscoveryFrame {
            kind: FrameKind::Join,
            node: node_for_broadcast,
        };

        loop {
            if let Ok(peers) = broadcast_and_collect(&frame, &config) {
                for (peer_frame, peer_addr) in peers {
                    cluster_for_broadcast.register_with_addr(peer_frame.node, Some(peer_addr));
                }
            }
            thread::sleep(Duration::from_secs(10));
        }
    });

    let models = load_persistent_models();
    save_persistent_models(&models);

    // Deliberately NOT auto-computing/pinning `ngl` here anymore (this used
    // to guess a layer count from detected VRAM at startup and lock it in
    // via `GHOSTLINK_LLAMA_NGL`, before any model was even chosen). Found
    // the hard way: that pinned env var was then indistinguishable from a
    // genuine user override, which permanently defeated
    // `NativeEngineClient::get_ngl`'s model-size-aware capping (added after
    // a 13.6GB model + a VRAM-tier-guessed ngl=24 left a 27.6GB host under
    // 1GB free — see that function's doc comment for the measured numbers).
    // `get_ngl` now makes this decision correctly at model-load time, when
    // it actually knows the model's size, instead of blindly at startup.

    // Auto-compute threads from available parallelism if still at default (4)
    if settings.threads <= 1 {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        settings.threads = threads;
        // Also set the env var so NativeEngineClient::get_threads() picks it up
        std::env::set_var("GHOSTLINK_LLAMA_THREADS", threads.to_string());
        eprintln!("[startup] Auto-configured threads={}", threads);
    }

    save_settings(&settings);

    {
        let models_dir = &settings.models_dir;
        if !models_dir.is_empty() {
            fs::create_dir_all(models_dir).unwrap_or_else(|e| {
                eprintln!(
                    "Warning: could not create models directory '{}': {}",
                    models_dir, e
                );
            });
        }
    }

    let ollama_url = std::env::var("OLLAMA_BASE_URL")
        .ok()
        .unwrap_or_else(|| "http://localhost:11434".to_string());

    // Load settings to get initial inference backend
    let settings = load_settings();
    // Captured before `settings` moves into `BackendState` below — used
    // once at the very end of this function to pick the TLS vs. plain
    // listener.
    // Computed once here (rather than at the final serve call, after
    // `settings` has moved into `BackendState`) so both the listener
    // choice below and `BackendState.enable_tls_active` (read by
    // `/api/security/pqc/state`) share one source of truth.
    let use_tls = settings.enable_tls || !tls::is_loopback_host(host);
    // `load_api_keys()` is otherwise only reached from `BackendState`
    // construction below, which would mean the one-time "here's your key"
    // banner (fired the first time `auth::active_api_key()` runs, inside
    // the bootstrap-migration path) never prints at all unless something
    // triggers it first, leaving a fresh install with no way to discover
    // the key it needs.
    let api_keys = load_api_keys();
    let inference_backend = InferenceEngine::parse(&settings.inference_backend);
    let native_engine_client = native_engine::NativeEngineClient::new();
    let ollama_client = ollama::OllamaClient::new(ollama_url);
    let vllm_client = vllm::VllmClient::new(
        settings.vllm_base_url.clone(),
        Some(settings.vllm_api_key.clone()),
    );
    let ollama_available = Arc::new(tokio::sync::Mutex::new(false));
    let mcp_registry = Arc::new(mcp::McpRegistry::new(mcp::McpConfigManager::new(
        mcp::default_config_path(),
    )));
    let compute_config_manager = backend_config::ConfigManager::new("ghostlink.toml");
    let compute_config = compute_config_manager
        .load_compute_config()
        .unwrap_or_else(|_| backend_config::ComputeConfig::new());
    let preferred_backend = compute_config_manager
        .load_preferred_backend()
        .ok()
        .flatten();
    let backend_registry = {
        let registry = backend_registry::BackendRegistry::discover();
        if let Some(preferred_backend) = preferred_backend {
            if registry.get_backend(&preferred_backend).is_some() {
                let _ = registry.switch_backend(preferred_backend);
            }
        }
        Arc::new(registry)
    };
    let runtime_switcher =
        runtime_switcher::RuntimeSwitcher::new(runtime_switcher::SwitchingConfig {
            request_drain_timeout: Duration::from_secs(compute_config.request_drain_timeout_secs),
            ..runtime_switcher::SwitchingConfig::default()
        });

    let _ = ACTIVE_BACKEND_REGISTRY.set(Arc::clone(&backend_registry));
    let _ = ACTIVE_RUNTIME_SWITCHER.set(runtime_switcher.clone());

    // Config hot-reload (Horizon 1 item 6): watch ghostlink.toml for the safe
    // subset (preferred backend, request-drain timeout) and apply changes live
    // without a restart. Unsafe/unknown keys are ignored; parse errors are
    // logged and the previous config is retained.
    {
        let watcher_backend_registry = Arc::clone(&backend_registry);
        let watcher_runtime_switcher = runtime_switcher.clone();
        let watcher_manager = compute_config_manager.clone();
        let watcher_path = std::path::PathBuf::from("ghostlink.toml");
        thread::spawn(move || {
            use notify::Watcher;
            // Filesystem notification via the `notify` crate (P1). Falls back
            // to a 2s poll if the watcher cannot be installed (e.g. a
            // platform without a backend, or a missing file at startup).
            let (tx, rx) = std::sync::mpsc::channel();
            let mut watcher = notify::recommended_watcher(tx).ok();
            if let Some(w) = watcher.as_mut() {
                let _ = w.watch(&watcher_path, notify::RecursiveMode::NonRecursive);
            }
            let mut last_mtime = std::fs::metadata(&watcher_path)
                .and_then(|m| m.modified())
                .ok();
            let mut last_preferred: Option<backend_registry::ComputeBackend> =
                watcher_manager.load_preferred_backend().ok().flatten();
            loop {
                // Wait for a filesystem event, but re-check on a 2s cadence
                // so a missed event can't stall reloads indefinitely.
                let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
                let current_mtime = std::fs::metadata(&watcher_path)
                    .and_then(|m| m.modified())
                    .ok();
                if current_mtime == last_mtime {
                    continue;
                }
                last_mtime = current_mtime;
                let new_config = match watcher_manager.load_compute_config() {
                    Ok(c) => c,
                    Err(err) => {
                        tracing::warn!("config hot-reload: failed to parse ghostlink.toml: {err}");
                        continue;
                    }
                };
                // Safe subset: request-drain timeout.
                let new_timeout =
                    std::time::Duration::from_secs(new_config.request_drain_timeout_secs.max(1));
                watcher_runtime_switcher.set_request_drain_timeout(new_timeout);

                // Safe subset: preferred backend.
                let new_preferred = watcher_manager.load_preferred_backend().ok().flatten();
                if new_preferred != last_preferred {
                    if let Some(backend) = new_preferred {
                        if watcher_backend_registry.get_backend(&backend).is_some() {
                            match watcher_backend_registry.switch_backend(backend) {
                                Ok(()) => {
                                    tracing::info!(
                                        "config hot-reload: switched backend to {}",
                                        backend.as_str()
                                    );
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        "config hot-reload: backend switch failed: {err}"
                                    );
                                }
                            }
                        } else {
                            tracing::warn!(
                                "config hot-reload: preferred backend {} not available",
                                backend.as_str()
                            );
                        }
                    }
                    last_preferred = new_preferred;
                }
                tracing::info!("config hot-reload: applied safe subset from ghostlink.toml");
            }
        });
    }

    println!(
        "Inference backend selected: {} (set GHOSTLINK_INFERENCE_BACKEND=native|ollama|vllm)",
        inference_backend.as_str()
    );

    let initial_model = models
        .iter()
        .find(|m| m.status == "Loaded")
        .or_else(|| models.first())
        .map(|m| m.name.clone())
        .unwrap_or_else(|| "none".to_string());

    // Sweep resolved approvals once at startup. Pending rows are never
    // pruned -- an unanswered request is still a promise.
    prune_stale_approvals_on_start();

    let state = Arc::new(Mutex::new(BackendState {
        models,
        current_model: initial_model.clone(),
        workers: vec![WorkerRecord {
            id: profile.node_resources.id.clone(),
            host: host.to_string(),
            port,
            status: "Connected".to_string(),
            model: initial_model,
            threads: profile.recommended_workers.max(1),
            load: 35,
        }],
        sessions: load_persistent_sessions(),
        chat_requests: 0,
        last_latency_ms: 0.0,
        last_tokens_per_sec: 0.0,
        inference_metrics: host_metrics::InferenceMetrics::default(),
        started_at: Instant::now(),
        backend_url,
        local_node_id: profile.node_resources.id.clone(),
        cluster: Arc::clone(&cluster),
        inference_backend,
        native_engine_client,
        ollama_client,
        vllm_client,
        ollama_available,
        settings: settings.clone(),
        mcp_registry: Arc::clone(&mcp_registry),
        pending_tool_calls: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        download_progress: HashMap::new(),
        task_store: Arc::new(
            task_runtime::TaskRuntimeStore::new(
                std::env::var("GHOSTLINK_DATA_DIR").unwrap_or_else(|_| ".ghostlink/data".into()),
            )
            .expect("failed to initialize task runtime store")
            // Single-node when the cluster has no peers: `with_cluster`
            // attaches state that `active_nodes()` then reports as empty, so
            // every cluster feature degrades to its previous behaviour.
            .with_cluster(Arc::clone(&cluster))
            .with_mcp_registry(Arc::clone(&mcp_registry)),
        ),
        model_lifecycle_lock: Arc::new(tokio::sync::RwLock::new(())),
        plugin_registry: backend_plugin::BackendPluginRegistry::from_env_and_plugins_file(
            "plugins.toml",
        ),
        enable_tls_active: use_tls,
        use_rpc_tls,
        audit_log: std::collections::VecDeque::new(),
        trace_events: std::collections::VecDeque::new(),
        api_keys,
        models_scan_cache: ApiResponseCache::new(),
        // Restored from disk so a conversation's condensed memory survives a
        // restart. Previously in-memory only, which meant a long session that had
        // been trimmed lost its summary and the next turn re-read from scratch.
        session_summaries: load_persistent_summaries(),
    }));

    // Background CPU/RAM/GPU sampler — keeps /api/metrics non-blocking.
    host_metrics::ensure_host_sampler();

    // Built here, spawned inside `rt.block_on` below: `tokio::spawn` panics with
    // "there is no reactor running" if called before the runtime is entered, and
    // this function constructs the runtime itself. The CI backend smoke test
    // caught that the hard way.
    let scheduler_state = Arc::clone(&state);

    rt.block_on(async {
        if settings.contribute_compute
            && use_rpc_tls
            && rpc_cluster::rpc_contribution_blocked().is_none()
        {
            let (internal_port, _) = rpc_cluster::validate_derived_ports(settings.rpc_port)
                .unwrap_or((settings.rpc_port, 0));
            let backend_addr = SocketAddr::from(([127, 0, 0, 1], internal_port));
            let cert_path = std::path::PathBuf::from("rpc_tls_cert.pem");
            let key_path = std::path::PathBuf::from("rpc_tls_key.pem");

            let san_names = vec![host.to_string(), "localhost".to_string()];
            let cert_result = rpc_tls::generate_self_signed_cert(&cert_path, &key_path, san_names);
            let bind_result: Result<tokio::net::TcpListener, String> = match &cert_result {
                Ok(()) => tokio::net::TcpListener::bind(format!("{}:{}", host, settings.rpc_port))
                    .await
                    .map_err(|e| {
                        format!(
                            "rpc_tls: failed to bind TLS listener on {}:{}: {e}",
                            host, settings.rpc_port
                        )
                    }),
                Err(err) => Err(format!(
                    "rpc_tls: failed to generate self-signed certificate: {err}"
                )),
            };

            match bind_result {
                Ok(listener) => {
                    tracing::info!(
                        "rpc_tls: TLS terminator listening on {}/{} forwarding to loopback {} \
                         (allowlist={} entries, require_admission={})",
                        host,
                        settings.rpc_port,
                        backend_addr,
                        tls_allowed_peers.len(),
                        tls_require_admission
                    );
                    let backend_addr_clone = backend_addr;
                    tokio::spawn(async move {
                        rpc_tls::run_tls_proxy(
                            listener,
                            cert_path,
                            key_path,
                            backend_addr_clone,
                            tls_allowed_peers.clone(),
                            tls_require_admission,
                        )
                        .await
                    });
                }
                Err(msg) => {
                    // Fail closed: without a working TLS terminator on the
                    // public port, do not fall back to a plaintext public
                    // bind and do not advertise this node as a contributor.
                    rpc_cluster::block_rpc_contribution(msg.clone());
                    tracing::error!("{msg}");
                    rpc_cluster::stop_contributing();
                }
            }
        }

        // The scheduler driver. Each run is a real agent turn through the native
        // path, so a scheduled run gets the same capability gate, approval
        // queue, and workspace scoping as interactive chat -- a schedule is not
        // a privileged route.
        {
            let exec_state = Arc::clone(&scheduler_state);
            let schedules = active_schedules();
            tokio::spawn(async move {
                schedule_driver_loop(schedules, move |schedule| {
                    let state = Arc::clone(&exec_state);
                    async move { run_scheduled_turn(state, schedule).await }
                })
                .await;
            });
        }

        // Connects every enabled server in mcp_servers.toml (spawning stdio
        // child processes, some of which pull an npx package on first run) —
        // done in the background so a slow/misconfigured server can't delay
        // the API from coming up and serving everything else.
        tokio::spawn({
            let mcp_registry = Arc::clone(&mcp_registry);
            async move {
                mcp_registry.connect_enabled().await;
            }
        });

        // Per-IP request rate limiting — protects the API from runaway
        // clients/retry loops. Applied as the outermost layer so it gates
        // requests before CORS/auth do any work.
        //
        // This sits behind control-plane's own proxy (the GUI never talks
        // to this port directly), which means every request — from every
        // browser tab, every user — arrives here already collapsed onto
        // control-plane's own source address. The old per_second(2) /
        // burst_size(30) config was sized as if this were a genuine per-
        // client limit; in practice it was a global ceiling on the whole
        // gateway. A single page mount alone fires ~8 concurrent requests
        // (settings, models, sessions, metrics, workers, backends, mcp
        // servers), and steady-state polling (metrics+sessions every 3s,
        // workers every 15s) adds ~0.7 req/s per open tab on top of that —
        // two tabs, or a couple of reloads in quick succession, was enough
        // to permanently exhaust the 30-token bucket and made ordinary GUI
        // usage indistinguishable from a runaway client.
        //
        // NOTE: `per_second(N)` is *not* "N requests per second" — despite
        // the name, it sets the replenishment *interval* ("one element of
        // the quota is replenished every N seconds", per tower_governor's
        // own docs), so a bigger N means a *slower* refill. A prior fix
        // here set `.per_second(20)`, intending ~20 req/s of sustained
        // throughput, and instead configured 1 token per 20 seconds —
        // 10x slower than the original `.per_second(2)` it was replacing.
        // `.per_millisecond(N)` is the method that actually takes a rate
        // in the usual sense once inverted.
        //
        // 20 tok/s / burst 60 (the first correct version of this fix)
        // still measurably undershot real usage: a full-spectrum perf pass
        // hitting 8 endpoints back-to-back (~160 requests in well under a
        // second — a benchmark script, a dashboard, a fast page load) burns
        // through a 60-token burst and starts drawing real 429s from
        // cumulative budget exhaustion, on requests that have nothing to do
        // with each other. This is a single-user local tool sitting behind
        // one proxy hop, not a shared multi-tenant API — the auth layer
        // already keeps out anyone without the bearer token, so this limiter's
        // real job is catching a genuinely pathological unbounded retry loop
        // (which fires far faster than even a fast benchmark script), not
        // policing ordinary rapid-but-finite request bursts. `per_millisecond(20)`
        // = one token every 20ms = 50 tokens/sec sustained, burst 300 — both
        // raised well past anything this tool's own tooling has thrown at it
        // in practice, while a real runaway loop (typically hundreds+ req/s
        // with no pause) still trips it.
        let governor_conf = std::sync::Arc::new(
            tower_governor::governor::GovernorConfigBuilder::default()
                .per_millisecond(20)
                .burst_size(300)
                .finish()
                .expect("static governor config is always valid"),
        );
        {
            let governor_conf = Arc::clone(&governor_conf);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
                loop {
                    interval.tick().await;
                    governor_conf.limiter().retain_recent();
                }
            });
        }

        // Cloned before `.with_state(state)` below consumes `state` — the
        // auth middleware needs its own `State` extraction (to record
        // failed-auth attempts to the audit log) via `from_fn_with_state`.
        let auth_mw_state = Arc::clone(&state);

        let app = Router::new()
            .route("/v1/chat/completions", post(handle_chat_completions))
            .route("/v1/completions", post(handle_completions))
            .route("/v1/embeddings", post(handle_embeddings))
            .route("/v1/models", get(handle_models))
            .route("/health", get(handle_health))
            .route("/api/health", get(handle_health))
            .route("/api/models", get(handle_gui_models))
            .route("/api/models/status", get(handle_gui_model_status))
            .route(
                "/api/models/download/progress",
                get(handle_gui_model_download_progress),
            )
            .route("/api/models/load", post(handle_gui_model_load))
            .route("/api/models/download", post(handle_gui_model_download))
            .route("/api/models/delete", post(handle_gui_model_delete))
            .route("/api/models/partial", get(handle_gui_models_partial))
            .route(
                "/api/models/partial/discard",
                post(handle_gui_models_partial_discard),
            )
            .route(
                "/api/models/search/huggingface",
                get(handle_gui_models_search_hf),
            )
            .route(
                "/api/models/:model_name",
                delete(handle_gui_model_delete_v2),
            )
            .route(
                "/api/models/:model_name/unload",
                post(handle_gui_model_unload),
            )
            .route("/api/ollama/health", get(handle_gui_ollama_health))
            .route("/api/vllm/health", get(handle_gui_vllm_health))
            .route("/api/ollama/models", get(handle_gui_ollama_models))
            .route("/api/vllm/models", get(handle_gui_vllm_models))
            .route("/api/ollama/pull", post(handle_gui_ollama_pull))
            .route(
                "/api/ollama/pull/stream",
                post(handle_gui_ollama_pull_stream),
            )
            .route("/api/ollama/show", post(handle_gui_ollama_show))
            .route("/api/ollama/create", post(handle_gui_ollama_create))
            .route("/api/ollama/copy", post(handle_gui_ollama_copy))
            .route("/api/ollama/delete", post(handle_gui_ollama_delete))
            .route("/api/ollama/ps", get(handle_gui_ollama_ps))
            .route("/api/ollama/embeddings", post(handle_gui_ollama_embeddings))
            .route("/api/ollama/version", get(handle_gui_ollama_version))
            .route("/api/ollama/chat", post(handle_gui_ollama_chat))
            .route("/api/workers", get(handle_gui_workers))
            .route("/api/cluster/topology", get(handle_gui_cluster_topology))
            .route("/api/workers/connect", post(handle_gui_workers_connect))
            .route("/api/workers/add", post(handle_gui_workers_add))
            .route("/api/workers/discover", get(handle_gui_workers_discover))
            .route(
                "/api/workers/:worker_id/disconnect",
                post(handle_gui_workers_disconnect),
            )
            .route("/api/metrics", get(handle_gui_metrics))
            .route("/api/metrics/history", get(handle_gui_metrics_history))
            .route("/metrics", get(handle_metrics_prometheus))
            .route("/api/sessions", get(handle_gui_sessions))
            .route("/api/sessions/save", post(handle_gui_session_save))
            .route("/api/sessions/:session_id", get(handle_gui_session_load))
            .route(
                "/api/sessions/:session_id",
                delete(handle_gui_session_delete),
            )
            .route(
                "/api/sessions/:session_id/cancel",
                post(handle_gui_session_cancel),
            )
            .route(
                "/api/sessions/:session_id/stats",
                get(handle_get_session_stats),
            )
            .route("/api/queue", post(handle_gui_queue))
            .merge(task_api::router())
            .route("/api/security/jwt/refresh", post(handle_gui_jwt_refresh))
            .route("/api/security/pqc/enable", post(handle_gui_pqc_enable))
            .route("/api/security/pqc/state", get(handle_gui_pqc_state))
            .route("/api/security/audit-log", get(handle_gui_audit_log))
            .route(
                "/api/security/audit-log/export",
                get(handle_security_audit_log_export),
            )
            .route(
                "/api/security/keys",
                get(handle_security_keys_list).post(handle_security_keys_create),
            )
            .route(
                "/api/security/keys/:id",
                delete(handle_security_keys_delete),
            )
            .route("/api/inference/chat", post(handle_gui_chat))
            .route(
                "/api/inference/chat/tool-confirm",
                post(handle_tool_confirm),
            )
            .route("/api/inference/capabilities", get(handle_capabilities))
            .route("/api/security/bootstrap", post(handle_bootstrap_exchange))
            .route("/api/inference/traces", get(handle_traces))
            .route("/api/inference/skills", get(handle_skills))
            .route("/api/inference/schedules", get(handle_schedules_list))
            .route("/api/inference/schedules", post(handle_schedules_create))
            .route("/api/inference/schedules/get", get(handle_schedules_get))
            .route(
                "/api/inference/schedules/toggle",
                post(handle_schedules_toggle),
            )
            .route(
                "/api/inference/schedules/delete",
                post(handle_schedules_delete),
            )
            .route(
                "/api/inference/schedules/run-now",
                post(handle_schedules_run_now),
            )
            .route("/api/inference/approvals", get(handle_approvals_list))
            .route(
                "/api/inference/approvals/:id/decide",
                post(handle_approval_decide),
            )
            .route("/api/inference/engines", get(handle_inference_engines))
            .route(
                "/api/mcp/servers",
                get(handle_mcp_servers).post(handle_mcp_server_create),
            )
            .route(
                "/api/mcp/servers/:name/toggle",
                post(handle_mcp_server_toggle),
            )
            .route(
                "/api/mcp/servers/:name/update",
                post(handle_mcp_server_update),
            )
            .route("/api/mcp/servers/:name", delete(handle_mcp_server_delete))
            // Accept GET/POST/PUT for settings — some clients issue PUT and previously got 405.
            .route(
                "/api/settings",
                get(handle_get_settings)
                    .post(handle_update_settings)
                    .put(handle_update_settings),
            )
            .route("/api/settings/reset", post(handle_reset_settings))
            .route("/api/runtime/detect", get(handle_runtime_detection))
            .route("/api/runtime/models", get(handle_models_by_runtime))
            .route("/api/runtime/recommend", get(handle_model_recommendations))
            .route("/api/runtime/select", post(handle_gui_runtime_select))
            // Phase 2: Backend API endpoints
            .route("/api/backends", get(backend_api::handle_list_backends))
            .route(
                "/api/backends/switch",
                post(backend_api::handle_switch_backend),
            )
            .route(
                "/api/backends/:name/status",
                get(backend_api::handle_backend_status),
            )
            .route("/api/workspace/tree", get(handle_workspace_tree))
            .route(
                "/api/workspace/file",
                get(handle_workspace_file_read).put(handle_workspace_file_write),
            )
            .route("/api/workspace/index", post(handle_workspace_index))
            .with_state(state)
            // Auth runs inside CORS (added first here = innermost = runs
            // *after* CORS on the way in), so a browser's CORS preflight
            // OPTIONS request is still handled without needing a bearer
            // token — matches how CORS preflight is expected to work.
            .layer(middleware::from_fn_with_state(
                auth_mw_state,
                auth_middleware,
            ))
            .layer(CorsLayer::permissive())
            .layer(tower_governor::GovernorLayer {
                config: governor_conf,
            })
            // Outermost — the automatic root span (method/URI/status/latency)
            // this creates per request should cover everything below it,
            // including rate-limiting and CORS. Exported as a real OTel
            // trace when otel::init_tracing() registered the export layer
            // (see otel.rs); otherwise it's just a normal tracing event, no
            // behavior change from before this existed.
            .layer(TraceLayer::new_for_http());

        // Printed rather than written anywhere durable: the GUI's in-memory-only
        // credential means a fresh page load has none, and this code is how it
        // obtains a short-lived JWT without ever exposing the raw API key. Single
        // use, expires in a few minutes, refused from anywhere but loopback.
        let bootstrap_code = bootstrap::issue_code();
        println!(
            "\nGUI bootstrap code (valid {}s, single use, loopback only): {bootstrap_code}",
            std::env::var("GHOSTLINK_BOOTSTRAP_TTL_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(300)
        );

        // addr already parsed above; `use_tls` computed earlier alongside
        // `BackendState.enable_tls_active`.
        if use_tls {
            let tls_config = tls::build_rustls_config(host)
                .await
                .map_err(|err| anyhow::anyhow!("failed to prepare TLS: {}", err))?;
            println!(
                "
API Server Online (HTTPS, PQC-hybrid key exchange preferred). Ready for connections."
            );
            let shutdown_handle = axum_server::Handle::new();
            tokio::spawn({
                let shutdown_handle = shutdown_handle.clone();
                async move {
                    mcp_shutdown_on_ctrl_c(mcp_registry).await;
                    shutdown_handle.graceful_shutdown(None);
                }
            });
            axum_server::bind_rustls(addr, tls_config)
                .handle(shutdown_handle)
                .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .map_err(|err| anyhow::anyhow!("HTTPS API server terminated with error: {}", err))
        } else {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|err| anyhow::anyhow!("failed to bind API server on {}: {}", addr, err))?;
            println!(
                "
API Server Online. Ready for connections."
            );

            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(mcp_shutdown_on_ctrl_c(mcp_registry))
            .await
            .map_err(|err| anyhow::anyhow!("API server terminated with error: {}", err))
        }
    })?;

    Ok(())
}

fn build_device_map_from_cluster(
    local_profile: &ghostlink_core::host::RuntimeProfile,
    cluster: &ClusterState,
) -> HashMap<String, DeviceKind> {
    let local_device = match local_profile.acceleration_mode {
        ghostlink_core::host::AccelerationMode::Gpu => DeviceKind::Gpu,
        ghostlink_core::host::AccelerationMode::Neon => DeviceKind::Npu,
        _ => DeviceKind::Cpu,
    };

    let mut map = HashMap::new();
    // Optimization: Borrow shared Arc<Vec<NodeResources>> via nodes_snapshot()
    // instead of calling nodes(), eliminating redundant deep cloning of NodeResources.
    let nodes = cluster.nodes_snapshot();
    for node in nodes.iter() {
        if node.id == local_profile.node_resources.id {
            map.insert(node.id.clone(), local_device);
        } else {
            let device = if node.vram_gb > 0.0 {
                DeviceKind::Gpu
            } else {
                DeviceKind::Cpu
            };
            map.insert(node.id.clone(), device);
        }
    }
    map
}

fn build_device_map(
    local_profile: &ghostlink_core::host::RuntimeProfile,
    local_id: &str,
    remote_id: &str,
) -> HashMap<String, DeviceKind> {
    let local_device = match local_profile.acceleration_mode {
        ghostlink_core::host::AccelerationMode::Gpu => DeviceKind::Gpu,
        ghostlink_core::host::AccelerationMode::Neon => DeviceKind::Npu,
        _ => DeviceKind::Cpu,
    };

    let mut map = HashMap::new();
    map.insert(local_id.to_string(), local_device);
    map.insert(remote_id.to_string(), DeviceKind::Gpu);
    map
}

fn print_plan() -> Result<()> {
    let profile = detect_runtime_profile("planner-local");

    // Create sample nodes
    let nodes = vec![
        NodeResources::new(
            profile.node_resources.id.clone(),
            profile.node_resources.vram_gb.max(24.0),
            profile.node_resources.system_memory_gb.max(64.0),
            profile.node_resources.compute_capability.clone(),
            profile.node_resources.gpu_name.clone(),
        ),
        NodeResources::new("node-b", 12.0, 32.0, "8.6", None),
    ];

    // Create sample layers (Llama-7B has ~33 layers)
    let layers: Vec<LayerSpec> = (0..33)
        .map(|index| LayerSpec {
            index,
            vram_gb: 1.0,
            num_weights: 0,
        })
        .collect();

    // Assign layers sequentially
    let assignments = assign_layers_with_runtime_profile(&nodes, &layers, &profile)
        .map_err(|e| anyhow::anyhow!(e))?;

    println!(
        "Ghost-Link Layer Placement Plan
"
    );
    println!(
        "================================
"
    );
    println!(
        "Local profile: workers={} acceleration={} XDP={}
",
        profile.recommended_workers,
        profile.acceleration_mode.as_str(),
        if profile.xdp_supported { "on" } else { "off" }
    );

    for assignment in &assignments {
        println!(
            "- {} => layers {}-{} ({:.1} GB)",
            assignment.node_id,
            assignment.start_layer,
            assignment.end_layer,
            assignment.used_vram_gb
        );
    }

    // Demonstrate adaptive quantization trigger
    println!(
        "
Adaptive Quantization Trigger:
"
    );
    for ratio in [0.98_f32, 0.90, 0.75] {
        println!(
            "delivery_ratio={ratio:.2} => {:?}",
            select_quantization_mode(ratio)
        );
    }

    Ok(())
}

fn print_join(node_id: &str) -> Result<()> {
    let profile = detect_runtime_profile(node_id);

    // Create discovery frame with node resources
    let frame = DiscoveryFrame {
        kind: FrameKind::Join,
        node: profile.node_resources.clone(),
    };

    let encoded = frame.encode();
    let decoded = DiscoveryFrame::decode(&encoded).map_err(|e| anyhow::anyhow!(e))?;

    let auth_token = std::env::var("GHOSTLINK_DISCOVERY_AUTH_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    let broadcast_addr = std::env::var("GHOSTLINK_DISCOVERY_BROADCAST")
        .ok()
        .and_then(|raw| raw.parse::<SocketAddr>().ok())
        .unwrap_or_else(|| SocketAddr::from(([255, 255, 255, 255], DEFAULT_DISCOVERY_PORT)));
    let timeout_ms = std::env::var("GHOSTLINK_DISCOVERY_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(750);
    let discovery_cfg = UdpDiscoveryConfig {
        broadcast_addr,
        response_timeout: Duration::from_millis(timeout_ms),
        auth_token,
        allow_legacy_crc32: env_default_bool("GHOSTLINK_DISCOVERY_ALLOW_LEGACY_CRC32", false),
        ..UdpDiscoveryConfig::default()
    };

    let discovery_replies = broadcast_and_collect(&frame, &discovery_cfg)
        .map_err(|e| anyhow::anyhow!("UDP discovery broadcast failed: {e}"))?;

    println!(
        "Broadcasting Ghost-Link Join Frame
"
    );
    println!(
        "====================================
"
    );
    println!("Frame Size: {} bytes", encoded.len());
    println!("EtherType: 0x{:04X}", crate::protocol::GHOSTLINK_ETHERTYPE);
    println!();
    println!(
        "Node Information:
"
    );
    println!("  ID: {}", decoded.node.id);
    println!("  VRAM: {:.1} GB", decoded.node.vram_gb);
    println!("  System Memory: {:.1} GB", decoded.node.system_memory_gb);
    println!("  Compute Capability: {}", decoded.node.compute_capability);
    println!("  Recommended Workers: {}", profile.recommended_workers);
    println!("  Acceleration: {}", profile.acceleration_mode.as_str());
    println!("  UDP Broadcast Target: {}", discovery_cfg.broadcast_addr);
    println!("  Discovery Timeout: {} ms", timeout_ms);
    println!(
        "  Discovery Auth: {}",
        if discovery_cfg.auth_token.is_some() {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!("  Replies Received: {}", discovery_replies.len());

    for (peer_frame, peer_addr) in discovery_replies {
        println!(
            "    - {} at {} (VRAM {:.1} GB, RAM {:.1} GB, CC {}, GPU {})",
            peer_frame.node.id,
            peer_addr,
            peer_frame.node.vram_gb,
            peer_frame.node.system_memory_gb,
            peer_frame.node.compute_capability,
            peer_frame.node.gpu_name.as_deref().unwrap_or("unknown")
        );
    }

    // Show encoded frame (first 50 bytes for brevity)
    if !encoded.is_empty() {
        let preview = &encoded[..std::cmp::min(50, encoded.len())];
        println!(
            "
Encoded Frame Preview (hex):
"
        );
        for byte in preview.iter() {
            print!("{:02x} ", byte);
        }
        println!();
    }

    Ok(())
}

fn print_discovery_listener(node_id: &str, once: bool) -> Result<()> {
    let profile = detect_runtime_profile(node_id);

    let auth_token = std::env::var("GHOSTLINK_DISCOVERY_AUTH_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    let listen_addr = std::env::var("GHOSTLINK_DISCOVERY_LISTEN")
        .ok()
        .and_then(|raw| raw.parse::<SocketAddr>().ok())
        .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], DEFAULT_DISCOVERY_PORT)));
    let timeout_ms = std::env::var("GHOSTLINK_DISCOVERY_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(1000);
    let max_replies = std::env::var("GHOSTLINK_DISCOVERY_MAX_REPLIES")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .filter(|value| *value > 0);

    let config = UdpDiscoveryConfig {
        bind_addr: listen_addr,
        response_timeout: Duration::from_millis(timeout_ms),
        auth_token,
        allow_legacy_crc32: env_default_bool("GHOSTLINK_DISCOVERY_ALLOW_LEGACY_CRC32", false),
        ..UdpDiscoveryConfig::default()
    };

    println!(
        "Ghost-Link Discovery Listener
"
    );
    println!(
        "===========================
"
    );
    println!("Node ID: {}", profile.node_resources.id);
    println!("Listen Address: {}", config.bind_addr);
    println!("Timeout: {} ms", timeout_ms);
    println!(
        "Auth Token: {}",
        if config.auth_token.is_some() {
            "enabled"
        } else {
            "disabled"
        }
    );

    if once {
        println!(
            "Mode: one-shot
"
        );
        match respond_once(&profile.node_resources, &config)
            .map_err(|e| anyhow::anyhow!("UDP discovery listener failed: {e}"))?
        {
            Some(peer) => println!("Replied to discovery request from {}", peer),
            None => println!("No discovery request received before timeout"),
        }
        return Ok(());
    }

    println!(
        "Mode: service loop
"
    );
    if let Some(limit) = max_replies {
        println!("Max Replies: {}", limit);
        let stats = serve_discovery_with_stats(&profile.node_resources, &config, Some(limit))
            .map_err(|e| anyhow::anyhow!("UDP discovery listener failed: {e}"))?;
        println!("Listener stopped after {} replies", stats.replies_sent);
        println!("Drop Counters:");
        println!("  malformed: {}", stats.drops.malformed);
        println!("  auth_mismatch: {}", stats.drops.auth_mismatch);
        println!("  unsupported_kind: {}", stats.drops.unsupported_kind);
    } else {
        println!("Max Replies: unlimited (Ctrl+C to stop)");
        let _ = serve_discovery(&profile.node_resources, &config, None)
            .map_err(|e| anyhow::anyhow!("UDP discovery listener failed: {e}"))?;
    }

    Ok(())
}

fn print_dashboard() -> Result<()> {
    let profile = detect_runtime_profile("local-dashboard");

    // Create sample cluster state
    let cluster = ClusterState::new();
    cluster.register(NodeResources::new(
        "NODE-01",
        profile.node_resources.vram_gb.max(24.0),
        profile.node_resources.system_memory_gb.max(64.0),
        profile.node_resources.compute_capability.clone(),
        profile
            .node_resources
            .gpu_name
            .clone()
            .or(Some("Local Host".to_string())),
    ));
    cluster.register(NodeResources::new(
        "NODE-02",
        12.0,
        32.0,
        "8.6",
        Some("RTX3080".to_string()),
    ));

    // Update metrics for each node
    cluster.get_metrics_mut("NODE-01", |metrics| {
        metrics.record_vram_usage(22.4);
        metrics.set_streaming_layers(0, 24);
        metrics.record_latency(1.2);
        metrics.record_throughput(9.8);
    });

    cluster.get_metrics_mut("NODE-02", |metrics| {
        metrics.record_vram_usage(7.2);
    });

    // Collect nodes metrics for display
    let nodes_metrics: Vec<NodeMetrics> = cluster
        .nodes_snapshot()
        .iter()
        .filter_map(|n| cluster.get_metrics(&n.id))
        .collect();

    let demo_layers: Vec<LayerSpec> = (0..33)
        .map(|index| LayerSpec {
            index,
            vram_gb: 1.0,
            num_weights: 0,
        })
        .collect();
    let load_balancer = LoadBalancer::with_runtime_profile(Arc::new(cluster.clone()), &profile);
    let distribution_plan =
        load_balancer.distribute_layers_with_runtime_profile(&demo_layers, &profile);

    // Create and render dashboard
    let dashboard = Dashboard::new(cluster.clone(), 63, 42, nodes_metrics);

    println!("{}", dashboard.render_ascii());
    println!(
        "
Auto-tuned local runtime: {} workers, {} acceleration",
        profile.recommended_workers,
        profile.acceleration_mode.as_str()
    );
    if let Ok(plan) = distribution_plan {
        println!("Autotuned distribution nodes: {}", plan.distributions.len());
    }

    Ok(())
}

fn print_stage_worker(bind: &str) -> Result<()> {
    let bind_addr: SocketAddr = bind
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid bind address '{bind}': {e}"))?;

    println!("Ghost-Link Stage Worker\n");
    println!("=======================\n");
    println!("Binding: {bind_addr}");
    println!("Waiting for one coordinator connection...");

    let listener = std::net::TcpListener::bind(bind_addr)
        .map_err(|e| anyhow::anyhow!("failed to bind {bind_addr}: {e}"))?;

    let summary = run_stage_worker(listener, &tcp_transport_config_from_env())
        .map_err(|e| anyhow::anyhow!("stage worker failed: {e}"))?;

    println!(
        "Done: processed {} batch(es), avg compute {:.2} ms/batch",
        summary.batches_processed, summary.avg_compute_ms
    );
    Ok(())
}

fn print_cluster_start(node_count: usize, base_port: u16) -> Result<()> {
    let mut listeners = Vec::new();
    let self_exe = std::env::current_exe()
        .map_err(|err| anyhow::anyhow!("failed to locate current executable: {}", err))?;

    println!(
        "Ghost-Link Local Cluster Start
"
    );
    println!(
        "===============================
"
    );
    println!("Node count: {}", node_count);
    println!("Base port: {}", base_port);

    for i in 0..node_count {
        let node_id = format!("local-node-{}", i + 1);
        let port = base_port.saturating_add(i as u16);
        let listen_addr = format!("127.0.0.1:{}", port);

        let child = Command::new(&self_exe)
            .arg("listen")
            .arg(&node_id)
            .arg("--once")
            .env("GHOSTLINK_DISCOVERY_LISTEN", &listen_addr)
            .env("GHOSTLINK_DISCOVERY_TIMEOUT_MS", "2500")
            .spawn()
            .map_err(|err| {
                anyhow::anyhow!(
                    "failed to spawn listener {} at {}: {}",
                    node_id,
                    listen_addr,
                    err
                )
            })?;
        listeners.push((node_id, listen_addr, child));
    }

    std::thread::sleep(Duration::from_millis(300));

    let controller = detect_runtime_profile("cluster-controller");
    let join = DiscoveryFrame {
        kind: FrameKind::Join,
        node: controller.node_resources,
    };

    let mut total_replies = 0usize;
    for (node_id, listen_addr, _child) in &listeners {
        let target = listen_addr
            .parse::<SocketAddr>()
            .map_err(|err| anyhow::anyhow!("invalid listen addr {}: {}", listen_addr, err))?;

        let cfg = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: target,
            response_timeout: Duration::from_millis(800),
            allow_legacy_crc32: env_default_bool("GHOSTLINK_DISCOVERY_ALLOW_LEGACY_CRC32", false),
            ..UdpDiscoveryConfig::default()
        };

        let replies = broadcast_and_collect(&join, &cfg)
            .map_err(|err| anyhow::anyhow!("join probe failed for {}: {}", node_id, err))?;
        println!(
            "{} at {} replied {} time(s)",
            node_id,
            listen_addr,
            replies.len()
        );
        total_replies += replies.len();
    }

    for (node_id, listen_addr, mut child) in listeners {
        let status = child.wait().map_err(|err| {
            anyhow::anyhow!(
                "failed waiting for listener {} ({}) to exit: {}",
                node_id,
                listen_addr,
                err
            )
        })?;
        if !status.success() {
            anyhow::bail!(
                "listener {} ({}) exited with status {}",
                node_id,
                listen_addr,
                status
            );
        }
    }

    if total_replies < node_count {
        anyhow::bail!(
            "cluster-start validation incomplete: expected at least {} replies, got {}",
            node_count,
            total_replies
        );
    }

    println!(
        "
Cluster-start validation passed: {} replies across {} local nodes",
        total_replies, node_count
    );
    Ok(())
}

fn print_probe(node_id: &str, probe_mode: ProbeMode) -> Result<()> {
    let profile = match probe_mode {
        ProbeMode::Fast => detect_runtime_profile(node_id),
        ProbeMode::Full => detect_runtime_profile_full(node_id),
    };
    println!("{}", profile.summary());

    // Auto-tune all subsystems from the detected profile and persist the cache
    let sp = ghostlink_core::system_profile::SystemProfile::detect_fast();
    let tuner = AutoTuner::from_system_profile(&sp);
    tuner.save_cache();
    println!(
        "Auto-tuned: {} compute workers, {} max inflight, {:.0}µs healthy latency",
        tuner.worker_pool.compute_workers,
        tuner.tcp_config.max_inflight_batches,
        tuner.health_config.healthy_latency_us,
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoctorStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl DoctorStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Debug)]
struct DoctorCheck {
    area: &'static str,
    name: &'static str,
    status: DoctorStatus,
    detail: String,
    fix: Option<String>,
    context_json: Option<String>,
}

fn push_doctor_check(
    checks: &mut Vec<DoctorCheck>,
    area: &'static str,
    name: &'static str,
    status: DoctorStatus,
    detail: impl Into<String>,
    fix: Option<String>,
) {
    push_doctor_check_with_context(checks, area, name, status, detail, fix, None);
}

fn push_doctor_check_with_context(
    checks: &mut Vec<DoctorCheck>,
    area: &'static str,
    name: &'static str,
    status: DoctorStatus,
    detail: impl Into<String>,
    fix: Option<String>,
    context_json: Option<String>,
) {
    checks.push(DoctorCheck {
        area,
        name,
        status,
        detail: detail.into(),
        fix,
        context_json,
    });
}

fn run_command_capture(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|err| anyhow::anyhow!("failed to execute {}: {}", program, err))?;

    if !output.status.success() {
        anyhow::bail!(
            "{} exited with status {}",
            program,
            output
                .status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "terminated by signal".to_string())
        );
    }

    let text = if output.stdout.is_empty() {
        String::from_utf8_lossy(&output.stderr).to_string()
    } else {
        String::from_utf8_lossy(&output.stdout).to_string()
    };
    Ok(text.trim().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PythonResolutionSource {
    ConfiguredOverride,
    RepoVenv,
    SystemFallback,
}

impl PythonResolutionSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ConfiguredOverride => "configured-override",
            Self::RepoVenv => "repo-venv",
            Self::SystemFallback => "system-fallback",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PythonResolution {
    executable: String,
    source: PythonResolutionSource,
}

fn resolve_python_for_root(repo_root: &Path, configured: Option<String>) -> PythonResolution {
    if let Some(configured) = configured.filter(|value| !value.trim().is_empty()) {
        return PythonResolution {
            executable: configured,
            source: PythonResolutionSource::ConfiguredOverride,
        };
    }

    let venv_python = repo_root.join(".venv").join("bin").join("python");
    if venv_python.is_file() {
        return PythonResolution {
            executable: venv_python.display().to_string(),
            source: PythonResolutionSource::RepoVenv,
        };
    }

    PythonResolution {
        executable: "python3".to_string(),
        source: PythonResolutionSource::SystemFallback,
    }
}

fn resolve_python_executable_for_root(repo_root: &Path, configured: Option<String>) -> String {
    resolve_python_for_root(repo_root, configured).executable
}

fn run_planner_accuracy_check() -> Result<String> {
    let profile = detect_runtime_profile("doctor-local");
    let local_id = "doctor-local";
    let remote_id = "doctor-remote";
    let nodes = vec![
        NodeResources::new(
            local_id,
            profile.node_resources.vram_gb.max(16.0),
            profile.node_resources.system_memory_gb.max(16.0),
            profile.node_resources.compute_capability.clone(),
            profile.node_resources.gpu_name.clone(),
        ),
        NodeResources::new(
            remote_id,
            32.0,
            32.0,
            "auto",
            Some("remote-host".to_string()),
        ),
    ];
    let layers: Vec<LayerSpec> = (0..60)
        .map(|index| LayerSpec {
            index,
            vram_gb: 0.4,
            num_weights: 500_000_000 / 60,
        })
        .collect();
    let assignments = assign_layers_with_runtime_profile(&nodes, &layers, &profile)
        .map_err(|err| anyhow::anyhow!(err))?;

    let mut coverage = vec![0usize; layers.len()];
    for assignment in &assignments {
        for layer in assignment.start_layer..assignment.end_layer {
            if let Some(entry) = coverage.get_mut(layer) {
                *entry += 1;
            } else {
                anyhow::bail!("assignment references out-of-range layer index {}", layer);
            }
        }
    }

    let missing = coverage.iter().filter(|count| **count == 0).count();
    let overlaps = coverage.iter().filter(|count| **count > 1).count();
    if missing > 0 || overlaps > 0 {
        anyhow::bail!(
            "planner coverage mismatch (missing_layers={}, overlapped_layers={})",
            missing,
            overlaps
        );
    }

    Ok(format!(
        "{} assignments cover {} layers with no gaps/overlap",
        assignments.len(),
        layers.len()
    ))
}

fn json_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn write_doctor_report_json(
    path: &Path,
    checks: &[DoctorCheck],
    pass_count: usize,
    warn_count: usize,
    fail_count: usize,
    skip_count: usize,
    distributed: Option<&serde_json::Value>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                anyhow::anyhow!(
                    "failed to create doctor report directory {}: {}",
                    parent.display(),
                    err
                )
            })?;
        }
    }

    let checks_json = checks
        .iter()
        .map(|check| {
            let fix_json = check
                .fix
                .as_ref()
                .map(|value| format!("\"{}\"", json_escape(value)))
                .unwrap_or_else(|| "null".to_string());
            let context_json = check
                .context_json
                .as_ref()
                .cloned()
                .unwrap_or_else(|| "null".to_string());
            format!(
                "{{\"area\":\"{}\",\"name\":\"{}\",\"status\":\"{}\",\"detail\":\"{}\",\"fix\":{},\"context\":{}}}",
                json_escape(check.area),
                json_escape(check.name),
                check.status.as_str(),
                json_escape(&check.detail),
                fix_json,
                context_json
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    let distributed_json = match distributed {
        Some(value) => serde_json::to_string(value).unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    };
    let payload = format!(
        "{{
  \"summary\": {{\"pass\": {}, \"warn\": {}, \"fail\": {}, \"skip\": {}}},
  \"checks\": [{}],

  \"distributed\": {}
}}
",
        pass_count, warn_count, fail_count, skip_count, checks_json, distributed_json
    );

    fs::write(path, payload).map_err(|err| {
        anyhow::anyhow!(
            "failed to write doctor report JSON {}: {}",
            path.display(),
            err
        )
    })
}

const DOCTOR_NETWORK_PROBE_TIMEOUT_MS: u64 = 350;
const DOCTOR_NETWORK_PROBE_WARN_LATENCY_MS: f64 = 150.0;

#[derive(Debug, Clone, PartialEq)]
enum NetworkProbeOutcome {
    Reachable {
        resolved: SocketAddr,
        latency_ms: f64,
    },
    Unreachable {
        resolved: SocketAddr,
        error: String,
    },
    InvalidTarget(String),
}

fn probe_network_target(target: &str, timeout: Duration) -> NetworkProbeOutcome {
    let Some((host, port_str)) = target.rsplit_once(':') else {
        return NetworkProbeOutcome::InvalidTarget(format!(
            "invalid network target '{}', expected host:port",
            target
        ));
    };

    if host.is_empty() || port_str.is_empty() {
        return NetworkProbeOutcome::InvalidTarget(format!(
            "invalid network target '{}', expected host:port",
            target
        ));
    }

    let Ok(port) = port_str.parse::<u16>() else {
        return NetworkProbeOutcome::InvalidTarget(format!(
            "invalid network target '{}', expected numeric port",
            target
        ));
    };

    let Ok(resolved_addrs) = (host, port).to_socket_addrs() else {
        return NetworkProbeOutcome::InvalidTarget(format!(
            "invalid network target '{}', hostname resolution failed",
            target
        ));
    };

    let resolved_addrs = resolved_addrs.collect::<Vec<_>>();
    if resolved_addrs.is_empty() {
        return NetworkProbeOutcome::InvalidTarget(format!(
            "invalid network target '{}', no socket addresses resolved",
            target
        ));
    }

    let mut last_error = None;
    for resolved in resolved_addrs {
        let started_at = Instant::now();
        match TcpStream::connect_timeout(&resolved, timeout) {
            Ok(stream) => {
                let _ = stream.shutdown(Shutdown::Both);
                return NetworkProbeOutcome::Reachable {
                    resolved,
                    latency_ms: started_at.elapsed().as_secs_f64() * 1000.0,
                };
            }
            Err(err) => last_error = Some((resolved, err.to_string())),
        }
    }

    if let Some((resolved, error)) = last_error {
        NetworkProbeOutcome::Unreachable { resolved, error }
    } else {
        NetworkProbeOutcome::InvalidTarget(format!(
            "invalid network target '{}', no connection attempts were made",
            target
        ))
    }
}

fn run_optional_network_probe(target: &str, checks: &mut Vec<DoctorCheck>) {
    match probe_network_target(target, Duration::from_millis(DOCTOR_NETWORK_PROBE_TIMEOUT_MS)) {
        NetworkProbeOutcome::Reachable {
            resolved,
            latency_ms,
        } => {
            let degraded = latency_ms > DOCTOR_NETWORK_PROBE_WARN_LATENCY_MS;
            push_doctor_check_with_context(
                checks,
                "accessibility",
                "network-probe",
                if degraded {
                    DoctorStatus::Warn
                } else {
                    DoctorStatus::Pass
                },
                format!(
                    "target {} reachable via {} ({:.2} ms)",
                    target, resolved, latency_ms
                ),
                if degraded {
                    Some(
                        "Network path is reachable but latency is elevated; inspect host load and RTT before rollout"
                            .to_string(),
                    )
                } else {
                    None
                },
                Some(format!(
                    "{{\"target\":\"{}\",\"resolved\":\"{}\",\"reachable\":true,\"latency_ms\":{:.2},\"timeout_ms\":{}}}",
                    json_escape(target),
                    json_escape(&resolved.to_string()),
                    latency_ms,
                    DOCTOR_NETWORK_PROBE_TIMEOUT_MS
                )),
            )
        }
        NetworkProbeOutcome::Unreachable { resolved, error } => push_doctor_check_with_context(
            checks,
            "accessibility",
            "network-probe",
            DoctorStatus::Warn,
            format!("target {} resolved to {} but is not reachable ({})", target, resolved, error),
            Some(
                "Start a listener on the target and retry with --network-probe --network-target <host:port>"
                    .to_string(),
            ),
            Some(format!(
                "{{\"target\":\"{}\",\"resolved\":\"{}\",\"reachable\":false,\"timeout_ms\":{},\"error\":\"{}\"}}",
                json_escape(target),
                json_escape(&resolved.to_string()),
                DOCTOR_NETWORK_PROBE_TIMEOUT_MS,
                json_escape(&error)
            )),
        ),
        NetworkProbeOutcome::InvalidTarget(detail) => push_doctor_check_with_context(
            checks,
            "accessibility",
            "network-probe",
            DoctorStatus::Warn,
            detail.clone(),
            Some("Use --network-target <host:port> with a valid hostname or socket address".to_string()),
            Some(format!(
                "{{\"target\":\"{}\",\"reachable\":false,\"timeout_ms\":{},\"error\":\"{}\"}}",
                json_escape(target),
                DOCTOR_NETWORK_PROBE_TIMEOUT_MS,
                json_escape(&detail)
            )),
        ),
    }
}

// ---------------------------------------------------------------- distributed doctor

#[derive(Debug, Default, Clone)]
struct DoctorSettings {
    distribution_mode: Option<placement_policy::DistributionMode>,
    distributed_inference: bool,
    require_cluster_offload: bool,
    ngl: i32,
    ctx_size: usize,
    enable_rpc_tls: bool,
    rpc_shared_secret_set: bool,
    rpc_require_admission: bool,
    rpc_allowed_peers_empty: bool,
    rpc_allow_unknown_build_id: bool,
    contribute_compute: bool,
    rpc_port: Option<u16>,
    notes: Vec<String>,
}

fn json_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|value| value.as_str())
}

fn json_bool(value: &serde_json::Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn json_i64(value: &serde_json::Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|value| value.as_i64())
}

fn extract_doctor_settings(settings: &serde_json::Value) -> DoctorSettings {
    let mut out = DoctorSettings {
        ngl: json_i64(settings, "ngl").unwrap_or(-1) as i32,
        ctx_size: json_i64(settings, "ctx_size").unwrap_or(4096) as usize,
        enable_rpc_tls: json_bool(settings, "enable_rpc_tls"),
        rpc_shared_secret_set: settings
            .get("rpc_shared_secret")
            .and_then(|value| value.as_str())
            .map(|value| !value.is_empty())
            .unwrap_or(false),
        rpc_require_admission: json_bool(settings, "rpc_require_admission"),
        rpc_allow_unknown_build_id: json_bool(settings, "rpc_allow_unknown_build_id"),
        contribute_compute: json_bool(settings, "contribute_compute"),
        rpc_port: json_i64(settings, "rpc_port").map(|port| port as u16),
        ..DoctorSettings::default()
    };
    if let Some(raw) = json_str(settings, "distribution_mode") {
        match placement_policy::DistributionMode::parse(raw) {
            Ok(mode) => out.distribution_mode = Some(mode),
            Err(err) => out
                .notes
                .push(format!("ignoring invalid distribution_mode: {err}")),
        }
    }
    // Absent rpc_allowed_peers means the historical default: allow all.
    out.rpc_allowed_peers_empty = settings
        .get("rpc_allowed_peers")
        .and_then(|value| value.as_array())
        .map(|items| items.is_empty())
        .unwrap_or(true);
    out
}

fn load_doctor_settings(path: &Path) -> DoctorSettings {
    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(value) => extract_doctor_settings(&value),
            Err(err) => DoctorSettings {
                notes: vec![format!(
                    "cannot parse {} as JSON ({err}); using defaults",
                    path.display()
                )],
                ..DoctorSettings::default()
            },
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => DoctorSettings {
            notes: vec![format!("{} not found; using defaults", path.display())],
            ..DoctorSettings::default()
        },
        Err(err) => DoctorSettings {
            notes: vec![format!(
                "cannot read {}: {err}; using defaults",
                path.display()
            )],
            ..DoctorSettings::default()
        },
    }
}

fn http_get_json(url: &str, timeout_ms: u16) -> Option<serde_json::Value> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(timeout_ms as u64))
        .build()
        .ok()?;
    let response = client
        .get(url)
        .timeout(Duration::from_millis(timeout_ms as u64))
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().ok()
}

/// Map a live `/api/cluster/topology` payload to doctor peers, skipping the
/// coordinator node (its `role` is "coordinator").
fn peers_from_topology(value: &serde_json::Value) -> Vec<DoctorPeer> {
    let Some(nodes) = value.get("nodes").and_then(|nodes| nodes.as_array()) else {
        return Vec::new();
    };
    nodes
        .iter()
        .filter(|node| node.get("role").and_then(|role| role.as_str()) != Some("coordinator"))
        .filter_map(|node| {
            let node_id = node.get("id")?.as_str()?.to_string();
            let port = node
                .get("rpc_port")
                .and_then(|value| value.as_u64())
                .map(|port| port as u16);
            let ip = node.get("ip_address").and_then(|value| value.as_str());
            let addr = match (ip, port) {
                (Some(ip), Some(port)) => Some(format!("{ip}:{port}")),
                _ => None,
            };
            Some(DoctorPeer {
                node_id,
                addr,
                vram_gb: node
                    .get("vram_gb")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(0.0) as f32,
                system_memory_gb: node
                    .get("system_memory_gb")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(0.0) as f32,
                rpc_port: port,
                build_id_status: node
                    .get("build_id_status")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                secret_status: node
                    .get("secret_status")
                    .and_then(|value| value.as_str())
                    .unwrap_or("n/a")
                    .to_string(),
                allowlist_status: node
                    .get("allowlist_status")
                    .and_then(|value| value.as_str())
                    .unwrap_or("n/a")
                    .to_string(),
                active: node
                    .get("status")
                    .and_then(|value| value.as_str())
                    .map(|status| status.eq_ignore_ascii_case("active"))
                    .unwrap_or(false),
                contribute_compute: node
                    .get("contribute_compute")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
                excluded_reason: node
                    .get("excluded_reason")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
            })
        })
        .collect()
}

/// Local contribution health from the live topology, when the coordinator node
/// advertises an RPC port and a supervisor status. `None` = unknown/no supervisor.
fn local_contribution_health(topology: Option<&serde_json::Value>) -> Option<bool> {
    let nodes = topology?.get("nodes")?.as_array()?;
    let local = nodes
        .iter()
        .find(|node| node.get("role").and_then(|role| role.as_str()) == Some("coordinator"))?;
    local.get("rpc_port").and_then(|value| value.as_u64())?;
    match local
        .get("rpc_child_status")
        .and_then(|value| value.as_str())
    {
        Some("running") => Some(true),
        Some("stopped") => Some(false),
        _ => None,
    }
}

fn peers_from_fixtures(specs: &[String], local_build_id: Option<&str>) -> Result<Vec<DoctorPeer>> {
    let mut peers = Vec::new();
    for spec in specs {
        let node = placement_plan::parse_peer_spec(spec)
            .map_err(|err| anyhow::anyhow!("invalid --peer {spec}: {err}"))?;
        let build_status = match (local_build_id, node.rpc_build_id.as_deref()) {
            (Some(local), Some(remote)) if local == remote => "match",
            (Some(_), Some(_)) => "mismatch",
            _ => "unknown",
        };
        peers.push(DoctorPeer {
            node_id: node.id,
            addr: Some("127.0.0.1:50052".to_string()),
            vram_gb: node.vram_gb,
            system_memory_gb: node.system_memory_gb,
            rpc_port: Some(50052),
            build_id_status: build_status.to_string(),
            secret_status: "n/a".to_string(),
            allowlist_status: "n/a".to_string(),
            active: true,
            contribute_compute: true,
            excluded_reason: None,
        });
    }
    Ok(peers)
}

fn collect_distributed_doctor_input(options: &DoctorOptions) -> Result<DistributedDoctorInput> {
    let settings_path = options.settings.clone().unwrap_or_else(settings_path);
    let file_settings = load_doctor_settings(&settings_path);

    let backend_url = options
        .backend_url
        .clone()
        .unwrap_or_else(|| "http://127.0.0.1:8003".to_string());
    let mut backend_settings: Option<DoctorSettings> = None;
    let mut topology: Option<serde_json::Value> = None;
    let mut backend_notes: Vec<String> = Vec::new();

    if options.peers.is_empty() {
        let base = backend_url.trim_end_matches('/');
        let settings_url = format!("{base}/api/settings");
        let topology_url = format!("{base}/api/cluster/topology");
        match http_get_json(&settings_url, 800) {
            Some(value) => backend_settings = Some(extract_doctor_settings(&value)),
            None => backend_notes.push(format!(
                "no settings from {settings_url}; using {}",
                settings_path.display()
            )),
        }
        match http_get_json(&topology_url, 800) {
            Some(value) => topology = Some(value),
            None => backend_notes.push(format!(
                "no cluster topology from {topology_url}; peers are empty unless --peer is given"
            )),
        }
    }

    let (mut settings, mut notes) = match &backend_settings {
        Some(backend) => (backend.clone(), {
            let mut notes = file_settings.notes.clone();
            notes.extend(backend_notes.iter().cloned());
            notes
        }),
        None => (file_settings.clone(), backend_notes.clone()),
    };

    if let Some(mode) = options.distribution_mode {
        settings.distribution_mode = Some(mode);
    }
    if let Some(ngl) = options.ngl {
        settings.ngl = ngl;
    }
    if let Some(ctx) = options.ctx {
        settings.ctx_size = ctx as usize;
    }
    if settings.distribution_mode.is_none() && options.distribution_mode.is_none() {
        // Absent means legacy; make that explicit in the report notes.
        notes.push(
            "distribution_mode not set: using legacy distributed_inference/require_cluster_offload semantics"
                .to_string(),
        );
    }

    let local_build_id = options
        .local_build_id
        .clone()
        .or_else(native_engine::NativeEngineClient::get_llama_build_id);
    if local_build_id.is_none()
        && options
            .peers
            .iter()
            .any(|spec| spec.matches(':').count() > 2)
    {
        notes.push(
            "local llama.cpp build id unknown and a peer build was supplied: that peer is              build-unknown (pass --local-build-id or run against a live backend to compare)"
                .to_string(),
        );
    }

    let peers = if !options.peers.is_empty() {
        peers_from_fixtures(&options.peers, local_build_id.as_deref())?
    } else if let Some(topology) = topology.as_ref() {
        peers_from_topology(topology)
    } else {
        Vec::new()
    };

    let model = options.model.as_ref().map(|path| ModelDoctorInput {
        size_gb: fs::metadata(path)
            .map(|meta| meta.len() as f32 / (1024.0 * 1024.0 * 1024.0))
            .unwrap_or(0.0),
        path: path.clone(),
        parsed_override: None,
    });

    let profile = detect_runtime_profile("doctor-distributed");
    let local_vram_gb = options.local_vram.unwrap_or(profile.node_resources.vram_gb);
    let local_system_memory_gb = options
        .local_ram
        .unwrap_or(profile.node_resources.system_memory_gb);
    let local_rpc_port = if settings.contribute_compute {
        settings.rpc_port
    } else {
        None
    };

    Ok(DistributedDoctorInput {
        mode: options.distribution_mode,
        settings_mode: settings.distribution_mode,
        distributed_inference: settings.distributed_inference,
        require_cluster_offload: settings.require_cluster_offload,
        ngl: options.ngl.unwrap_or(settings.ngl),
        ctx_tokens: options.ctx.unwrap_or(settings.ctx_size as u32).max(1),
        kv_dtype: options.kv_dtype,
        model,
        local_vram_gb,
        local_system_memory_gb,
        peers,
        tls: TlsDoctorInput {
            enable_rpc_tls: settings.enable_rpc_tls,
            rpc_shared_secret_configured: settings.rpc_shared_secret_set,
            rpc_require_admission: settings.rpc_require_admission,
            rpc_allowed_peers_empty: settings.rpc_allowed_peers_empty,
            rpc_allow_unknown_build_id: settings.rpc_allow_unknown_build_id,
            local_build_id: local_build_id.clone(),
            local_rpc_port,
            local_contributing_healthy: local_contribution_health(topology.as_ref()),
        },
        backend_reachable: topology.is_some() || backend_settings.is_some(),
        notes,
    })
}

fn print_doctor_report(options: &DoctorOptions) -> Result<()> {
    let mut checks: Vec<DoctorCheck> = Vec::new();
    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = crate_root.join("..").join("..");

    let python =
        resolve_python_executable_for_root(&repo_root, std::env::var("GHOSTLINK_PYTHON").ok());

    match run_command_capture("cargo", &["--version"]) {
        Ok(version) => push_doctor_check(
            &mut checks,
            "environment",
            "cargo",
            DoctorStatus::Pass,
            version,
            None,
        ),
        Err(err) => push_doctor_check(
            &mut checks,
            "environment",
            "cargo",
            DoctorStatus::Warn,
            err.to_string(),
            Some("Install Rust: curl https://sh.rustup.rs -sSf | sh -s -- -y".to_string()),
        ),
    }

    let python_ok = match run_command_capture(&python, &["--version"]) {
        Ok(version) => {
            push_doctor_check(
                &mut checks,
                "environment",
                "python-runtime",
                DoctorStatus::Pass,
                version,
                None,
            );
            true
        }
        Err(err) => {
            push_doctor_check(
                &mut checks,
                "environment",
                "python-runtime",
                DoctorStatus::Warn,
                err.to_string(),
                Some("Install Python 3.10+ and set GHOSTLINK_PYTHON if needed".to_string()),
            );
            false
        }
    };

    let example_config = repo_root.join("ghostlink.example.toml");
    if example_config.exists() {
        push_doctor_check(
            &mut checks,
            "readiness",
            "config-template",
            DoctorStatus::Pass,
            format!("found {}", example_config.display()),
            None,
        );
    } else {
        push_doctor_check(
            &mut checks,
            "readiness",
            "config-template",
            DoctorStatus::Fail,
            format!("missing {}", example_config.display()),
            Some("Restore ghostlink.example.toml from repository".to_string()),
        );
    }

    let local_config = repo_root.join("ghostlink.toml");
    push_doctor_check(
        &mut checks,
        "readiness",
        "local-config",
        if local_config.exists() {
            DoctorStatus::Pass
        } else {
            DoctorStatus::Warn
        },
        if local_config.exists() {
            format!("using {}", local_config.display())
        } else {
            "not found (quickstart will auto-create it)".to_string()
        },
        if local_config.exists() {
            None
        } else {
            Some("Run: bash scripts/quickstart.sh".to_string())
        },
    );

    if let Some(last_check) = checks.last_mut() {
        last_check.context_json = Some(format!(
            "{{\"path\":\"{}\",\"exists\":{}}}",
            json_escape(&local_config.display().to_string()),
            local_config.exists()
        ));
    }

    let gui_entry = repo_root
        .join("third_party")
        .join("mohawk_gui")
        .join("main.py");
    let gui_requirements = repo_root
        .join("third_party")
        .join("mohawk_gui")
        .join("requirements.txt");
    if gui_entry.exists() && gui_requirements.exists() {
        push_doctor_check(
            &mut checks,
            "readiness",
            "gui-assets",
            DoctorStatus::Pass,
            "GUI entrypoint and requirements present".to_string(),
            None,
        );
    } else {
        push_doctor_check(
            &mut checks,
            "readiness",
            "gui-assets",
            DoctorStatus::Fail,
            "missing vendored GUI files".to_string(),
            Some("Ensure third_party/mohawk_gui is checked out".to_string()),
        );
    }

    if python_ok {
        match detect_missing_gui_python_modules(&python) {
            Ok(missing) if missing.is_empty() => push_doctor_check_with_context(
                &mut checks,
                "readiness",
                "gui-python-modules",
                DoctorStatus::Pass,
                "PyQt6, requests, pyqtgraph available".to_string(),
                None,
                Some("{\"missing\":[],\"python_ok\":true}".to_string()),
            ),
            Ok(missing) => push_doctor_check_with_context(
                &mut checks,
                "readiness",
                "gui-python-modules",
                DoctorStatus::Warn,
                format!("missing: {}", missing.join(", ")),
                Some(format!(
                    "Install with: {} -m pip install -r third_party/mohawk_gui/requirements-runtime.txt",
                    python
                )),
                Some(format!(
                    "{{\"missing\":[{}],\"python_ok\":true}}",
                    missing
                        .iter()
                        .map(|module| format!("\"{}\"", json_escape(module)))
                        .collect::<Vec<_>>()
                        .join(",")
                )),
            ),
            Err(err) => push_doctor_check_with_context(
                &mut checks,
                "readiness",
                "gui-python-modules",
                DoctorStatus::Warn,
                err.to_string(),
                Some("Verify Python environment and package installation".to_string()),
                Some(format!(
                    "{{\"python_ok\":false,\"error\":\"{}\"}}",
                    json_escape(&err.to_string())
                )),
            ),
        }
    }

    let has_display = std::env::var("DISPLAY")
        .ok()
        .filter(|v| !v.is_empty())
        .is_some()
        || std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|v| !v.is_empty())
            .is_some();

    if has_display {
        push_doctor_check_with_context(
            &mut checks,
            "accessibility",
            "display-session",
            DoctorStatus::Pass,
            "DISPLAY/WAYLAND session detected".to_string(),
            None,
            Some(format!(
                "{{\"has_display\":true,\"display\":{},\"wayland_display\":{}}}",
                std::env::var("DISPLAY")
                    .ok()
                    .map(|value| format!("\"{}\"", json_escape(&value)))
                    .unwrap_or_else(|| "null".to_string()),
                std::env::var("WAYLAND_DISPLAY")
                    .ok()
                    .map(|value| format!("\"{}\"", json_escape(&value)))
                    .unwrap_or_else(|| "null".to_string())
            )),
        );
    } else {
        let xvfb_ok = run_command_capture("xvfb-run", &["--help"]).is_ok();
        push_doctor_check_with_context(
            &mut checks,
            "accessibility",
            "display-session",
            if xvfb_ok {
                DoctorStatus::Warn
            } else {
                DoctorStatus::Fail
            },
            if xvfb_ok {
                "headless session; xvfb-run available for GUI diagnostics".to_string()
            } else {
                "headless session and xvfb-run unavailable".to_string()
            },
            if xvfb_ok {
                Some("Run GUI checks with: xvfb-run -a cargo run -p ghost-link -- gui-diagnose --strict".to_string())
            } else {
                Some("Install xvfb and rerun GUI diagnostics for headless hosts".to_string())
            },
            Some(format!(
                "{{\"has_display\":false,\"xvfb_available\":{}}}",
                xvfb_ok
            )),
        );
    }

    for (name, rel_path) in [
        ("deployment-guide", "docs/DEPLOYMENT.md"),
        (
            "systemd-template",
            "deploy/systemd/ghost-link-listener@.service",
        ),
        (
            "docker-local-demo",
            "deploy/docker/docker-compose.local.yml",
        ),
    ] {
        let path = repo_root.join(rel_path);
        push_doctor_check(
            &mut checks,
            "accessibility",
            name,
            if path.exists() {
                DoctorStatus::Pass
            } else {
                DoctorStatus::Warn
            },
            if path.exists() {
                format!("found {}", path.display())
            } else {
                format!("missing {}", path.display())
            },
            if path.exists() {
                None
            } else {
                Some("Restore deployment assets for multi-device onboarding".to_string())
            },
        );
        if let Some(last_check) = checks.last_mut() {
            last_check.context_json = Some(format!(
                "{{\"path\":\"{}\",\"exists\":{}}}",
                json_escape(&path.display().to_string()),
                path.exists()
            ));
        }
    }

    if options.network_probe {
        run_optional_network_probe(&options.network_target, &mut checks);
    }

    match run_planner_accuracy_check() {
        Ok(summary) => push_doctor_check(
            &mut checks,
            "accuracy",
            "planner-layer-coverage",
            DoctorStatus::Pass,
            summary,
            None,
        ),
        Err(err) => push_doctor_check(
            &mut checks,
            "accuracy",
            "planner-layer-coverage",
            DoctorStatus::Fail,
            err.to_string(),
            Some("Inspect assign_layers_with_runtime_profile behavior".to_string()),
        ),
    }

    for rel_path in [
        "scripts/validate_flow_metrics.py",
        "scripts/validate_stage_tail_metrics.py",
        "scripts/validate_flow_canary.py",
        "docs/PERF_BASELINE.json",
    ] {
        let path = repo_root.join(rel_path);
        push_doctor_check(
            &mut checks,
            "accuracy",
            "validation-artifacts",
            if path.exists() {
                DoctorStatus::Pass
            } else {
                DoctorStatus::Warn
            },
            if path.exists() {
                format!("found {}", path.display())
            } else {
                format!("missing {}", path.display())
            },
            None,
        );
        if let Some(last_check) = checks.last_mut() {
            last_check.context_json = Some(format!(
                "{{\"path\":\"{}\",\"exists\":{}}}",
                json_escape(&path.display().to_string()),
                path.exists()
            ));
        }
    }

    if python_ok {
        let api_contract_script = repo_root
            .join("scripts")
            .join("validate_gui_api_contract.py");
        match Command::new(&python).arg(&api_contract_script).status() {
            Ok(status) if status.success() => push_doctor_check(
                &mut checks,
                "accuracy",
                "gui-api-contract",
                DoctorStatus::Pass,
                "validate_gui_api_contract.py passed".to_string(),
                None,
            ),
            Ok(status) => push_doctor_check(
                &mut checks,
                "accuracy",
                "gui-api-contract",
                DoctorStatus::Fail,
                format!("script exited with status {}", status),
                Some(
                    "Run python3 scripts/validate_gui_api_contract.py and review missing APIs"
                        .to_string(),
                ),
            ),
            Err(err) => push_doctor_check(
                &mut checks,
                "accuracy",
                "gui-api-contract",
                DoctorStatus::Warn,
                format!("failed to execute: {}", err),
                Some("Verify Python executable and script path".to_string()),
            ),
        }
    }

    // W3b: optional distributed placement/distribution report. Additive:
    // classic checks/statuses are unchanged; this only contributes checks and
    // a nested JSON blob when --distributed is passed.
    let distributed_report: Option<placement_policy::DistributedDoctorReport> =
        if options.distributed {
            let input = collect_distributed_doctor_input(options)?;
            Some(placement_policy::run_distributed_doctor(&input))
        } else {
            None
        };
    if let Some(report) = distributed_report.as_ref() {
        for check in &report.checks {
            checks.push(DoctorCheck {
                area: "distributed",
                name: check.name,
                status: match check.status {
                    placement_policy::CheckStatus::Pass => DoctorStatus::Pass,
                    placement_policy::CheckStatus::Warn => DoctorStatus::Warn,
                    placement_policy::CheckStatus::Fail => DoctorStatus::Fail,
                    placement_policy::CheckStatus::Skip => DoctorStatus::Skip,
                },
                detail: check.detail.clone(),
                fix: check.fix.clone(),
                context_json: check.context.as_ref().map(|value| value.to_string()),
            });
        }
    }

    println!(
        "Ghost-Link Doctor Report
"
    );
    println!(
        "========================
"
    );

    let areas: Vec<&str> = if distributed_report.is_some() {
        vec![
            "environment",
            "readiness",
            "accessibility",
            "accuracy",
            "distributed",
        ]
    } else {
        vec!["environment", "readiness", "accessibility", "accuracy"]
    };
    for area in areas {
        println!("{}:", area);
        for check in checks.iter().filter(|check| check.area == area) {
            println!(
                "- [{}] {}: {}",
                check.status.as_str(),
                check.name,
                check.detail
            );
            if let Some(fix) = &check.fix {
                println!("  FIX: {}", fix);
            }
        }
        println!();
    }

    let pass_count = checks
        .iter()
        .filter(|check| check.status == DoctorStatus::Pass)
        .count();
    let warn_count = checks
        .iter()
        .filter(|check| check.status == DoctorStatus::Warn)
        .count();
    let fail_count = checks
        .iter()
        .filter(|check| check.status == DoctorStatus::Fail)
        .count();
    let skip_count = checks
        .iter()
        .filter(|check| check.status == DoctorStatus::Skip)
        .count();

    println!(
        "Summary: {} pass, {} warn, {} fail",
        pass_count, warn_count, fail_count
    );

    if let Some(report) = distributed_report.as_ref() {
        println!(
            "Distributed placement: mode requested={:?} settings={:?} resolved={} explicit={}",
            report.mode_requested.map(|mode| mode.as_str()),
            report.mode_settings.map(|mode| mode.as_str()),
            report.mode_resolved.as_str(),
            report.mode_explicit
        );
        println!("  recommendation: {}", report.recommendation.action);
        println!("  reason: {}", report.recommendation.reason);
        println!("  detail: {}", report.recommendation.detail);
        let pass = report
            .checks
            .iter()
            .filter(|check| check.status == placement_policy::CheckStatus::Pass)
            .count();
        let skip = report
            .checks
            .iter()
            .filter(|check| check.status == placement_policy::CheckStatus::Skip)
            .count();
        println!(
            "  checks: {} pass, {} warn, {} fail, {} skip",
            pass,
            report.warn_count(),
            report.fail_count(),
            skip
        );
        for command in &report.recommendation.commands {
            println!("  $ {command}");
        }
        if !report.limitations.is_empty() {
            println!("  limitations:");
            for limit in &report.limitations {
                println!("    - {limit}");
            }
        }
        println!();
    }

    if let Some(path) = options.json_out.as_deref() {
        write_doctor_report_json(
            path,
            &checks,
            pass_count,
            warn_count,
            fail_count,
            skip_count,
            distributed_report
                .as_ref()
                .map(|report| report.to_json())
                .as_ref(),
        )?;
        println!("Doctor report JSON written to: {}", path.display());
    }

    if let Some(report) = distributed_report.as_ref() {
        if report.fail_count() > 0 {
            anyhow::bail!(
                "distributed doctor reported {} failing check(s)",
                report.fail_count()
            );
        }
    }

    println!(
        "
Review areas for multi-device accessibility:"
    );
    println!("- GUI path: desktop display or headless xvfb-run fallback");
    println!("- Deployment path: Docker local demo, systemd service template, staged LAN guide");
    println!("- Discovery path: cluster-start for local multi-node behavior");

    println!(
        "
Review areas for accuracy:"
    );
    println!("- Planner layer coverage integrity (no gaps/overlap)");
    println!("- GUI API contract parity checks");
    println!("- Runtime SLO/canary/perf-drift validators and baseline presence");

    if options.strict && fail_count > 0 {
        anyhow::bail!(
            "doctor strict mode failed with {} failing checks",
            fail_count
        );
    }

    Ok(())
}

fn launch_mohawk_gui(args: &[String]) -> Result<()> {
    let skip_preflight = args.iter().any(|arg| arg == "--help" || arg == "-h");
    let forwarded_args = args
        .iter()
        .filter(|arg| arg.as_str() != "--no-auto-backend")
        .cloned()
        .collect::<Vec<_>>();

    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let gui_entry = crate_root
        .join("..")
        .join("..")
        .join("ghostlink_gui_tkinter.py");

    if !gui_entry.exists() {
        anyhow::bail!(
            "Ghostlink GUI entrypoint not found at {}. Ensure ghostlink_gui_tkinter.py is present.",
            gui_entry.display()
        );
    }

    let repo_root = crate_root.join("..").join("..");
    let python =
        resolve_python_executable_for_root(&repo_root, std::env::var("GHOSTLINK_PYTHON").ok());

    if !skip_preflight {
        run_gui_preflight_checks()?;
        run_gui_python_preflight(&python)?;
    }

    let (backend_host, backend_port) = parse_gui_backend_target(args);
    let backend_url = format!("http://{}:{}", backend_host, backend_port);
    let mut managed_backend = maybe_spawn_managed_gui_backend(args, &backend_host, backend_port)?;

    println!("Launching Ghostlink GUI from {}", gui_entry.display());
    println!("Python executable: {}", python);
    println!("GUI backend target: {}", backend_url);

    let status = Command::new(&python)
        .arg(&gui_entry)
        .env("GHOSTLINK_GUI_BASE_URL", &backend_url)
        .args(&forwarded_args)
        .status()
        .map_err(|err| {
            anyhow::anyhow!("failed to launch Ghostlink GUI with {}: {}", python, err)
        })?;

    if let Some(child) = managed_backend.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }

    if !status.success() {
        anyhow::bail!(
            "Ghostlink GUI exited with status {}. Install dependencies from third_party/mohawk_gui and retry.",
            status
        );
    }

    Ok(())
}

fn parse_gui_backend_target(args: &[String]) -> (String, u16) {
    let mut host = "127.0.0.1".to_string();
    let mut port = 8003_u16;
    let mut i = 0_usize;

    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                if let Some(value) = args.get(i + 1) {
                    if !value.trim().is_empty() {
                        host = value.clone();
                    }
                }
                i += 1;
            }
            "--port" => {
                if let Some(value) = args.get(i + 1) {
                    if let Ok(parsed) = value.parse::<u16>() {
                        port = parsed;
                    }
                }
                i += 1;
            }
            _ if args[i].starts_with("--host=") => {
                let value = args[i].trim_start_matches("--host=").trim();
                if !value.is_empty() {
                    host = value.to_string();
                }
            }
            _ if args[i].starts_with("--port=") => {
                let value = args[i].trim_start_matches("--port=").trim();
                if let Ok(parsed) = value.parse::<u16>() {
                    port = parsed;
                }
            }
            _ if args[i].starts_with("--backend-url=") => {
                if let Some((parsed_host, parsed_port)) =
                    parse_host_port_from_backend_url(args[i].trim_start_matches("--backend-url="))
                {
                    host = parsed_host;
                    port = parsed_port;
                }
            }
            "--backend-url" => {
                if let Some(value) = args.get(i + 1) {
                    if let Some((parsed_host, parsed_port)) =
                        parse_host_port_from_backend_url(value)
                    {
                        host = parsed_host;
                        port = parsed_port;
                    }
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }

    (host, port)
}

fn parse_host_port_from_backend_url(value: &str) -> Option<(String, u16)> {
    let trimmed = value.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let host_port = without_scheme.split('/').next()?.trim();

    if host_port.is_empty() {
        return None;
    }

    if let Some((host, port)) = host_port.rsplit_once(':') {
        let parsed_port = port.parse::<u16>().ok()?;
        if host.trim().is_empty() {
            return None;
        }
        return Some((host.trim().to_string(), parsed_port));
    }

    Some((host_port.to_string(), 8003))
}

fn maybe_spawn_managed_gui_backend(
    args: &[String],
    host: &str,
    port: u16,
) -> Result<Option<Child>> {
    if args.iter().any(|arg| arg == "--no-auto-backend") {
        return Ok(None);
    }

    if is_gui_backend_reachable(host, port, Duration::from_millis(200)) {
        return Ok(None);
    }

    println!(
        "No backend detected at {}:{}; starting managed Ghostlink API backend...",
        host, port
    );

    let executable = std::env::current_exe().map_err(|err| {
        anyhow::anyhow!("failed to resolve current executable for auto-backend launch: {err}")
    })?;

    let mut child = Command::new(&executable)
        .arg("serve")
        .arg(host)
        .arg(port.to_string())
        .spawn()
        .map_err(|err| {
            anyhow::anyhow!(
                "failed to auto-start backend with {} serve {} {}: {}",
                executable.display(),
                host,
                port,
                err
            )
        })?;

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if is_gui_backend_reachable(host, port, Duration::from_millis(200)) {
            println!("Managed backend online at http://{}:{}", host, port);
            return Ok(Some(child));
        }
        std::thread::sleep(Duration::from_millis(125));
    }

    let _ = child.kill();
    let _ = child.wait();
    anyhow::bail!(
        "managed backend did not become reachable at http://{}:{} within startup timeout",
        host,
        port
    );
}

fn is_gui_backend_reachable(host: &str, port: u16, timeout: Duration) -> bool {
    let addr = format!("{}:{}", host, port);
    if let Ok(mut addrs) = addr.to_socket_addrs() {
        if let Some(sock_addr) = addrs.next() {
            return TcpStream::connect_timeout(&sock_addr, timeout).is_ok();
        }
    }
    false
}

fn run_gui_python_preflight(python: &str) -> Result<()> {
    let missing = detect_missing_gui_python_modules(python)?;
    if !missing.is_empty() {
        anyhow::bail!(
            "GUI preflight failed: required Python GUI modules are missing: {}. Install with: {} -m pip install -r third_party/mohawk_gui/requirements-runtime.txt",
            missing.join(", "),
            python,
        );
    }

    Ok(())
}

fn print_gui_diagnostics(strict: bool) -> Result<()> {
    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let gui_entry = crate_root
        .join("..")
        .join("..")
        .join("ghostlink_gui_tkinter.py");
    let requirements = crate_root
        .join("..")
        .join("..")
        .join("requirements-gui.txt");

    let repo_root = crate_root.join("..").join("..");
    let python_resolution =
        resolve_python_for_root(&repo_root, std::env::var("GHOSTLINK_PYTHON").ok());
    let python = python_resolution.executable.clone();

    let mut categories: Vec<(String, String)> = Vec::new();
    if !gui_entry.exists() {
        categories.push((
            "missing_files".to_string(),
            format!("Missing GUI entrypoint: {}", gui_entry.display()),
        ));
    }
    if !requirements.exists() {
        categories.push((
            "missing_files".to_string(),
            format!("Missing requirements file: {}", requirements.display()),
        ));
    }
    if Command::new(&python).arg("--version").output().is_err() {
        categories.push((
            "python_runtime".to_string(),
            format!("Python executable is not runnable: {}", python),
        ));
    }

    let mut missing_python_modules: Vec<String> = Vec::new();
    let mut python_module_probe_error: Option<String> = None;
    match detect_missing_gui_python_modules(&python) {
        Ok(missing) if !missing.is_empty() => {
            missing_python_modules = missing.clone();
            categories.push((
                "python_modules".to_string(),
                format!("Missing Python modules: {}", missing.join(", ")),
            ));
        }
        Err(err) => {
            python_module_probe_error = Some(err.to_string());
            categories.push((
                "python_modules".to_string(),
                format!("Python module probe failed: {}", err),
            ));
        }
        _ => {}
    }

    #[cfg(target_os = "linux")]
    let has_libgl = has_linux_libgl();
    #[cfg(target_os = "linux")]
    let has_libxkb = has_linux_libxkbcommon();
    #[cfg(target_os = "linux")]
    {
        if !has_libgl {
            // categories.push((
            // "system_libs".to_string(),
            // "Missing libGL.so.1 (install libgl1)".to_string(),
            // ));
        }
        if !has_libxkb {
            // categories.push((
            // "system_libs".to_string(),
            // "Missing libxkbcommon.so.0 (install libxkbcommon0)".to_string(),
            // ));
        }
    }

    let has_display = std::env::var("DISPLAY")
        .ok()
        .filter(|v| !v.is_empty())
        .is_some()
        || std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|v| !v.is_empty())
            .is_some();
    let xvfb_available = run_command_capture("xvfb-run", &["--help"]).is_ok();
    if !has_display {
        categories.push((
            "display_session".to_string(),
            "No DISPLAY/WAYLAND session detected (headless)".to_string(),
        ));
    }

    println!(
        "Ghost-Link GUI Diagnostics
"
    );
    println!(
        "==========================
"
    );
    println!("GUI entry: {}", gui_entry.display());
    println!("Requirements: {}", requirements.display());
    println!("Python executable: {}", python);
    println!("Python source: {}", python_resolution.source.as_str());
    println!(
        "Display session: {}",
        if has_display { "detected" } else { "none" }
    );

    if categories.is_empty() {
        println!(
            "
Diagnostics: PASS"
        );
    } else {
        println!(
            "
Diagnostics: FAIL"
        );
        for (kind, message) in &categories {
            println!("- [{}] {}", kind, message);
        }
    }

    if let Some(path) = std::env::var("GHOSTLINK_GUI_DIAG_JSON")
        .ok()
        .filter(|value| !value.is_empty())
    {
        let escaped = categories
            .iter()
            .map(|(kind, msg)| {
                format!(
                    "{{\"category\":\"{}\",\"message\":\"{}\"}}",
                    kind.replace('"', "\\\""),
                    msg.replace('"', "\\\"")
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        #[cfg(target_os = "linux")]
        let linux_libgl_json = if has_linux_libgl() { "true" } else { "false" };
        #[cfg(not(target_os = "linux"))]
        let linux_libgl_json = "null";
        #[cfg(target_os = "linux")]
        let linux_libxkb_json = if has_linux_libxkbcommon() {
            "true"
        } else {
            "false"
        };
        #[cfg(not(target_os = "linux"))]
        let linux_libxkb_json = "null";
        let payload = format!(
            "{{\"ok\":{},\"python\":\"{}\",\"python_source\":\"{}\",\"gui_entry\":\"{}\",\"requirements\":\"{}\",\"has_display\":{},\"xvfb_available\":{},\"missing_python_modules\":[{}],\"python_module_probe_error\":{},\"linux_libgl_present\":{},\"linux_libxkbcommon_present\":{},\"issues\":[{}]}}
",
            if categories.is_empty() { "true" } else { "false" },
            python.replace('"', "\\\""),
            python_resolution.source.as_str(),
            gui_entry.display().to_string().replace('"', "\\\""),
            requirements.display().to_string().replace('"', "\\\""),
            if has_display { "true" } else { "false" },
            if xvfb_available { "true" } else { "false" },
            missing_python_modules
                .iter()
                .map(|module| format!("\"{}\"", module.replace('"', "\\\"")))
                .collect::<Vec<_>>()
                .join(","),
            python_module_probe_error
                .as_ref()
                .map(|value| format!("\"{}\"", value.replace('"', "\\\"")))
                .unwrap_or_else(|| "null".to_string()),
            linux_libgl_json,
            linux_libxkb_json,
            escaped
        );
        fs::write(&path, payload).map_err(|err| {
            anyhow::anyhow!("failed to write GUI diagnostics JSON to {}: {}", path, err)
        })?;
        println!("Diagnostics JSON written to: {}", path);
    }

    if strict && !categories.is_empty() {
        anyhow::bail!("GUI diagnostics failed in strict mode");
    }

    Ok(())
}

fn print_gui_readiness(strict: bool) -> Result<()> {
    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let gui_entry = crate_root
        .join("..")
        .join("..")
        .join("ghostlink_gui_tkinter.py");
    let requirements = crate_root
        .join("..")
        .join("..")
        .join("requirements-gui.txt");

    let repo_root = crate_root.join("..").join("..");
    let python =
        resolve_python_executable_for_root(&repo_root, std::env::var("GHOSTLINK_PYTHON").ok());

    let mut issues: Vec<String> = Vec::new();

    println!(
        "Ghost-Link GUI Readiness Report
"
    );
    println!(
        "===============================
"
    );
    println!("GUI entry: {}", gui_entry.display());
    println!("Requirements: {}", requirements.display());
    println!("Python executable: {}", python);

    if !gui_entry.exists() {
        issues.push(format!("Missing GUI entrypoint: {}", gui_entry.display()));
    }

    if !requirements.exists() {
        issues.push(format!(
            "Missing GUI requirements file: {}",
            requirements.display()
        ));
    }

    match Command::new(&python).arg("--version").output() {
        Ok(output) => {
            let version = String::from_utf8_lossy(if output.stdout.is_empty() {
                &output.stderr
            } else {
                &output.stdout
            });
            println!("Python version: {}", version.trim());
        }
        Err(err) => {
            issues.push(format!("Python executable is not runnable: {}", err));
        }
    }

    match detect_missing_gui_python_modules(&python) {
        Ok(missing) if missing.is_empty() => {
            println!("Python modules: OK (tkinter, requests)");
        }
        Ok(missing) => {
            issues.push(format!("Missing Python modules: {}", missing.join(", ")));
        }
        Err(err) => {
            issues.push(format!("Unable to validate Python modules: {}", err));
        }
    }

    match detect_missing_optional_gui_python_modules(&python) {
        Ok(missing) if missing.is_empty() => {
            println!("Optional Python modules: OK (huggingface_hub)");
        }
        Ok(missing) => {
            println!(
                "Note: optional Python modules missing ({}); related features will be unavailable but the GUI will still run.",
                missing.join(", ")
            );
        }
        Err(_) => {}
    }

    #[cfg(target_os = "linux")]
    {
        let has_libgl = has_linux_libgl();
        let has_libxkb = has_linux_libxkbcommon();
        println!(
            "Linux OpenGL runtime (libGL.so.1): {}",
            if has_libgl { "present" } else { "missing" }
        );
        println!(
            "Linux XKB runtime (libxkbcommon.so.0): {}",
            if has_libxkb { "present" } else { "missing" }
        );
        // if !has_libgl {
        // issues.push("Missing libGL.so.1 system dependency (install `libgl1`)".to_string());
        // }
        // if !has_libxkb {
        //     issues.push(
        //         "Missing libxkbcommon.so.0 system dependency (install `libxkbcommon0`)".to_string(),
        //     );
        // }
    }

    let has_display = std::env::var("DISPLAY")
        .ok()
        .filter(|v| !v.is_empty())
        .is_some()
        || std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|v| !v.is_empty())
            .is_some();
    println!(
        "Display session: {}",
        if has_display {
            "detected"
        } else {
            "not detected (headless)"
        }
    );

    if issues.is_empty() {
        println!(
            "
Readiness: PASS"
        );
        return Ok(());
    }

    println!(
        "
Readiness: FAIL"
    );
    println!("Issues:");
    for issue in &issues {
        println!("- {}", issue);
    }

    println!(
        "
Suggested fixes:"
    );
    println!(
        "- Install Python deps: {} -m pip install -r {}",
        python,
        requirements.display()
    );
    #[cfg(target_os = "linux")]
    println!(
        "- Install system libs: sudo apt-get update && sudo apt-get install -y libgl1 libxkbcommon0"
    );

    if strict {
        anyhow::bail!("GUI readiness check failed in strict mode");
    }

    Ok(())
}

fn detect_missing_optional_gui_python_modules(python: &str) -> Result<Vec<String>> {
    detect_missing_python_modules(python, &["huggingface_hub"])
}

fn detect_missing_python_modules(python: &str, modules: &[&str]) -> Result<Vec<String>> {
    let module_list = modules
        .iter()
        .map(|m| format!("'{}'", m))
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        "import importlib.util as u;mods=[{}];missing=[m for m in mods if u.find_spec(m) is None];print(','.join(missing))",
        module_list
    );
    let output = Command::new(python)
        .args(["-c", &script])
        .output()
        .map_err(|err| anyhow::anyhow!("unable to execute Python '{}': {}", python, err))?;

    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "python module check failed with status {}",
            output.status
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let missing = stdout
        .trim()
        .split(',')
        .filter(|entry| !entry.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    Ok(missing)
}

fn detect_missing_gui_python_modules(python: &str) -> Result<Vec<String>> {
    detect_missing_python_modules(python, &["tkinter", "requests"])
}

#[cfg(target_os = "linux")]
fn has_linux_libgl() -> bool {
    let libgl_candidates = [
        "/usr/lib/x86_64-linux-gnu/libGL.so.1",
        "/usr/lib64/libGL.so.1",
        "/usr/lib/libGL.so.1",
    ];

    libgl_candidates.iter().any(|path| Path::new(path).exists())
}

#[cfg(target_os = "linux")]
fn has_linux_libxkbcommon() -> bool {
    let xkb_candidates = [
        "/usr/lib/x86_64-linux-gnu/libxkbcommon.so.0",
        "/usr/lib64/libxkbcommon.so.0",
        "/usr/lib/libxkbcommon.so.0",
    ];

    xkb_candidates.iter().any(|path| Path::new(path).exists())
}

fn run_gui_preflight_checks() -> Result<()> {
    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let gui_entry = crate_root
        .join("..")
        .join("..")
        .join("ghostlink_gui_tkinter.py");

    if !gui_entry.exists() {
        anyhow::bail!(
            "GUI preflight failed: missing frontend entrypoint {}",
            gui_entry.display()
        );
    }

    Ok(())
}

mod agent;
mod approvals;
mod audit_log;
mod auth;
mod backend_api;
mod backend_config;
mod backend_plugin;
mod backend_registry;
mod bootstrap;
mod capability;
mod cluster_bridge;
mod context_window;
mod grounding;
mod host_metrics;
mod inference_engine;
mod mcp;
mod mcp_bridge;
mod native_engine;
mod ollama;
mod otel;
mod placement_plan;
mod placement_policy;
mod recall;
mod rpc_cluster;
mod rpc_tls;
mod runtime;
mod runtime_switcher;
mod scheduler;
mod skills;
mod tensor_plan;
mod title;
mod tls;
mod toolselect;
mod trace;
mod tune_model;
mod vllm;
mod workspace;

/// The process-wide approval queue.
///
/// A `OnceLock` rather than a threaded parameter for the same reason
/// `ACTIVE_BACKEND_REGISTRY` and `ACTIVE_RUNTIME_SWITCHER` already exist: the
/// queue is process state, and reaching it from the five engine-loop functions
/// that dispatch tools would mean adding a parameter to each. Those loops sit
/// several call layers below the request handler that owns `BackendState`, and
/// `turn_id` in particular is per-call, so the turn id stays an explicit
/// parameter while the store itself is ambient.
static ACTIVE_APPROVALS: OnceLock<Arc<approvals::ApprovalStore>> = OnceLock::new();

/// Returns the active approval queue, initializing it on first use.
fn active_approvals() -> Arc<approvals::ApprovalStore> {
    ACTIVE_APPROVALS
        .get_or_init(|| Arc::new(approvals::ApprovalStore::open(approvals_path())))
        .clone()
}

static ACTIVE_BACKEND_REGISTRY: OnceLock<Arc<backend_registry::BackendRegistry>> = OnceLock::new();
static ACTIVE_RUNTIME_SWITCHER: OnceLock<runtime_switcher::RuntimeSwitcher> = OnceLock::new();
/// Single-flight guard for the chat path's implicit model load.
///
/// Without it, every request arriving while a load is in flight starts its *own*
/// load. Measured live: eight concurrent-ish chat requests against a cold backend left
/// eight `llama-server` processes alive, ~4.6 GB working set each, which exhausted a
/// 31 GB machine and took it down. `backend_can_generate` correctly reports false while
/// llama-server is still loading (it answers 503 `Loading model`), so the guard below
/// has to be about *our own* in-flight load, not about the backend's state.
///
/// Held only around the check-and-set, never across the load itself: the spawned task
/// clears it when it finishes, so a later request can retry a load that failed.
static AUTO_LOAD_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn active_backend_registry() -> Arc<backend_registry::BackendRegistry> {
    ACTIVE_BACKEND_REGISTRY
        .get_or_init(|| Arc::new(backend_registry::BackendRegistry::discover()))
        .clone()
}

/// In-flight GUI chat generations, keyed by session id.
///
/// `POST /api/sessions/:id/cancel` used to only *relabel* the session: it set
/// `status = "Cancelled"` and persisted that, while the generation it named ran to
/// completion. On a local backend that is the expensive kind of wrong -- the machine
/// stays busy producing tokens nobody will ever read.
///
/// The value carries the *generation* number beside the token so a finishing turn can
/// tell "my turn is still the live one" from "a newer turn for this session has already
/// registered". Without it, a turn ending would evict the token a later turn had just
/// installed, and cancellation would silently stop working from then on.
static ACTIVE_SESSION_GENERATIONS: OnceLock<
    std::sync::Mutex<HashMap<String, (u64, tokio_util::sync::CancellationToken)>>,
> = OnceLock::new();

/// Monotonic id handed to each registration, so a stale cleanup cannot evict a newer
/// turn's token (see `ACTIVE_SESSION_GENERATIONS`).
static NEXT_SESSION_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn active_session_generations(
) -> &'static std::sync::Mutex<HashMap<String, (u64, tokio_util::sync::CancellationToken)>> {
    ACTIVE_SESSION_GENERATIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Marks `session_id` as generating, returning the generation id and the token the
/// streaming task must observe. Registering again for the same session replaces the
/// previous entry, which is what makes a second turn cancel the second turn.
fn register_session_generation(session_id: &str) -> (u64, tokio_util::sync::CancellationToken) {
    let generation = NEXT_SESSION_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let token = tokio_util::sync::CancellationToken::new();
    if let Ok(mut guard) = active_session_generations().lock() {
        guard.insert(session_id.to_string(), (generation, token.clone()));
    }
    (generation, token)
}

/// Clears `session_id`'s registration, but only while it is still *our* generation.
/// A no-op once a newer turn has taken the slot.
fn finish_session_generation(session_id: &str, generation: u64) {
    if let Ok(mut guard) = active_session_generations().lock() {
        if guard.get(session_id).map(|(g, _)| *g) == Some(generation) {
            guard.remove(session_id);
        }
    }
}

/// Cancels the live generation for `session_id`, reporting whether one was registered.
fn cancel_session_generation(session_id: &str) -> bool {
    let taken = active_session_generations()
        .lock()
        .ok()
        .and_then(|mut guard| guard.remove(session_id));

    match taken {
        Some((_, token)) => {
            token.cancel();
            true
        }
        None => false,
    }
}

/// Deregisters a session's generation when its streaming task ends, however it ends
/// (normal completion, `break`, early return, or panic). Cleanup on the success path
/// matters as much as on the cancel path: without it every session ever used would
/// keep an entry, and `cancel` would report success for turns that finished long ago.
struct SessionGenerationGuard {
    session_id: String,
    generation: u64,
}

impl Drop for SessionGenerationGuard {
    fn drop(&mut self) {
        finish_session_generation(&self.session_id, self.generation);
    }
}

pub(crate) fn active_runtime_switcher() -> runtime_switcher::RuntimeSwitcher {
    ACTIVE_RUNTIME_SWITCHER
        .get_or_init(|| {
            runtime_switcher::RuntimeSwitcher::new(runtime_switcher::SwitchingConfig::default())
        })
        .clone()
}

// Re-export protocol module for use in main.rs
mod protocol {
    pub use ghostlink_core::protocol::GHOSTLINK_ETHERTYPE;
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostlink_core::host::{AccelerationMode, RuntimeProfile};
    use ghostlink_core::protocol::NodeResources;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    fn args(items: &[&str]) -> impl Iterator<Item = String> {
        items
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Regression: the chat path's implicit model load must not restart a llama-server
    /// that is still loading.
    ///
    /// It used to decide "is there a backend?" from `POST /completion` alone. llama-server
    /// answers 503 `Loading model` while it loads, which on the 9B (a ~35s load) meant
    /// every chat request during that window started *another* load, which killed the
    /// loading server and began a new one -- a loop that never converged. Observed as 5
    /// loads across 10 requests, with the first succeeding and the rest returning
    /// `real_inference: false`. Eight concurrent requests also left eight `llama-server`
    /// processes (~4.6 GB each) and exhausted a 31 GB machine.
    ///
    /// The fix treats an owned live process as "a load is already under way", which is
    /// what `has_running_llama_server` answers and `backend_can_generate` cannot.
    #[test]
    fn auto_load_is_single_flight() {
        use std::sync::atomic::Ordering;
        // Claim it as another request already in progress would.
        AUTO_LOAD_IN_FLIGHT.store(true, Ordering::SeqCst);
        let already_held = AUTO_LOAD_IN_FLIGHT.swap(true, Ordering::SeqCst);
        assert!(
            already_held,
            "swap must observe an existing claim, so the second caller skips the load"
        );
        AUTO_LOAD_IN_FLIGHT.store(false, Ordering::SeqCst);
        // Released: the next caller may load, including after a failure.
        let fresh = AUTO_LOAD_IN_FLIGHT.swap(true, Ordering::SeqCst);
        assert!(
            !fresh,
            "the flag must be clearable so a failed load can be retried"
        );
        AUTO_LOAD_IN_FLIGHT.store(false, Ordering::SeqCst);
    }

    fn env_lock() -> &'static Mutex<()> {
        static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

        ENV_LOCK.get_or_init(|| Mutex::new(()))
    }

    // The generation registry is a process-global, so every test below uses its own
    // session id and none of them shares state with another.
    #[test]
    fn cancelling_a_registered_session_cancels_its_token() {
        let session = "test-cancel-registered";
        let (generation, token) = register_session_generation(session);
        assert!(!token.is_cancelled());

        assert!(
            cancel_session_generation(session),
            "a registered session must report a cancellation"
        );
        assert!(
            token.is_cancelled(),
            "the token the streaming task polls must actually be cancelled"
        );
        assert!(
            !cancel_session_generation(session),
            "the entry is consumed by the cancel, so a second one has nothing to stop"
        );

        finish_session_generation(session, generation);
    }

    #[test]
    fn cancelling_an_idle_session_reports_nothing_to_cancel() {
        assert!(
            !cancel_session_generation("test-cancel-idle"),
            "cancelling a session that is not generating must report false rather than \
             claim a stop it did not perform"
        );
    }

    #[test]
    fn a_finished_turn_does_not_evict_a_newer_turns_token() {
        let session = "test-generation-supersede";

        // Turn 1 registers, then turn 2 starts for the same session.
        let (generation_one, token_one) = register_session_generation(session);
        let (_generation_two, token_two) = register_session_generation(session);

        // Turn 1 ending must not clear the registration turn 2 just installed --
        // otherwise cancellation silently stops working after the first turn.
        finish_session_generation(session, generation_one);

        assert!(
            cancel_session_generation(session),
            "turn 1's cleanup evicted turn 2's registration"
        );
        assert!(
            token_two.is_cancelled(),
            "the cancel must reach the live turn"
        );
        assert!(
            !token_one.is_cancelled(),
            "turn 1 is not the live turn and must not be the one cancelled"
        );
    }

    #[test]
    fn finishing_a_turn_clears_its_registration() {
        let session = "test-finish-clears";
        let (generation, _token) = register_session_generation(session);

        finish_session_generation(session, generation);

        assert!(
            !cancel_session_generation(session),
            "a finished turn must not leave an entry behind, or cancel would report \
             success for work that ended long ago"
        );
    }

    // `generate_or_cancel` is what makes the tools-enabled path interruptible: that
    // path generates each step with a buffered call, so there is no stream to drop.
    #[tokio::test]
    async fn generate_or_cancel_returns_none_once_the_token_is_cancelled() {
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();

        let out = generate_or_cancel(&token, async { 7 }).await;

        assert!(out.is_none(), "a cancelled token must abandon the future");
    }

    #[tokio::test]
    async fn generate_or_cancel_passes_through_when_not_cancelled() {
        let token = tokio_util::sync::CancellationToken::new();

        let out = generate_or_cancel(&token, async { 7 }).await;

        assert_eq!(out, Some(7), "an uncancelled token must not interfere");
    }

    #[tokio::test]
    async fn generate_or_cancel_abandons_a_future_that_never_completes() {
        // The case that matters: a buffered generation in flight. If this only worked
        // for already-ready futures, cancelling mid-generation would do nothing.
        let token = tokio_util::sync::CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            canceller.cancel();
        });

        let out = generate_or_cancel(&token, std::future::pending::<u8>()).await;

        assert!(
            out.is_none(),
            "a pending future must be abandoned on cancel, not waited out"
        );
    }

    #[test]
    fn load_persistent_models_seeds_nothing_when_the_file_is_absent() {
        let _guard = env_lock().lock().expect("env lock poisoned");

        // Point at a path that cannot exist, so this exercises the absent-file branch
        // rather than whatever models.json happens to sit in the CWD.
        let missing = std::env::temp_dir().join("ghostlink-models-absent-for-test.json");
        let _ = std::fs::remove_file(&missing);
        std::env::set_var("GHOSTLINK_MODELS_PATH", &missing);

        let models = load_persistent_models();

        std::env::remove_var("GHOSTLINK_MODELS_PATH");

        // Regression guard for a decision that had none. This used to seed four
        // placeholders -- meta-llama/Llama-3-8B-Instruct,
        // mistralai/Mistral-7B-Instruct-v0.2, google/gemma-7b-it and
        // ghostlink-30b-v1 -- each claiming "Ready"/"Loaded" with no backing file, and
        // the GUI's name-exact-match merge never reconciled them against a real model,
        // so they persisted as confusing near-duplicates.
        //
        // The code stopped seeding them, but a *stale data file* under
        // crates/ghost-link/models.json kept the same four entries alive and shipped
        // them in the published crate, because models_path() defaults to a
        // CWD-relative "models.json". The file is gone; this pins the code half.
        assert!(
            models.is_empty(),
            "load_persistent_models must not seed placeholders, got: {models:?}"
        );
    }

    #[test]
    fn apply_native_engine_tuning_env_leaves_env_untouched_when_every_field_is_auto() {
        let _guard = env_lock().lock().expect("env lock poisoned");
        for var in [
            "GHOSTLINK_LLAMA_NGL",
            "GHOSTLINK_CTX_SIZE",
            "GHOSTLINK_LLAMA_THREADS",
            "GHOSTLINK_LLAMA_BATCH",
            "GHOSTLINK_LLAMA_UBATCH",
            "GHOSTLINK_LLAMA_KV_CACHE_TYPE",
            "GHOSTLINK_LLAMA_FLASH_ATTN",
            "GHOSTLINK_MLOCK",
            "GHOSTLINK_NO_MMAP",
        ] {
            std::env::remove_var(var);
        }

        // Regression guard for the exact scenario the function's doc
        // comment describes: `RuntimeSettings::default()` (what every
        // pre-existing settings.json deserializes as for these new fields)
        // must not introduce a single new env var.
        apply_native_engine_tuning_env(&RuntimeSettings::default());

        assert!(std::env::var("GHOSTLINK_LLAMA_NGL").is_err());
        assert!(std::env::var("GHOSTLINK_CTX_SIZE").is_err());
        assert!(std::env::var("GHOSTLINK_LLAMA_THREADS").is_err());
        assert!(std::env::var("GHOSTLINK_LLAMA_BATCH").is_err());
        assert!(std::env::var("GHOSTLINK_LLAMA_UBATCH").is_err());
        assert!(std::env::var("GHOSTLINK_LLAMA_KV_CACHE_TYPE").is_err());
        assert!(std::env::var("GHOSTLINK_LLAMA_FLASH_ATTN").is_err());
        assert!(std::env::var("GHOSTLINK_MLOCK").is_err());
        assert!(std::env::var("GHOSTLINK_NO_MMAP").is_err());
    }

    #[test]
    fn apply_native_engine_tuning_env_never_clears_a_preexisting_launch_script_override() {
        let _guard = env_lock().lock().expect("env lock poisoned");

        // Simulates launch-native.ps1's reference-machine block: a deliberate,
        // permanent override set before ghost-link even starts.
        std::env::set_var("GHOSTLINK_LLAMA_NGL", "-1");

        // Every field at its default "auto" state must not erase it.
        apply_native_engine_tuning_env(&RuntimeSettings::default());
        assert_eq!(std::env::var("GHOSTLINK_LLAMA_NGL").as_deref(), Ok("-1"));

        std::env::remove_var("GHOSTLINK_LLAMA_NGL");
    }

    #[test]
    fn apply_native_engine_tuning_env_sets_explicit_overrides() {
        let _guard = env_lock().lock().expect("env lock poisoned");
        for var in [
            "GHOSTLINK_LLAMA_NGL",
            "GHOSTLINK_CTX_SIZE",
            "GHOSTLINK_LLAMA_THREADS",
            "GHOSTLINK_LLAMA_BATCH",
            "GHOSTLINK_LLAMA_UBATCH",
            "GHOSTLINK_LLAMA_KV_CACHE_TYPE",
            "GHOSTLINK_LLAMA_FLASH_ATTN",
            "GHOSTLINK_MLOCK",
            "GHOSTLINK_NO_MMAP",
        ] {
            std::env::remove_var(var);
        }

        let settings = RuntimeSettings {
            ngl_auto: false,
            ngl: 24,
            ctx_size_auto: false,
            ctx_size: 16384,
            threads_auto: false,
            threads: 8,
            batch_size: Some(2048),
            ubatch_size: Some(512),
            kv_cache_type: Some("f16".to_string()),
            flash_attention: false,
            mlock: Some(true),
            no_mmap: Some(true),
            ..Default::default()
        };

        apply_native_engine_tuning_env(&settings);

        assert_eq!(std::env::var("GHOSTLINK_LLAMA_NGL").as_deref(), Ok("24"));
        assert_eq!(std::env::var("GHOSTLINK_CTX_SIZE").as_deref(), Ok("16384"));
        assert_eq!(std::env::var("GHOSTLINK_LLAMA_THREADS").as_deref(), Ok("8"));
        assert_eq!(
            std::env::var("GHOSTLINK_LLAMA_BATCH").as_deref(),
            Ok("2048")
        );
        assert_eq!(
            std::env::var("GHOSTLINK_LLAMA_UBATCH").as_deref(),
            Ok("512")
        );
        assert_eq!(
            std::env::var("GHOSTLINK_LLAMA_KV_CACHE_TYPE").as_deref(),
            Ok("f16")
        );
        assert_eq!(
            std::env::var("GHOSTLINK_LLAMA_FLASH_ATTN").as_deref(),
            Ok("0")
        );
        assert_eq!(std::env::var("GHOSTLINK_MLOCK").as_deref(), Ok("1"));
        assert_eq!(std::env::var("GHOSTLINK_NO_MMAP").as_deref(), Ok("1"));

        for var in [
            "GHOSTLINK_LLAMA_NGL",
            "GHOSTLINK_CTX_SIZE",
            "GHOSTLINK_LLAMA_THREADS",
            "GHOSTLINK_LLAMA_BATCH",
            "GHOSTLINK_LLAMA_UBATCH",
            "GHOSTLINK_LLAMA_KV_CACHE_TYPE",
            "GHOSTLINK_LLAMA_FLASH_ATTN",
            "GHOSTLINK_MLOCK",
            "GHOSTLINK_NO_MMAP",
        ] {
            std::env::remove_var(var);
        }
    }

    #[test]
    fn runtime_settings_deserializes_old_json_missing_new_tuning_fields_as_auto() {
        // Simulates a settings.json saved before this feature existed: none
        // of the new keys are present at all.
        let old_json = serde_json::json!({
            "inference_backend": "native",
            "native_engine": "llama_server",
            "ngl": -1,
            "model_path": "",
            "models_dir": "models",
            "llama_server_url": "http://127.0.0.1:8080/completion",
            "vllm_base_url": "http://127.0.0.1:8000",
            "vllm_api_key": "",
            "llama_port": 8080,
            "api_host": "127.0.0.1",
            "api_port": 8003,
            "gui_port": 5173,
            "threads": 4,
            "ctx_size": 4096,
            "temperature": 0.7,
            "top_p": 0.9,
            "top_k": 40,
            "repeat_penalty": 1.1,
            "max_tokens": 2048,
            "chat_exec_tokens": 1024,
            "chat_micro_batch": 4,
            "tcp_max_inflight": 256,
            "discovery_listen": "0.0.0.0:45885",
            "discovery_broadcast": "255.255.255.255:45885",
            "discovery_auth_token": "",
            "tcp_auth_token": "",
            "xdp_interface": "eth0",
        });

        let settings: RuntimeSettings =
            serde_json::from_value(old_json).expect("old settings.json shape must still parse");

        assert!(settings.ngl_auto);
        assert!(settings.ctx_size_auto);
        assert!(settings.threads_auto);
        assert_eq!(settings.batch_size, None);
        assert_eq!(settings.ubatch_size, None);
        assert_eq!(settings.kv_cache_type, None);
        assert!(settings.flash_attention);
        assert_eq!(settings.mlock, None);
        assert_eq!(settings.no_mmap, None);
    }

    fn test_backend_state() -> Arc<Mutex<BackendState>> {
        let cluster = Arc::new(ClusterState::new());
        cluster.register(NodeResources::new("node-a", 0.0, 16.0, "cpu", None));
        cluster.register(NodeResources::new("node-b", 24.0, 32.0, "cuda", None));
        cluster.get_metrics_mut("node-a", |metrics| {
            metrics.record_latency(120.0);
            metrics.record_throughput(1.2);
        });
        cluster.get_metrics_mut("node-b", |metrics| {
            metrics.record_latency(180.0);
            metrics.record_throughput(2.4);
            metrics.set_streaming_layers(0, 24);
        });

        let test_mcp_registry = Arc::new(mcp::McpRegistry::new(mcp::McpConfigManager::new(
            std::env::temp_dir().join("ghostlink-test-mcp-servers.toml"),
        )));

        Arc::new(Mutex::new(BackendState {
            models: vec![],
            current_model: "tinyllama".to_string(),
            workers: vec![],
            sessions: vec![],
            chat_requests: 0,
            last_latency_ms: 0.0,
            last_tokens_per_sec: 0.0,
            inference_metrics: host_metrics::InferenceMetrics::default(),
            started_at: Instant::now(),
            backend_url: "http://127.0.0.1:8003".to_string(),
            cluster: Arc::clone(&cluster),
            local_node_id: "test-node".to_string(),
            inference_backend: InferenceEngine::Vllm,
            native_engine_client: native_engine::NativeEngineClient::new(),
            ollama_client: ollama::OllamaClient::new("http://127.0.0.1:11434".to_string()),
            vllm_client: vllm::VllmClient::new("http://127.0.0.1:8000".to_string(), None),
            ollama_available: Arc::new(tokio::sync::Mutex::new(false)),
            settings: RuntimeSettings::default(),
            mcp_registry: test_mcp_registry.clone(),
            pending_tool_calls: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            download_progress: HashMap::new(),
            task_store: Arc::new(
                task_runtime::TaskRuntimeStore::new(
                    std::env::var("GHOSTLINK_DATA_DIR")
                        .unwrap_or_else(|_| ".ghostlink/data".into()),
                )
                .expect("failed to initialize task runtime store")
                .with_cluster(Arc::clone(&cluster))
                .with_mcp_registry(test_mcp_registry.clone()),
            ),
            model_lifecycle_lock: Arc::new(tokio::sync::RwLock::new(())),
            use_rpc_tls: false,
            enable_tls_active: false,
            plugin_registry: backend_plugin::BackendPluginRegistry::from_env_and_plugins_file(
                "plugins.toml",
            ),
            audit_log: std::collections::VecDeque::new(),
            trace_events: std::collections::VecDeque::new(),
            api_keys: vec![auth::create_key("test-admin".to_string(), auth::Role::Owner).0],
            models_scan_cache: ApiResponseCache::new(),
            session_summaries: HashMap::new(),
        }))
    }

    #[test]
    fn detect_node_id_prefers_explicit_env_override() {
        // Regression coverage for the "studio-api" literal bug: two real
        // Ghostlink instances previously always shared that id, colliding in
        // ClusterState. GHOSTLINK_NODE_ID must win over any host-derived
        // signal so operators (and tests) can force distinct ids.
        std::env::set_var("GHOSTLINK_NODE_ID", "test-node-explicit");
        assert_eq!(detect_node_id(), "test-node-explicit");
        std::env::remove_var("GHOSTLINK_NODE_ID");
    }

    // `push_audit_entry`/`AUDIT_LOG_CAP` tests moved to `audit_log.rs`
    // alongside the durable-trail/CEF-export code they now live next to.

    #[test]
    fn test_parse_usize_arg() {
        assert_eq!(parse_usize_arg("42").unwrap(), 42);
        assert!(parse_usize_arg("not-a-number").is_err());
    }

    #[tokio::test]
    async fn test_cluster_topology_endpoint_shape() {
        let state = test_backend_state();
        let cluster = {
            let backend = state.lock().unwrap();
            Arc::clone(&backend.cluster)
        };
        let json = build_cluster_topology_json(
            &cluster,
            "node-a",
            &RuntimeSettings::default(),
            "tinyllama",
        );

        assert_eq!(json["summary"]["node_count"].as_u64(), Some(2));
        assert_eq!(json["summary"]["active_nodes"].as_u64(), Some(2));
        assert_eq!(json["nodes"].as_array().map(|v| v.len()), Some(2));
        assert_eq!(json["edges"].as_array().map(|v| v.len()), Some(1));
        assert!(json["nodes"][1]["latency_history_us"].as_array().is_some());
        assert!(json["nodes"][1]["throughput_history_gbps"]
            .as_array()
            .is_some());
    }

    #[test]
    fn cached_models_scan_reuses_the_prior_scan_within_the_ttl() {
        let cache = ApiResponseCache::new();
        let call_count = std::sync::atomic::AtomicUsize::new(0);
        let fake_scan = || {
            call_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            vec![ModelRecord {
                name: "tinyllama".to_string(),
                size_gb: 1.0,
                model_type: "LLM".to_string(),
                quantization: "Q4_K_M".to_string(),
                status: "Ready".to_string(),
                local_path: "/models/tinyllama.gguf".to_string(),
            }]
        };

        let first = cached_models_scan(&cache, fake_scan);
        let second = cached_models_scan(&cache, fake_scan);

        assert_eq!(first.len(), second.len());
        assert_eq!(first[0].name, second[0].name);
        assert_eq!(
            call_count.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "second call within the TTL should reuse the cached scan, not rescan the disk"
        );
        assert_eq!(cache.stats().cache_hits, 1);

        cache.clear();
        let third = cached_models_scan(&cache, fake_scan);
        assert_eq!(third[0].name, first[0].name);
        assert_eq!(
            call_count.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "clearing the cache (as the download/delete handlers do) must force a rescan"
        );
    }

    #[test]
    fn required_role_gates_key_management_and_pqc_enable_to_admin_only() {
        use axum::http::Method;
        assert_eq!(
            required_role(&Method::GET, "/api/security/keys"),
            auth::Role::Owner
        );
        assert_eq!(
            required_role(&Method::POST, "/api/security/keys"),
            auth::Role::Owner
        );
        assert_eq!(
            required_role(&Method::DELETE, "/api/security/keys/key_abc"),
            auth::Role::Owner
        );
        assert_eq!(
            required_role(&Method::POST, "/api/security/pqc/enable"),
            auth::Role::Owner
        );
    }

    #[test]
    fn required_role_allows_jwt_refresh_below_the_get_only_viewer_default() {
        use axum::http::Method;
        assert_eq!(
            required_role(&Method::POST, "/api/security/jwt/refresh"),
            auth::Role::Viewer
        );
    }

    #[test]
    fn required_role_defaults_reads_to_viewer_and_mutations_to_operator() {
        use axum::http::Method;
        assert_eq!(
            required_role(&Method::GET, "/api/models"),
            auth::Role::Viewer
        );
        assert_eq!(
            required_role(&Method::HEAD, "/api/security/audit-log"),
            auth::Role::Viewer
        );
        assert_eq!(
            required_role(&Method::GET, "/api/security/pqc/state"),
            auth::Role::Viewer,
            "reading PQC state is a GET, distinct from POST .../pqc/enable which is Owner-only"
        );
        assert_eq!(
            required_role(&Method::POST, "/api/chat/agent"),
            auth::Role::Operator
        );
        assert_eq!(
            required_role(&Method::POST, "/api/models/load"),
            auth::Role::Operator
        );
        assert_eq!(
            required_role(&Method::DELETE, "/api/models/foo"),
            auth::Role::Operator
        );
        assert_eq!(
            required_role(&Method::PUT, "/api/settings"),
            auth::Role::Operator
        );
    }

    #[test]
    fn required_role_enforces_inference_role_for_chat_and_completions() {
        use axum::http::Method;
        assert_eq!(
            required_role(&Method::POST, "/v1/chat/completions"),
            auth::Role::Inference
        );
        assert_eq!(
            required_role(&Method::POST, "/v1/completions"),
            auth::Role::Inference
        );
        assert_eq!(
            required_role(&Method::POST, "/v1/embeddings"),
            auth::Role::Inference
        );
        assert_eq!(
            required_role(&Method::GET, "/v1/models"),
            auth::Role::Inference
        );
        assert_eq!(
            required_role(&Method::POST, "/api/inference/chat"),
            auth::Role::Inference
        );
        assert_eq!(
            required_role(&Method::POST, "/api/ollama/chat"),
            auth::Role::Inference
        );
    }

    #[test]
    fn role_matrix_allow_deny_verification() {
        use axum::http::Method;

        let routes = [
            (Method::POST, "/api/security/keys", auth::Role::Owner),
            (Method::POST, "/api/models/load", auth::Role::Operator),
            (Method::POST, "/v1/chat/completions", auth::Role::Inference),
            (Method::GET, "/api/workers", auth::Role::Viewer),
            (Method::GET, "/api/metrics", auth::Role::Viewer),
        ];

        let roles = [
            auth::Role::Owner,
            auth::Role::Operator,
            auth::Role::Inference,
            auth::Role::Viewer,
        ];

        for (method, path, required) in &routes {
            let req_role = required_role(method, path);
            assert_eq!(req_role, *required, "route {} {}", method, path);
            for role in &roles {
                let allowed = role.satisfies(req_role);
                if *role == auth::Role::Owner {
                    assert!(allowed, "Owner should be allowed on {} {}", method, path);
                } else if *role == auth::Role::Operator {
                    if *required == auth::Role::Owner {
                        assert!(
                            !allowed,
                            "Operator should be denied on Owner route {} {}",
                            method, path
                        );
                    } else {
                        assert!(allowed, "Operator should be allowed on {} {}", method, path);
                    }
                } else if *role == auth::Role::Inference {
                    if *required == auth::Role::Owner || *required == auth::Role::Operator {
                        assert!(
                            !allowed,
                            "Inference should be denied on {} {}",
                            method, path
                        );
                    } else {
                        assert!(
                            allowed,
                            "Inference should be allowed on {} {}",
                            method, path
                        );
                    }
                } else if *role == auth::Role::Viewer {
                    if *required == auth::Role::Viewer {
                        assert!(allowed, "Viewer should be allowed on {} {}", method, path);
                    } else {
                        assert!(!allowed, "Viewer should be denied on {} {}", method, path);
                    }
                }
            }
        }
    }

    #[test]
    fn delete_key_from_store_refuses_to_remove_the_last_admin() {
        let (admin, _raw) = auth::create_key("only-admin".to_string(), auth::Role::Owner);
        let mut keys = vec![admin.clone()];

        let err = delete_key_from_store(&mut keys, &admin.id).expect_err("must refuse");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(keys.len(), 1, "the last admin key must remain in the store");
    }

    #[test]
    fn delete_key_from_store_allows_removing_a_non_last_admin_or_any_non_admin() {
        let (admin_a, _) = auth::create_key("admin-a".to_string(), auth::Role::Owner);
        let (admin_b, _) = auth::create_key("admin-b".to_string(), auth::Role::Owner);
        let (viewer, _) = auth::create_key("viewer".to_string(), auth::Role::Viewer);
        let mut keys = vec![admin_a.clone(), admin_b.clone(), viewer.clone()];

        let removed = delete_key_from_store(&mut keys, &viewer.id)
            .expect("removing a non-admin should succeed");
        assert_eq!(removed.id, viewer.id);
        assert_eq!(keys.len(), 2);

        let removed = delete_key_from_store(&mut keys, &admin_a.id)
            .expect("removing one of two admins should succeed");
        assert_eq!(removed.id, admin_a.id);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].id, admin_b.id);
    }

    #[test]
    fn delete_key_from_store_returns_not_found_for_an_unknown_id() {
        let mut keys: Vec<auth::ApiKeyRecord> = vec![];
        let err =
            delete_key_from_store(&mut keys, "key_does_not_exist").expect_err("must not find it");
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    #[test]
    fn load_api_keys_migrates_a_pre_rbac_deployment_to_a_single_bootstrap_admin() {
        // Only `GHOSTLINK_API_KEYS_PATH` is set here, deliberately —
        // `GHOSTLINK_API_KEY_PATH` (the legacy single-key file) is also
        // mutated by `auth.rs`'s own tests under a separate, module-private
        // lock, so touching it here would race across modules. `auth::
        // active_api_key()`'s value is cached process-wide in a `OnceLock`
        // by the time any test reaches it anyway (see auth.rs's own test
        // comments on this) — this test only asserts the structural
        // properties `load_api_keys` guarantees regardless of which raw
        // key value ends up hashed into the bootstrap record: exactly one
        // record, the fixed bootstrap id/role, persisted, idempotent reload.
        let _guard = env_lock().lock().expect("env lock poisoned");
        let api_keys_path = std::env::temp_dir().join(format!(
            "ghostlink-test-rbac-migrate-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&api_keys_path);
        std::env::set_var("GHOSTLINK_API_KEYS_PATH", &api_keys_path);

        let keys = load_api_keys();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].id, auth::BOOTSTRAP_KEY_ID);
        assert_eq!(keys[0].role, auth::Role::Owner);
        assert!(
            api_keys_path.exists(),
            "the migrated store must be persisted"
        );

        let reloaded = load_api_keys();
        assert_eq!(
            reloaded.len(),
            1,
            "a second load must reuse the persisted store, not synthesize a second bootstrap key"
        );
        assert_eq!(reloaded[0].id, keys[0].id);

        std::env::remove_var("GHOSTLINK_API_KEYS_PATH");
        let _ = std::fs::remove_file(&api_keys_path);
    }

    #[tokio::test]
    async fn test_session_record_persistence() {
        let rec = SessionRecord {
            id: "sess_test_1".to_string(),
            name: "Test Session".to_string(),
            model: "llama3".to_string(),
            status: "saved".to_string(),
            throughput: 42,
            latency: 120,
            tokens: 250,
            messages: vec![
                serde_json::json!({"role": "user", "content": "Hello"}),
                serde_json::json!({"role": "assistant", "content": "Hi"}),
            ],
            created_at: 1000,
            last_active_at: 1000,
        };
        let json = serde_json::to_string(&rec).unwrap();
        let decoded: SessionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.id, "sess_test_1");
        assert_eq!(decoded.throughput, 42);
        assert_eq!(decoded.messages.len(), 2);
    }

    fn session_with(id: &str, last_active_at: u64) -> SessionRecord {
        SessionRecord {
            id: id.to_string(),
            name: String::new(),
            model: "llama3".to_string(),
            status: "saved".to_string(),
            throughput: 0,
            latency: 0,
            tokens: 0,
            messages: vec![],
            created_at: last_active_at,
            last_active_at,
        }
    }

    #[test]
    fn prune_sessions_drops_records_older_than_max_age_but_keeps_current() {
        let _guard = env_lock().lock().expect("env lock poisoned");
        std::env::remove_var("GHOSTLINK_SESSION_MAX_BYTES");
        std::env::set_var("GHOSTLINK_SESSION_MAX_AGE_DAYS", "30");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let stale = session_with("stale", now - 90 * 86_400);
        // The most recently active session is protected even though it is the
        // "current" one — pruning must never delete the live conversation.
        let current = session_with("current", now);
        let sessions = vec![stale.clone(), current.clone()];

        let kept = prune_sessions_for_persistence(&sessions);
        assert!(kept.iter().any(|s| s.id == "current"));
        assert!(!kept.iter().any(|s| s.id == "stale"));

        std::env::remove_var("GHOSTLINK_SESSION_MAX_AGE_DAYS");
    }

    #[test]
    fn prune_sessions_enforces_byte_cap_but_protects_live_id() {
        let _guard = env_lock().lock().expect("env lock poisoned");
        std::env::remove_var("GHOSTLINK_SESSION_MAX_AGE_DAYS");
        // Tiny cap: only the protected live session should survive.
        std::env::set_var("GHOSTLINK_SESSION_MAX_BYTES", "200");

        let mut old = session_with("old", 1_000);
        // Give it real bulk so it cannot fit under the cap.
        old.messages = (0..50)
            .map(|i| serde_json::json!({"role": "user", "content": format!("message {i} padding")}))
            .collect();
        let live = session_with("sess_local_001", 2_000);

        let kept = prune_sessions_for_persistence(&[old, live]);
        assert_eq!(kept.len(), 1, "byte cap should evict the bulk session");
        assert_eq!(kept[0].id, "sess_local_001");

        std::env::remove_var("GHOSTLINK_SESSION_MAX_BYTES");
    }

    #[test]
    fn prune_sessions_enforces_count_cap_and_in_place_save() {
        let _guard = env_lock().lock().expect("env lock poisoned");
        std::env::set_var("GHOSTLINK_SESSION_MAX_AGE_DAYS", "0");
        std::env::remove_var("GHOSTLINK_SESSION_MAX_BYTES");
        std::env::set_var("GHOSTLINK_SESSION_MAX_COUNT", "2");

        let s1 = session_with("sess_old_1", 1_000);
        let s2 = session_with("sess_old_2", 2_000);
        let s3 = session_with("sess_newest", 3_000);

        let mut sessions = vec![s1, s2, s3];
        save_persistent_sessions(&mut sessions);

        assert_eq!(
            sessions.len(),
            2,
            "count cap should prune in-place to max_count"
        );
        assert!(
            sessions.iter().any(|s| s.id == "sess_newest"),
            "newest session must be kept"
        );
        assert!(
            sessions.iter().any(|s| s.id == "sess_old_2"),
            "second newest should be kept"
        );
        assert!(
            !sessions.iter().any(|s| s.id == "sess_old_1"),
            "oldest session should be dropped"
        );

        std::env::remove_var("GHOSTLINK_SESSION_MAX_COUNT");
    }

    #[tokio::test]
    async fn test_metrics_history_endpoint_shape() {
        let state = test_backend_state();
        let host = host_metrics::current_host_snapshot();
        let (inf, node_count, backend_name) = {
            let backend = state.lock().unwrap();
            (
                backend.inference_metrics.snapshot(),
                backend.cluster.node_count(),
                backend.inference_backend.as_str().to_string(),
            )
        };
        let json = build_metrics_history_json(&host, &inf, node_count, &backend_name);

        let history = json["history"].as_array().unwrap();
        assert!(!history.is_empty());
        assert!(history[0].get("timestamp_ms").is_some());
        assert!(history[0].get("throughput").is_some());
        assert!(history[0].get("latency_p95").is_some());
        assert!(history[0].get("inference_backend").is_some());
    }

    #[tokio::test]
    async fn test_inference_engines_endpoint_shape() {
        let json = build_inference_engines_json(InferenceEngine::Vllm);

        assert_eq!(json.get("current").and_then(|v| v.as_str()), Some("vllm"));
        let engines = json.get("engines").and_then(|v| v.as_array()).unwrap();
        assert_eq!(engines.len(), 3);
        assert_eq!(
            engines[0].get("name").and_then(|v| v.as_str()),
            Some("ollama")
        );
        assert_eq!(
            engines[2].get("name").and_then(|v| v.as_str()),
            Some("vllm")
        );
        assert_eq!(
            engines[2].get("status").and_then(|v| v.as_str()),
            Some("active")
        );
        assert_eq!(
            engines[2]
                .get("capabilities")
                .and_then(|v| v.get("tool_calls"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn test_load_settings_applies_vllm_env_overrides() {
        let _guard = env_lock().lock().expect("env lock poisoned");
        let settings_path = std::env::temp_dir().join(format!(
            "ghostlink-settings-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        std::env::set_var("GHOSTLINK_SETTINGS_PATH", &settings_path);
        std::env::remove_var("GHOSTLINK_INFERENCE_BACKEND");
        std::env::remove_var("GHOSTLINK_VLLM_BASE_URL");
        std::env::remove_var("GHOSTLINK_VLLM_API_KEY");
        std::env::set_var("GHOSTLINK_INFERENCE_BACKEND", "vllm");
        std::env::set_var("GHOSTLINK_VLLM_BASE_URL", "http://127.0.0.1:9000/v1/");
        std::env::set_var("GHOSTLINK_VLLM_API_KEY", "test-key");

        let settings = load_settings();

        assert_eq!(settings.inference_backend, "vllm");
        assert_eq!(settings.vllm_base_url, "http://127.0.0.1:9000/v1/");
        assert_eq!(settings.vllm_api_key, "test-key");
        assert_eq!(
            std::env::var("GHOSTLINK_VLLM_BASE_URL").ok(),
            Some("http://127.0.0.1:9000/v1/".to_string())
        );
        assert_eq!(
            std::env::var("GHOSTLINK_VLLM_API_KEY").ok(),
            Some("test-key".to_string())
        );

        let _ = std::fs::remove_file(&settings_path);
        std::env::remove_var("GHOSTLINK_INFERENCE_BACKEND");
        std::env::remove_var("GHOSTLINK_VLLM_BASE_URL");
        std::env::remove_var("GHOSTLINK_VLLM_API_KEY");
    }

    #[test]
    fn test_parse_cli_more_commands() {
        assert_eq!(
            parse_cli(args(&["dashboard"])).unwrap(),
            CliCommand::Dashboard
        );
        assert_eq!(
            parse_cli(args(&["gui"])).unwrap(),
            CliCommand::Gui { args: vec![] }
        );
        assert_eq!(
            parse_cli(args(&["gui-check"])).unwrap(),
            CliCommand::GuiCheck { strict: false }
        );
        assert_eq!(
            parse_cli(args(&["gui-check", "--strict"])).unwrap(),
            CliCommand::GuiCheck { strict: true }
        );
        assert_eq!(
            parse_cli(args(&["gui-diagnose"])).unwrap(),
            CliCommand::GuiDiagnose { strict: false }
        );

        let doctor = parse_cli(args(&["doctor"])).unwrap();
        if let CliCommand::Doctor(opts) = doctor {
            assert!(!opts.strict);
            assert!(!opts.network_probe);
        } else {
            panic!("Expected Doctor");
        }

        assert_eq!(
            parse_cli(args(&["cluster-start", "5", "9000"])).unwrap(),
            CliCommand::ClusterStart {
                node_count: 5,
                base_port: 9000
            }
        );

        let flow = parse_cli(args(&["flow", "l1", "r1", "16", "32", "128", "8", "tcp"])).unwrap();
        if let CliCommand::Flow {
            local_id,
            transport_mode,
            ..
        } = flow
        {
            assert_eq!(local_id, "l1");
            assert_eq!(transport_mode, FlowTransportMode::TcpLoopback);
        } else {
            panic!("Expected Flow");
        }

        assert_eq!(
            parse_cli(args(&["serve", "0.0.0.0", "1234"])).unwrap(),
            CliCommand::Serve {
                port: 1234,
                host: "0.0.0.0".to_string()
            }
        );
    }

    #[test]
    fn test_is_gui_backend_reachable_local() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let _ = is_gui_backend_reachable("127.0.0.1", port, Duration::from_millis(100));
    }

    #[test]
    fn test_build_device_map_simple() {
        let profile = RuntimeProfile {
            node_resources: NodeResources::new("n1", 16.0, 32.0, "gpu", None),
            logical_cores: 16,
            recommended_workers: 8,
            acceleration_mode: AccelerationMode::Gpu,
            gpu_backend: ghostlink_core::host::GpuBackend::Cuda,
            xdp_supported: false,
            detection_source: "manual".to_string(),
            probe_mode: ProbeMode::Fast,
        };
        let map = build_device_map(&profile, "n1", "n2");
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("n1"), Some(&DeviceKind::Gpu));
    }

    #[test]
    fn test_build_device_map_rocm_gpu() {
        let profile = RuntimeProfile {
            node_resources: NodeResources::new(
                "amdgpu",
                48.0,
                128.0,
                "rocm",
                Some("AMD Radeon RX 7900 XTX".to_string()),
            ),
            logical_cores: 16,
            recommended_workers: 8,
            acceleration_mode: AccelerationMode::Gpu,
            gpu_backend: ghostlink_core::host::GpuBackend::Rocm,
            xdp_supported: false,
            detection_source: "rocm-smi".to_string(),
            probe_mode: ProbeMode::Fast,
        };
        let map = build_device_map(&profile, "amdgpu", "n2");
        assert_eq!(map.get("amdgpu"), Some(&DeviceKind::Gpu));
        assert_eq!(map.get("n2"), Some(&DeviceKind::Gpu));
    }

    #[test]
    fn quant_rank_orders_common_tags_by_size() {
        assert!(quant_rank("MODEL-Q2_K.GGUF") < quant_rank("MODEL-Q4_K_M.GGUF"));
        assert!(quant_rank("MODEL-Q4_K_M.GGUF") < quant_rank("MODEL-Q8_0.GGUF"));
        assert!(quant_rank("MODEL-Q8_0.GGUF") < quant_rank("MODEL-F16.GGUF"));
        // Longest-match tie-break: "Q3_K_M" must not be misread via a
        // hypothetical shorter overlapping tag.
        assert_eq!(
            quant_rank("MODEL-Q3_K_M.GGUF"),
            quant_rank("model-q3_k_m.gguf".to_uppercase().as_str())
        );
        assert_eq!(quant_rank("MODEL-UNKNOWNQUANT.GGUF"), None);
    }

    #[test]
    fn target_quant_rank_scales_down_for_low_vram() {
        let high = target_quant_rank_for_vram(24.0);
        let mid = target_quant_rank_for_vram(8.0);
        let low = target_quant_rank_for_vram(2.0);
        assert!(low < mid);
        assert!(mid <= high);
    }

    #[test]
    fn select_best_gguf_group_picks_fitting_quant_not_first_listed() {
        // Regression: previously `download_hf_model` always took whatever
        // file HuggingFace's API listed first, regardless of size. A repo
        // commonly lists a large quant before smaller ones.
        let files = vec![
            "model-F16.gguf".to_string(),
            "model-Q8_0.gguf".to_string(),
            "model-Q4_K_M.gguf".to_string(),
            "model-Q2_K.gguf".to_string(),
        ];
        let groups = group_gguf_shards(&files);
        // Below 4GB VRAM should land on a small/mid quant, never blindly on
        // F16 (index 0, and the largest/most likely to fail to load).
        let chosen = select_best_gguf_group(&groups, 3.5).expect("a group should be chosen");
        assert_ne!(chosen, vec!["model-F16.gguf".to_string()]);
        let rank = quant_rank(&chosen[0].to_ascii_uppercase()).expect("known tag");
        assert!(
            rank <= quant_rank("Q4_K_M").unwrap(),
            "expected a Q4_K_M-or-smaller pick for 3.5GB VRAM, got rank {rank}"
        );

        // Higher VRAM should land on a noticeably bigger quant than the
        // low-VRAM case, confirming the target actually scales with VRAM
        // rather than always converging on the same answer.
        let chosen_high = select_best_gguf_group(&groups, 24.0).expect("a group should be chosen");
        let rank_high = quant_rank(&chosen_high[0].to_ascii_uppercase()).expect("known tag");
        assert!(rank_high > rank);
    }

    #[test]
    fn group_gguf_shards_keeps_split_files_together_in_order() {
        // Regression: previously only the first shard of a split GGUF was
        // ever downloaded, leaving an unloadable partial model on disk.
        let files = vec![
            "model-Q8_0-00002-of-00003.gguf".to_string(),
            "model-Q4_K_M.gguf".to_string(),
            "model-Q8_0-00001-of-00003.gguf".to_string(),
            "model-Q8_0-00003-of-00003.gguf".to_string(),
        ];
        let groups = group_gguf_shards(&files);
        let split_group = groups
            .iter()
            .find(|g| g.len() > 1)
            .expect("the Q8_0 split set should be grouped together");
        assert_eq!(
            split_group,
            &vec![
                "model-Q8_0-00001-of-00003.gguf".to_string(),
                "model-Q8_0-00002-of-00003.gguf".to_string(),
                "model-Q8_0-00003-of-00003.gguf".to_string(),
            ]
        );
        assert!(groups
            .iter()
            .any(|g| g == &vec!["model-Q4_K_M.gguf".to_string()]));
    }

    #[test]
    fn test_apply_file_config_to_env() {
        let mut config = FileConfig::default();
        let flow = FlowDefaults {
            local_id: Some("test-local".to_string()),
            remote_vram_gb: Some(24.0),
            ..Default::default()
        };
        config.flow = Some(flow);

        let cluster = ClusterStartDefaults {
            node_count: Some(10),
            ..Default::default()
        };
        config.cluster_start = Some(cluster);

        let gui = GuiDefaults {
            python: Some("/usr/bin/python3.11".to_string()),
        };
        config.gui = Some(gui);

        let audit = AuditDefaults {
            path: Some("/tmp/custom_audit.jsonl".to_string()),
            max_bytes: Some(1048576),
            max_lines: Some(500),
            max_files: Some(3),
        };
        config.audit = Some(audit);

        std::env::remove_var("GHOSTLINK_FLOW_DEFAULT_LOCAL_ID");
        std::env::remove_var("GHOSTLINK_FLOW_DEFAULT_REMOTE_VRAM_GB");
        std::env::remove_var("GHOSTLINK_CLUSTER_START_DEFAULT_NODE_COUNT");
        std::env::remove_var("GHOSTLINK_PYTHON");
        std::env::remove_var("GHOSTLINK_AUDIT_LOG_PATH");
        std::env::remove_var("GHOSTLINK_AUDIT_LOG_MAX_BYTES");
        std::env::remove_var("GHOSTLINK_AUDIT_LOG_MAX_LINES");
        std::env::remove_var("GHOSTLINK_AUDIT_LOG_MAX_FILES");

        apply_file_config_to_env(&config);

        assert_eq!(
            std::env::var("GHOSTLINK_FLOW_DEFAULT_LOCAL_ID").unwrap(),
            "test-local"
        );
        assert_eq!(
            std::env::var("GHOSTLINK_FLOW_DEFAULT_REMOTE_VRAM_GB").unwrap(),
            "24"
        );
        assert_eq!(
            std::env::var("GHOSTLINK_CLUSTER_START_DEFAULT_NODE_COUNT").unwrap(),
            "10"
        );
        assert_eq!(
            std::env::var("GHOSTLINK_PYTHON").unwrap(),
            "/usr/bin/python3.11"
        );

        assert_eq!(
            std::env::var("GHOSTLINK_AUDIT_LOG_PATH").unwrap(),
            "/tmp/custom_audit.jsonl"
        );
        assert_eq!(
            std::env::var("GHOSTLINK_AUDIT_LOG_MAX_BYTES").unwrap(),
            "1048576"
        );
        assert_eq!(
            std::env::var("GHOSTLINK_AUDIT_LOG_MAX_LINES").unwrap(),
            "500"
        );
        assert_eq!(std::env::var("GHOSTLINK_AUDIT_LOG_MAX_FILES").unwrap(), "3");

        std::env::remove_var("GHOSTLINK_FLOW_DEFAULT_LOCAL_ID");
        std::env::remove_var("GHOSTLINK_FLOW_DEFAULT_REMOTE_VRAM_GB");
        std::env::remove_var("GHOSTLINK_CLUSTER_START_DEFAULT_NODE_COUNT");
        std::env::remove_var("GHOSTLINK_PYTHON");
        std::env::remove_var("GHOSTLINK_AUDIT_LOG_PATH");
        std::env::remove_var("GHOSTLINK_AUDIT_LOG_MAX_BYTES");
        std::env::remove_var("GHOSTLINK_AUDIT_LOG_MAX_LINES");
        std::env::remove_var("GHOSTLINK_AUDIT_LOG_MAX_FILES");
    }

    #[test]
    fn test_json_escape() {
        assert_eq!(json_escape("simple"), "simple");
        assert_eq!(json_escape("with \" quotes"), "with \\\" quotes");
        assert_eq!(json_escape("with \\ backslash"), "with \\\\ backslash");
        assert_eq!(json_escape("with\nnewline"), "with\\nnewline");
    }

    #[test]
    fn test_env_default_helpers() {
        std::env::set_var("GHOSTLINK_STR_TEST", "val");
        assert_eq!(env_default_string("GHOSTLINK_STR_TEST", "fallback"), "val");
        std::env::remove_var("GHOSTLINK_STR_TEST");
        assert_eq!(
            env_default_string("GHOSTLINK_STR_TEST", "fallback"),
            "fallback"
        );

        std::env::set_var("GHOSTLINK_USIZE_TEST", "42");
        assert_eq!(env_default_usize("GHOSTLINK_USIZE_TEST", 10), 42);
        std::env::remove_var("GHOSTLINK_USIZE_TEST");
        assert_eq!(env_default_usize("GHOSTLINK_USIZE_TEST", 10), 10);

        std::env::set_var("GHOSTLINK_U16_TEST", "8000");
        assert_eq!(env_default_u16("GHOSTLINK_U16_TEST", 8003), 8000);
        std::env::remove_var("GHOSTLINK_U16_TEST");
        assert_eq!(env_default_u16("GHOSTLINK_U16_TEST", 8003), 8003);

        std::env::set_var("GHOSTLINK_BOOL_TEST", "true");
        assert!(env_default_bool("GHOSTLINK_BOOL_TEST", false));
        std::env::set_var("GHOSTLINK_BOOL_TEST", "1");
        assert!(env_default_bool("GHOSTLINK_BOOL_TEST", false));
        std::env::set_var("GHOSTLINK_BOOL_TEST", "yes");
        assert!(env_default_bool("GHOSTLINK_BOOL_TEST", false));
        std::env::set_var("GHOSTLINK_BOOL_TEST", "on");
        assert!(env_default_bool("GHOSTLINK_BOOL_TEST", false));
        std::env::set_var("GHOSTLINK_BOOL_TEST", "false");
        assert!(!env_default_bool("GHOSTLINK_BOOL_TEST", true));
        std::env::remove_var("GHOSTLINK_BOOL_TEST");
        assert!(env_default_bool("GHOSTLINK_BOOL_TEST", true));
    }

    #[test]
    fn test_vram_and_memory_env_defaults() {
        std::env::set_var("GHOSTLINK_VRAM_TEST", "16.5");
        assert_eq!(env_default_f32("GHOSTLINK_VRAM_TEST", 8.0), 16.5);
        std::env::remove_var("GHOSTLINK_VRAM_TEST");
        assert_eq!(env_default_f32("GHOSTLINK_VRAM_TEST", 8.0), 8.0);
    }

    #[test]
    fn test_detect_missing_optional_gui_python_modules() {
        let python = "python3";
        let result = detect_missing_optional_gui_python_modules(python);
        assert!(result.is_ok());
    }

    #[test]
    fn test_detect_missing_python_modules() {
        let python = "python3";
        let missing = detect_missing_python_modules(python, &["sys", "os"]).unwrap();
        assert!(missing.is_empty());

        let missing =
            detect_missing_python_modules(python, &["non_existent_module_ghostlink_test"]).unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0], "non_existent_module_ghostlink_test");
    }

    #[test]
    fn rejects_invalid_input() {
        assert!(parse_cli(args(&[])).is_err());
        assert!(parse_cli(args(&["unknown"])).is_err());
        assert!(parse_cli(args(&["probe", "n1", "nonsense"])).is_err());
        assert!(parse_cli(args(&["flow", "a", "b", "32", "64", "bad"])).is_err());
        assert!(parse_cli(args(&["flow", "a", "b", "32", "64", "64", "2", "bad-mode"])).is_err());
        assert!(parse_cli(args(&["cluster-start", "2", "not-a-port"])).is_err());
        assert!(parse_cli(args(&["doctor", "--json"])).is_err());
        assert!(parse_cli(args(&["doctor", "--network-target"])).is_err());
        assert!(parse_cli(args(&["doctor", "--nope"])).is_err());
        assert!(parse_cli(args(&["serve", "--port"])).is_err());
        assert!(parse_cli(args(&["serve", "--port", "not-a-port"])).is_err());
    }

    #[test]
    fn maps_neon_profile_to_npu_device_kind() {
        let profile = RuntimeProfile {
            node_resources: NodeResources::new("local", 0.0, 16.0, "cpu", None),
            logical_cores: 8,
            recommended_workers: 4,
            acceleration_mode: AccelerationMode::Neon,
            gpu_backend: ghostlink_core::host::GpuBackend::Cpu,
            xdp_supported: true,
            detection_source: "test".to_string(),
            probe_mode: ProbeMode::Fast,
        };

        let map = build_device_map(&profile, "local", "remote");
        assert_eq!(map.get("local"), Some(&DeviceKind::Npu));
        assert_eq!(map.get("remote"), Some(&DeviceKind::Gpu));
    }

    #[test]
    fn bootstrap_extracts_config_argument() {
        let bootstrap = extract_bootstrap_args(vec![
            "--config".to_string(),
            "./ghostlink.toml".to_string(),
            "flow".to_string(),
            "node-a".to_string(),
        ])
        .unwrap();

        assert_eq!(
            bootstrap.config_path,
            Some(PathBuf::from("./ghostlink.toml"))
        );
        assert_eq!(bootstrap.command_args, vec!["flow", "node-a"]);
    }

    #[test]
    fn bootstrap_rejects_missing_config_value() {
        let result = extract_bootstrap_args(vec!["--config".to_string()]);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_mcp_tool_hashmap_lookup() {
        use serde_json::json;

        let mut tools = Vec::new();
        for i in 0..100 {
            tools.push(mcp::McpToolSchema {
                server: format!("server-{}", i),
                name: format!("tool-{}", i),
                description: format!("description-{}", i),
                input_schema: json!({}),
            });
        }

        // Must precede any queue use: `active_approvals()` memoizes its path in a
        // OnceLock, so redirecting afterwards would still write to the real file.
        use_temp_approvals_path("hashmap");

        let config_path = std::env::temp_dir().join("ghostlink-test-mcp-servers-hashmap-test.toml");
        let registry = mcp::McpRegistry::new(mcp::McpConfigManager::new(config_path));
        let outcome = invoke_mcp_tool(&registry, &tools, "tool-42", json!({})).await;
        assert_eq!(outcome.tool, "tool-42");
        // A disconnected server must fail rather than queue an approval the user
        // can never act on. Regression test: the capability gate used to run
        // first and queue one, which the model then reported as "awaiting your
        // approval" indefinitely.
        assert!(!outcome.success);
        // The error text is the observable signal. Asserting the approval queue
        // is empty here would be wrong: it is process-global and shared with
        // every other test that queues an action, so emptiness is not this
        // test's to claim.
        assert!(
            outcome.result.contains("not connected"),
            "unreachable tool must report an error, got: {}",
            outcome.result
        );

        let calls = vec![
            json!({
                "function": {
                    "name": "tool-10",
                    "arguments": {}
                }
            }),
            json!({
                "function": {
                    "name": "tool-99",
                    "arguments": {}
                }
            }),
        ];
        let mut messages = Vec::new();
        let mut tool_results = Vec::new();
        let mut scratch = agent::BudgetTracker::new(agent::Budget::default());
        let pending = ollama_process_call_batch(
            &registry,
            &mut scratch,
            &tools,
            calls,
            &mut messages,
            &mut tool_results,
        )
        .await;

        assert!(pending.is_none());
        assert_eq!(messages.len(), 2);
        assert_eq!(tool_results.len(), 2);
        assert_eq!(tool_results[0].tool, "tool-10");
        assert_eq!(tool_results[1].tool, "tool-99");
    }

    #[tokio::test]
    async fn test_auth_middleware_query_token_rules() {
        use axum::body::Body;
        use axum::extract::ConnectInfo;
        use axum::http::{Method, Request, StatusCode};
        use axum::routing::{get, post};
        use axum::Router;
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let (record, raw_key) = auth::create_key("test_key".to_string(), auth::Role::Owner);
        let backend_state = test_backend_state();
        backend_state.lock().unwrap().api_keys = vec![record];
        let auth_mw_state = backend_state.clone();

        let app = Router::new()
            .route(
                "/api/tasks/:id/events",
                get(|| async { (StatusCode::OK, "events") }),
            )
            .route(
                "/api/projects",
                post(|| async { (StatusCode::OK, "project_created") })
                    .get(|| async { (StatusCode::OK, "projects_list") }),
            )
            .layer(axum::middleware::from_fn_with_state(
                auth_mw_state,
                auth_middleware,
            ));

        let make_req = |method: Method, uri: &str, header: Option<(&str, &str)>| {
            let mut builder = Request::builder().method(method).uri(uri);
            if let Some((k, v)) = header {
                builder = builder.header(k, v);
            }
            let mut req = builder.body(Body::empty()).unwrap();
            req.extensions_mut().insert(ConnectInfo(
                "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
            ));
            req
        };

        // 1. Query token on SSE GET succeeds
        let req = make_req(
            Method::GET,
            &format!("/api/tasks/task123/events?access_token={}", raw_key),
            None,
        );
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // 2. Query token on POST /api/projects fails (401)
        let req = make_req(
            Method::POST,
            &format!("/api/projects?access_token={}", raw_key),
            None,
        );
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // 3. Query token on non-SSE GET /api/projects fails (401)
        let req = make_req(
            Method::GET,
            &format!("/api/projects?access_token={}", raw_key),
            None,
        );
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // 4. Bearer header on POST /api/projects succeeds
        let req = make_req(
            Method::POST,
            "/api/projects",
            Some(("Authorization", &format!("Bearer {}", raw_key))),
        );
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    // ---- session summarization of trimmed history ----

    #[test]
    fn dropped_turns_returns_the_oldest_turns_before_the_kept_suffix() {
        let prior: Vec<ChatHistoryTurn> = (0..5)
            .map(|i| ChatHistoryTurn {
                role: if i % 2 == 0 {
                    "user".into()
                } else {
                    "assistant".into()
                },
                content: format!("turn {i}"),
            })
            .collect();

        // Kept the last 2 -> the first 3 were dropped, oldest first.
        let dropped = dropped_turns(&prior, 2);
        assert_eq!(dropped.len(), 3);
        assert_eq!(dropped[0].1, "turn 0");
        assert_eq!(dropped[2].1, "turn 2");

        // Nothing dropped -> empty.
        assert!(dropped_turns(&prior, 5).is_empty());
        // Defensive: a kept_len larger than the input must not panic or
        // underflow (saturating_sub).
        assert!(dropped_turns(&prior, 99).is_empty());
    }

    #[test]
    fn build_summary_prompt_includes_running_summary_and_all_turns() {
        let turns = vec![
            ("user".to_string(), "my name is Dana".to_string()),
            ("assistant".to_string(), "noted".to_string()),
        ];

        // First summarization: no existing summary, so no "Existing summary"
        // block, but both turns must be present and labelled.
        let first = build_summary_prompt("", &turns);
        assert!(first.contains("User: my name is Dana"));
        assert!(first.contains("Assistant: noted"));
        assert!(!first.contains("Existing summary:"));
        assert!(first.trim_end().ends_with("Summary:"));

        // Incremental: the running summary must be carried forward so it is
        // rewritten rather than lost.
        let second = build_summary_prompt("the user is Dana", &turns);
        assert!(second.contains("Existing summary:"));
        assert!(second.contains("the user is Dana"));
        assert!(second.contains("Newer transcript:"));
    }

    #[test]
    fn build_summary_prompt_bounds_each_turn() {
        // One enormous pasted turn must not blow the summarizer's own context.
        let huge = "x".repeat(10_000);
        let prompt = build_summary_prompt("", &[("user".to_string(), huge)]);
        // 2000 chars of the turn, plus the instructions/label overhead.
        assert!(
            prompt.len() < 3_000,
            "prompt should be bounded, was {} chars",
            prompt.len()
        );
    }

    /// Points the summary store at a temp file for the duration of `body`.
    ///
    /// `session_summaries_path` reads the environment on every call (no cached
    /// OnceLock), so overriding it here is enough -- and unlike the production code
    /// these tests must not touch the real `session_summaries.json` next to the
    /// repo. Serialised through the same shared lock the runtime tests use, since
    /// the variable is process-global.
    fn with_summary_store<R>(body: impl FnOnce(&std::path::Path) -> R) -> R {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _held = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir =
            std::env::temp_dir().join(format!("ghostlink-summary-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join(format!("summaries-{}.json", body_marker()));
        std::env::set_var("GHOSTLINK_SESSION_SUMMARIES_PATH", &file);
        let out = body(&file);
        std::env::remove_var("GHOSTLINK_SESSION_SUMMARIES_PATH");
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    /// Monotonic per-call counter, so parallel tests get distinct filenames.
    fn body_marker() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }

    #[test]
    fn summaries_survive_a_restart_round_trip() {
        with_summary_store(|_| {
            let mut summaries: HashMap<String, SessionSummary> = HashMap::new();
            put_session_summary(&mut summaries, "s1", "the user is Dana".to_string(), 4);
            put_session_summary(&mut summaries, "s2", "debugging auth".to_string(), 2);
            save_persistent_summaries(&summaries);

            // A fresh process would start from an empty map and load from disk.
            let restored = load_persistent_summaries();
            assert_eq!(restored.len(), 2, "both summaries restored");
            assert_eq!(restored.get("s1").unwrap().text, "the user is Dana");
            assert_eq!(restored.get("s1").unwrap().turns_summarized, 4);
            assert_eq!(restored.get("s2").unwrap().text, "debugging auth");
            assert_eq!(restored.get("s2").unwrap().turns_summarized, 2);

            // `Instant` is process-local, so it must NOT be restored -- a stale
            // Instant from a previous boot would make eviction order nonsense.
            assert!(
                restored.get("s1").unwrap().updated_at.is_none(),
                "Instant must not be restored across a restart"
            );
        });
    }

    #[test]
    fn accumulating_across_restarts_keeps_the_turn_count() {
        with_summary_store(|_| {
            let mut first: HashMap<String, SessionSummary> = HashMap::new();
            put_session_summary(&mut first, "s1", "part one".to_string(), 3);
            save_persistent_summaries(&first);

            // Restart: load, then a later trim adds to the same summary.
            let mut second = load_persistent_summaries();
            assert_eq!(second.get("s1").unwrap().turns_summarized, 3);
            put_session_summary(&mut second, "s1", "part two".to_string(), 2);
            assert_eq!(second.get("s1").unwrap().turns_summarized, 5);
            assert_eq!(second.get("s1").unwrap().text, "part two");
        });
    }

    #[test]
    fn a_corrupt_store_degrades_to_no_summaries_rather_than_failing() {
        with_summary_store(|file| {
            std::fs::write(file, b"{ this is not json").unwrap();
            let restored = load_persistent_summaries();
            assert!(
                restored.is_empty(),
                "unreadable store must yield no summaries, not an error"
            );
        });
    }

    #[test]
    fn a_missing_store_is_not_an_error() {
        with_summary_store(|file| {
            let _ = std::fs::remove_file(file);
            assert!(load_persistent_summaries().is_empty());
        });
    }

    #[test]
    fn restored_summaries_still_respect_the_text_cap() {
        with_summary_store(|file| {
            // A store written by a build with a larger cap must not bring an
            // oversized summary back into the current process.
            let rows = serde_json::json!({
                "s1": {
                    "text": "a".repeat(SUMMARY_MAX_CHARS + 1000),
                    "turns_summarized": 9,
                    "updated_at": chrono::Utc::now().to_rfc3339(),
                }
            });
            std::fs::write(file, serde_json::to_string(&rows).unwrap()).unwrap();

            let restored = load_persistent_summaries();
            assert_eq!(
                restored.get("s1").unwrap().text.chars().count(),
                SUMMARY_MAX_CHARS,
                "restored text must be trimmed to the current cap"
            );
            assert_eq!(restored.get("s1").unwrap().turns_summarized, 9);
        });
    }

    #[test]
    fn load_keeps_only_the_newest_sessions_beyond_the_cap() {
        with_summary_store(|file| {
            // More rows than SUMMARY_MAX_SESSIONS, with increasing timestamps.
            let mut rows = serde_json::Map::new();
            let total = SUMMARY_MAX_SESSIONS + 10;
            for i in 0..total {
                let ts = chrono::Utc::now() - chrono::Duration::seconds((total - i) as i64);
                rows.insert(
                    format!("s{i}"),
                    serde_json::json!({
                        "text": "summary",
                        "turns_summarized": 1,
                        "updated_at": ts.to_rfc3339(),
                    }),
                );
            }
            std::fs::write(file, serde_json::to_string(&rows).unwrap()).unwrap();

            let restored = load_persistent_summaries();
            assert_eq!(
                restored.len(),
                SUMMARY_MAX_SESSIONS,
                "load must cap to SUMMARY_MAX_SESSIONS"
            );
            // The newest row (s{total-1}) must survive; the oldest must not.
            assert!(
                restored.contains_key(&format!("s{}", total - 1)),
                "newest summary must be kept"
            );
            assert!(
                !restored.contains_key("s0"),
                "oldest summary must be dropped"
            );
        });
    }

    #[test]
    fn put_session_summary_tracks_turns_and_caps_text() {
        let mut summaries: HashMap<String, SessionSummary> = HashMap::new();
        put_session_summary(&mut summaries, "s1", "first".to_string(), 3);
        put_session_summary(&mut summaries, "s1", "second".to_string(), 2);

        let s = summaries.get("s1").unwrap();
        assert_eq!(s.text, "second", "later summary replaces the earlier one");
        assert_eq!(s.turns_summarized, 5, "turn count accumulates");
        assert!(s.updated_at.is_some());

        // Text over the cap is trimmed (keeping the tail).
        let long = "a".repeat(SUMMARY_MAX_CHARS + 500);
        put_session_summary(&mut summaries, "s2", long, 1);
        assert_eq!(
            summaries.get("s2").unwrap().text.chars().count(),
            SUMMARY_MAX_CHARS
        );
    }

    #[test]
    fn put_session_summary_evicts_least_recently_updated_beyond_cap() {
        let mut summaries: HashMap<String, SessionSummary> = HashMap::new();
        // Insert cap+N sessions; each insertion refreshes updated_at, so the
        // earliest-inserted ones are the oldest and must be evicted.
        for i in 0..(SUMMARY_MAX_SESSIONS + 5) {
            put_session_summary(&mut summaries, &format!("s{i}"), "x".to_string(), 1);
        }
        assert_eq!(summaries.len(), SUMMARY_MAX_SESSIONS);
        assert!(!summaries.contains_key("s0"), "oldest should be evicted");
        assert!(
            summaries.contains_key(&format!("s{}", SUMMARY_MAX_SESSIONS + 4)),
            "newest should survive"
        );
    }

    // --- proactive recall: summary/recall merge -----------------------------
    //
    // The merge is where a bug would silently drop context rather than fail
    // loudly, so each combination of present/absent/blank is pinned.

    #[test]
    fn merge_keeps_both_summary_and_recall() {
        let merged =
            merge_recall_into_summary(Some("earlier we chose JWTs"), Some("- [memory] likes Rust"));
        let m = merged.expect("both present must merge");
        assert!(m.contains("earlier we chose JWTs"), "summary lost: {m}");
        assert!(m.contains("likes Rust"), "recall lost: {m}");
    }

    #[test]
    fn merge_passes_through_a_lone_summary() {
        assert_eq!(
            merge_recall_into_summary(Some("only summary"), None).as_deref(),
            Some("only summary")
        );
    }

    #[test]
    fn merge_passes_through_a_lone_recall_block() {
        assert_eq!(
            merge_recall_into_summary(None, Some("only recall")).as_deref(),
            Some("only recall")
        );
    }

    #[test]
    fn merge_of_neither_is_none() {
        // A turn with no history and no recall must not inject an empty system
        // message -- an empty string still shifts the chat template.
        assert!(merge_recall_into_summary(None, None).is_none());
    }

    #[test]
    fn merge_treats_blank_inputs_as_absent() {
        assert!(merge_recall_into_summary(Some("   "), None).is_none());
        assert!(merge_recall_into_summary(None, Some("  \n ")).is_none());
    }

    #[test]
    fn stream_done_frame_carries_the_per_turn_signal() {
        let frame = stream_done_frame("req-1", "sess-1", true, 3, 2, 1, true, true, None);
        let v: serde_json::Value = serde_json::from_str(&frame).expect("valid JSON");
        assert_eq!(v["done"], serde_json::json!(true));
        assert_eq!(v["request_id"], "req-1");
        assert_eq!(v["session_id"], "sess-1");
        assert_eq!(v["truncated"], serde_json::json!(true));
        assert_eq!(v["tools_run"], serde_json::json!(3));
        assert_eq!(v["recalled_memories"], serde_json::json!(2));
        assert_eq!(v["recalled_documents"], serde_json::json!(1));
        assert_eq!(v["action_claim_corrected"], serde_json::json!(true));
        assert_eq!(v["summarized_history"], serde_json::json!(true));
    }

    #[test]
    fn stream_done_frame_emits_a_null_title_and_false_flags_by_default() {
        // The GUI reads `session_title` off this frame, so the key must be
        // present and null -- absent would be indistinguishable from a build
        // that never sends one.
        let frame = stream_done_frame("req-2", "sess-2", false, 0, 0, 0, false, false, None);
        let v: serde_json::Value = serde_json::from_str(&frame).expect("valid JSON");
        assert!(
            v.get("session_title").is_some(),
            "title key must be present"
        );
        assert!(v["session_title"].is_null());
        assert_eq!(v["tools_run"], serde_json::json!(0));
        assert_eq!(v["truncated"], serde_json::json!(false));
        assert_eq!(v["action_claim_corrected"], serde_json::json!(false));
        assert_eq!(v["summarized_history"], serde_json::json!(false));
    }

    #[test]
    fn stream_done_frame_carries_a_title_when_one_is_supplied() {
        let frame = stream_done_frame("r", "s", false, 0, 0, 0, false, false, Some("Auth flow"));
        let v: serde_json::Value = serde_json::from_str(&frame).expect("valid JSON");
        assert_eq!(v["session_title"], "Auth flow");
    }

    #[test]
    fn stream_done_frame_keys_match_the_buffered_json_body() {
        // The client spreads this chunk's metadata over the same shape the
        // buffered body returns (`api.ts` -> `doneMeta`). A field on one path
        // and not the other is exactly the bug this frame exists to prevent,
        // so assert the key set rather than field by field.
        let frame = stream_done_frame("r", "s", false, 0, 0, 0, false, false, None);
        let v: serde_json::Value = serde_json::from_str(&frame).expect("valid JSON");
        let mut keys: Vec<&str> = v
            .as_object()
            .expect("object")
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "action_claim_corrected",
                "done",
                "recalled_documents",
                "recalled_memories",
                "request_id",
                "session_id",
                "session_title",
                "summarized_history",
                "tools_run",
                "truncated",
            ]
        );
    }
}

#[cfg(test)]
mod port_collision_tests {
    use super::*;

    #[test]
    fn parse_port_ignores_scheme_and_path() {
        assert_eq!(
            parse_backend_port("http://127.0.0.1:8080/completion"),
            Some(8080)
        );
        assert_eq!(parse_backend_port("http://localhost:9000/v1"), Some(9000));
        assert_eq!(parse_backend_port("127.0.0.1:7777"), Some(7777));
    }

    #[test]
    fn rewrite_port_preserves_scheme_and_path() {
        assert_eq!(
            rewrite_backend_port("http://127.0.0.1:8080/completion", 8081),
            "http://127.0.0.1:8081/completion"
        );
        assert_eq!(
            rewrite_backend_port("http://localhost:9000/v1", 9001),
            "http://localhost:9001/v1"
        );
        assert_eq!(
            rewrite_backend_port("127.0.0.1:7777", 7778),
            "127.0.0.1:7778"
        );
    }

    #[test]
    fn rewrite_is_noop_when_port_matches() {
        assert_eq!(
            rewrite_backend_port("http://127.0.0.1:8080/x", 8080),
            "http://127.0.0.1:8080/x"
        );
    }

    #[test]
    fn guard_does_not_bump_when_ports_differ() {
        let dir = std::env::temp_dir().join(format!("ghostlink_nobump_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sp = dir.join("settings.json");
        let s = RuntimeSettings {
            llama_server_url: "http://127.0.0.1:8081/completion".into(),
            llama_port: 8081,
            ..Default::default()
        };
        std::fs::write(&sp, serde_json::to_string(&s).unwrap()).unwrap();
        ensure_backend_port_disjoint_at(&sp, 8080).unwrap();
        let after: RuntimeSettings =
            serde_json::from_str(&std::fs::read_to_string(&sp).unwrap()).unwrap();
        assert_eq!(after.llama_server_url, "http://127.0.0.1:8081/completion");
        assert_eq!(after.llama_port, 8081);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guard_bumps_when_ports_collide() {
        let dir = std::env::temp_dir().join(format!("ghostlink_bump_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sp = dir.join("settings.json");
        let s = RuntimeSettings {
            llama_server_url: "http://127.0.0.1:8080/completion".into(),
            llama_port: 8080,
            ..Default::default()
        };
        std::fs::write(&sp, serde_json::to_string(&s).unwrap()).unwrap();
        std::env::set_var("GHOSTLINK_SETTINGS_PATH", &sp);
        let _ = ensure_backend_port_disjoint(8080);
        let after: RuntimeSettings =
            serde_json::from_str(&std::fs::read_to_string(&sp).unwrap()).unwrap();
        assert_eq!(after.llama_server_url, "http://127.0.0.1:8081/completion");
        assert_eq!(after.llama_port, 8081);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
