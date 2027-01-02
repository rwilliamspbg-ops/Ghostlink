//! Capped, explainable tuning sweep for `ghost-link tune --model <gguf>`.
//!
//! The sweep tries a small, printed list of `-ngl` / `-ts` / batch / context /
//! threads configurations on the machine that runs it, measures TTFT and decode
//! with one fixed prompt and fixed output length, checks memory before launching
//! every config, and recommends one. It does not change any default, does not
//! write a runtime policy, and never silently switches backends: every config
//! is an explicit `llama-server` command line shown in the report.
//!
//! Scope limits (deliberate): the sweep is capped (`--max-configs`, hard 24)
//! and is not a search optimizer. It does not implement continuous
//! rebalancing, mid-token migration, or speculative decoding (W3b). It measures
//! the raw `llama-server` it launches, not the Ghostlink proxy path, so numbers
//! are llama.cpp's own `timings` plus wall-clock TTFT.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::placement_plan::{self, KvDtype, ModelInfo, NodeSpec, PlanOptions};

pub const TUNE_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_CONFIGS: usize = 6;
pub const HARD_MAX_CONFIGS: usize = 24;
pub const DEFAULT_RUNS: usize = 2;
pub const DEFAULT_MAX_TOKENS: u32 = 64;
pub const DEFAULT_PROMPT_CHARS: usize = 1200;
/// Differences below this ratio are treated as noise so the recommendation can
/// prefer the cheaper config instead of chasing a measurement artifact.
pub const NOISE_RATIO: f64 = 0.03;
/// Fixed overhead assumed in the memory guard (compute buffers, fragmentation,
/// non-model processes).
const MEMORY_OVERHEAD_GB: f64 = 0.5;
/// Safety margin kept free of the machine before a config is launched.
const MEMORY_SAFETY_GB: f64 = 1.0;

// ---------------------------------------------------------------- options

#[derive(Debug, Clone, PartialEq)]
pub struct SweepConfig {
    pub index: usize,
    pub ngl: i32,
    pub tensor_split: Option<String>,
    pub ctx: u32,
    pub batch: u32,
    pub ubatch: u32,
    pub threads: u32,
}

impl SweepConfig {
    pub fn command(&self, model: &Path, kv_dtype: KvDtype) -> String {
        let mut parts: Vec<String> = vec![
            "llama-server".to_string(),
            "-m".to_string(),
            placement_plan::shell_quote(&model.display().to_string()),
            "--host".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            "<port>".to_string(),
            "--no-warmup".to_string(),
            "-c".to_string(),
            self.ctx.to_string(),
            "-t".to_string(),
            self.threads.to_string(),
            "-b".to_string(),
            self.batch.to_string(),
            "-ub".to_string(),
            self.ubatch.to_string(),
            "-fa".to_string(),
            "on".to_string(),
            "-ctk".to_string(),
            kv_dtype.as_str().to_string(),
            "-ctv".to_string(),
            kv_dtype.as_str().to_string(),
            "-np".to_string(),
            "1".to_string(),
            "-ngl".to_string(),
            self.ngl.to_string(),
        ];
        if let Some(split) = &self.tensor_split {
            parts.push("-ts".to_string());
            parts.push(split.clone());
        }
        parts.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TuneOptions {
    pub model: PathBuf,
    pub ctx: u32,
    pub kv_dtype: KvDtype,
    pub runs: usize,
    pub max_configs: usize,
    pub vary_batch: bool,
    pub vary_threads: bool,
    pub peers: Vec<NodeSpec>,
    pub llama_server: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub dry_run: bool,
    pub min_free_gb: f64,
    pub max_tokens: u32,
    pub prompt_chars: usize,
    pub json: bool,
}

impl Default for TuneOptions {
    fn default() -> Self {
        Self {
            model: PathBuf::from(""),
            ctx: 4096,
            kv_dtype: KvDtype::F16,
            runs: DEFAULT_RUNS,
            max_configs: DEFAULT_MAX_CONFIGS,
            vary_batch: false,
            vary_threads: false,
            peers: Vec::new(),
            llama_server: None,
            out: None,
            dry_run: false,
            min_free_gb: MEMORY_SAFETY_GB,
            max_tokens: DEFAULT_MAX_TOKENS,
            prompt_chars: DEFAULT_PROMPT_CHARS,
            json: false,
        }
    }
}

#[allow(clippy::useless_conversion)]
impl TuneOptions {
    pub fn parse<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut opts = TuneOptions::default();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--model" => {
                    let value = iter.next().ok_or("--model requires a path")?;
                    opts.model = PathBuf::from(value);
                }
                "--ctx" => {
                    let value = iter.next().ok_or("--ctx requires a value")?;
                    opts.ctx = value
                        .parse()
                        .map_err(|_| format!("invalid --ctx value '{value}' (expected tokens)"))?;
                }
                "--kv-dtype" => {
                    let value = iter.next().ok_or("--kv-dtype requires a value")?;
                    opts.kv_dtype = KvDtype::parse(&value)
                        .map_err(|message| format!("--kv-dtype: {message}"))?;
                }
                "--runs" => {
                    let value = iter.next().ok_or("--runs requires a value")?;
                    opts.runs = value
                        .parse()
                        .map_err(|_| format!("invalid --runs value '{value}' (expected count)"))?;
                }
                "--max-configs" => {
                    let value = iter.next().ok_or("--max-configs requires a value")?;
                    opts.max_configs = value
                        .parse()
                        .map_err(|_| format!("invalid --max-configs value '{value}'"))?;
                }
                "--max-tokens" => {
                    let value = iter.next().ok_or("--max-tokens requires a value")?;
                    opts.max_tokens = value
                        .parse()
                        .map_err(|_| format!("invalid --max-tokens value '{value}'"))?;
                }
                "--prompt-chars" => {
                    let value = iter.next().ok_or("--prompt-chars requires a value")?;
                    opts.prompt_chars = value
                        .parse()
                        .map_err(|_| format!("invalid --prompt-chars value '{value}'"))?;
                }
                "--llama-server" => {
                    let value = iter.next().ok_or("--llama-server requires a path")?;
                    opts.llama_server = Some(PathBuf::from(value));
                }
                "--peer" => {
                    let value = iter
                        .next()
                        .ok_or("--peer requires a value (id:vram_gb,ram_gb[:build])")?;
                    opts.peers.push(placement_plan::parse_peer_spec(&value)?);
                }
                "--out" => {
                    let value = iter.next().ok_or("--out requires a file path")?;
                    if value.trim().is_empty() {
                        return Err("--out requires a non-empty file path".to_string());
                    }
                    opts.out = Some(PathBuf::from(value));
                }
                "--min-free-gb" => {
                    let value = iter.next().ok_or("--min-free-gb requires a value")?;
                    opts.min_free_gb = value.parse().map_err(|_| {
                        format!("invalid --min-free-gb value '{value}' (expected GB)")
                    })?;
                }
                "--vary-batch" => opts.vary_batch = true,
                "--vary-threads" => opts.vary_threads = true,
                "--dry-run" => opts.dry_run = true,
                "--json" => opts.json = true,
                "-h" | "--help" => return Err("help".to_string()),
                other if other.starts_with('-') => {
                    return Err(format!("unknown tune option: {other}"));
                }
                other => {
                    // Positional model path is accepted as an alias for
                    // --model so the command reads like `plan`.
                    if opts.model.as_os_str().is_empty() {
                        opts.model = PathBuf::from(other);
                    } else {
                        return Err(format!("unexpected extra argument '{other}'"));
                    }
                }
            }
        }

        if opts.model.as_os_str().is_empty() {
            return Err(
                "tune requires a model, e.g. `ghost-link tune --model models/q.gguf`".to_string(),
            );
        }
        if opts.ctx == 0 {
            return Err("--ctx must be a positive token count".to_string());
        }
        if opts.runs == 0 {
            return Err("--runs must be at least 1".to_string());
        }
        if opts.max_configs == 0 || opts.max_configs > HARD_MAX_CONFIGS {
            return Err(format!(
                "--max-configs must be between 1 and {HARD_MAX_CONFIGS} (got {})",
                opts.max_configs
            ));
        }
        if opts.max_tokens == 0 {
            return Err("--max-tokens must be at least 1".to_string());
        }
        if opts.prompt_chars == 0 {
            return Err("--prompt-chars must be at least 1".to_string());
        }
        if opts.min_free_gb < 0.0 {
            return Err("--min-free-gb must be non-negative".to_string());
        }
        Ok(opts)
    }
}

// ---------------------------------------------------------------- host / model

#[derive(Debug, Clone, PartialEq)]
pub struct HostInfo {
    pub id: String,
    pub vram_gb: f32,
    pub system_memory_gb: f32,
    pub logical_cores: usize,
}

impl HostInfo {
    pub fn from_profile(profile: &ghostlink_core::host::RuntimeProfile) -> Self {
        Self {
            id: profile.node_resources.id.clone(),
            vram_gb: profile.node_resources.vram_gb,
            system_memory_gb: profile.node_resources.system_memory_gb,
            logical_cores: profile.logical_cores.max(1),
        }
    }

    /// True when no VRAM is reported, so we cannot tell CPU-only from an iGPU.
    pub fn no_vram_reported(&self) -> bool {
        self.vram_gb <= 0.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemoryEstimate {
    pub gpu_gb: f64,
    pub ram_gb: f64,
    pub offload_fraction: f64,
    pub duplication_assumed: bool,
}

/// Conservative requirement for one config.
///
/// `offload_fraction` is the share of layers going to the GPU (`-ngl -1` means
/// all). GPU memory needs those weights plus the KV cache. System RAM needs
/// the layers that stay CPU-resident plus the KV cache plus fixed overhead; on
/// a host with no reported VRAM we also assume offloaded weights are duplicated
/// into device-local memory (the documented iGPU behavior) because we cannot
/// distinguish CPU-only from iGPU there.
pub fn estimate_memory(
    cfg: &SweepConfig,
    model: &ModelInfo,
    duplication_assumed: bool,
) -> MemoryEstimate {
    let offload_fraction = if cfg.ngl < 0 {
        1.0
    } else {
        cfg.ngl as f64 / model.n_layer as f64
    }
    .clamp(0.0, 1.0);
    let kv_gb = model.kv_bytes_per_token * cfg.ctx as f64 / 1e9;
    let gpu_gb = model.file_gb * offload_fraction + kv_gb;
    let ram_gb = model.file_gb * (1.0 - offload_fraction)
        + kv_gb
        + MEMORY_OVERHEAD_GB
        + if duplication_assumed && offload_fraction > 0.0 {
            model.file_gb * offload_fraction
        } else {
            0.0
        };
    MemoryEstimate {
        gpu_gb,
        ram_gb,
        offload_fraction,
        duplication_assumed,
    }
}

// ---------------------------------------------------------------- sweep plan

#[derive(Debug, Clone, PartialEq)]
pub struct GeneratedSweep {
    pub configs: Vec<SweepConfig>,
    pub notes: Vec<String>,
}

/// Build the capped config list. Deterministic: same inputs, same order.
pub fn generate_configs(
    opts: &TuneOptions,
    model: &ModelInfo,
    host: &HostInfo,
    tensor_split: Option<String>,
) -> GeneratedSweep {
    let mut notes = Vec::new();
    let mut ngls: Vec<i32> = vec![0];
    let quarter = (model.n_layer / 4).max(1) as i32;
    let half = (model.n_layer / 2).max(1) as i32;
    let three_quarter = ((model.n_layer * 3) / 4).max(1) as i32;
    for candidate in [quarter, half, three_quarter, model.n_layer as i32] {
        if candidate as u32 <= model.n_layer && !ngls.contains(&candidate) {
            ngls.push(candidate);
        }
    }
    ngls.push(-1);
    // Deterministic order: ascending offload, full offload (-1) last.
    ngls.sort_by(|a, b| match (a, b) {
        (-1, -1) => std::cmp::Ordering::Equal,
        (-1, _) => std::cmp::Ordering::Greater,
        (_, -1) => std::cmp::Ordering::Less,
        (a, b) => a.cmp(b),
    });

    let base_batch = if host.vram_gb >= 12.0 {
        2048
    } else if host.vram_gb >= 8.0 {
        1024
    } else {
        512
    };
    let base_ubatch = if host.vram_gb >= 8.0 { 512 } else { 128 };
    let base_threads = u32::try_from(host.logical_cores.clamp(1, 8)).unwrap_or(8);
    let batch_variants: Vec<(u32, u32)> = if opts.vary_batch && opts.max_configs >= ngls.len() * 2 {
        vec![
            (base_batch, base_ubatch),
            (base_batch.saturating_mul(2).min(4096), base_ubatch),
        ]
    } else {
        if opts.vary_batch {
            notes.push(
                "--vary-batch ignored: the config cap would be exceeded, so batch stayed fixed"
                    .to_string(),
            );
        }
        vec![(base_batch, base_ubatch)]
    };
    let thread_variants: Vec<u32> = if opts.vary_threads && opts.max_configs >= ngls.len() * 2 {
        vec![
            base_threads,
            u32::try_from(host.logical_cores.clamp(1, 32)).unwrap_or(32),
        ]
    } else {
        if opts.vary_threads {
            notes.push(
                "--vary-threads ignored: the config cap would be exceeded, so threads stayed fixed"
                    .to_string(),
            );
        }
        vec![base_threads]
    };

    let mut configs: Vec<SweepConfig> = Vec::new();
    for ngl in &ngls {
        for (batch, ubatch) in &batch_variants {
            for threads in &thread_variants {
                configs.push(SweepConfig {
                    index: configs.len() + 1,
                    ngl: *ngl,
                    tensor_split: tensor_split.clone(),
                    ctx: opts.ctx,
                    batch: *batch,
                    ubatch: *ubatch,
                    threads: *threads,
                });
            }
        }
    }

    if configs.len() > opts.max_configs {
        let kept = opts.max_configs;
        // Keep the memory-safe ends (0 and -1) when they fit, otherwise the
        // first N; the note states exactly what was dropped.
        let mut trimmed: Vec<SweepConfig> = configs
            .iter()
            .filter(|cfg| cfg.ngl == 0 || cfg.ngl == -1)
            .take(kept)
            .cloned()
            .collect();
        for cfg in configs.iter().filter(|cfg| cfg.ngl != 0 && cfg.ngl != -1) {
            if trimmed.len() >= kept {
                break;
            }
            trimmed.push(cfg.clone());
        }
        trimmed.sort_by_key(|cfg| cfg.index);
        notes.push(format!(
            "config cap: {} candidates trimmed to {kept} with --max-configs; dropped {}",
            configs.len(),
            configs.len() - kept
        ));
        configs = trimmed;
    }

    for (index, cfg) in configs.iter_mut().enumerate() {
        cfg.index = index + 1;
    }
    GeneratedSweep { configs, notes }
}

fn resolve_tensor_split(opts: &TuneOptions, host: &HostInfo) -> Result<Option<String>, String> {
    if opts.peers.is_empty() {
        return Ok(None);
    }
    let plan_opts = PlanOptions {
        model: opts.model.clone(),
        ctx_tokens: opts.ctx,
        kv_dtype: opts.kv_dtype,
        local: NodeSpec {
            id: host.id.clone(),
            vram_gb: host.vram_gb,
            system_memory_gb: host.system_memory_gb,
            rpc_build_id: None,
        },
        peers: opts.peers.clone(),
        logical_cores: host.logical_cores,
    };
    let plan = placement_plan::build_plan(&plan_opts)
        .map_err(|err| format!("cannot plan a distributed run for tuning: {err}"))?;
    let split = plan
        .tensor_split
        .iter()
        .map(|share| format!("{share:.4}"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(Some(split))
}

// ---------------------------------------------------------------- measurements

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrialStatus {
    Ok,
    Skipped,
    Failed,
}

impl TrialStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Trial {
    pub config: SweepConfig,
    pub status: TrialStatus,
    pub note: String,
    pub load_s: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub prompt_tps: Option<f64>,
    pub decode_tps: Option<f64>,
    pub prompt_tokens: Option<u32>,
    pub generated_tokens: Option<u32>,
    pub ram_mb_after_load: Option<f64>,
    pub ram_mb_after_run: Option<f64>,
    pub gpu_mem_mb: Option<f64>,
}

impl Trial {
    pub fn skipped(config: SweepConfig, note: impl Into<String>) -> Self {
        Trial {
            config,
            status: TrialStatus::Skipped,
            note: note.into(),
            load_s: None,
            ttft_ms: None,
            prompt_tps: None,
            decode_tps: None,
            prompt_tokens: None,
            generated_tokens: None,
            ram_mb_after_load: None,
            ram_mb_after_run: None,
            gpu_mem_mb: None,
        }
    }

    pub fn failed(config: SweepConfig, note: impl Into<String>) -> Self {
        Trial {
            status: TrialStatus::Failed,
            note: note.into(),
            ..Self::skipped(config, "")
        }
    }
}

pub trait Runner {
    fn available(&self) -> bool;
    fn missing_reason(&self) -> String;
    fn measure(
        &self,
        cfg: &SweepConfig,
        model: &Path,
        opts: &TuneOptions,
        host: &HostInfo,
        prompt: &str,
    ) -> Result<Trial, String>;
}

pub struct LlamaServerRunner {
    pub bin: PathBuf,
}

impl LlamaServerRunner {
    pub fn new(bin: PathBuf) -> Self {
        Self { bin }
    }
}

/// Locate llama-server using the same candidate list the native engine uses,
/// honoring GHOSTLINK_LLAMA_SERVER_BIN / --llama-server first.
pub fn find_llama_server(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return if path.is_file() {
            Some(path.to_path_buf())
        } else {
            None
        };
    }
    if let Ok(env_path) = std::env::var("GHOSTLINK_LLAMA_SERVER_BIN") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_file() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let candidates = [
        "third_party/llama.cpp/build/bin/llama-server",
        "third_party/llama.cpp/build/bin/Release/llama-server.exe",
        "third_party/llama.cpp/build/bin/llama-server.exe",
        "bin/llama-server",
        "bin/llama-server.exe",
        "target/release/llama-server",
        "target/release/llama-server.exe",
        "target/debug/llama-server",
        "target/debug/llama-server.exe",
    ];
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            roots.push(parent.to_path_buf());
            if let Some(grand) = parent.parent().and_then(|p| p.parent()) {
                roots.push(grand.to_path_buf());
            }
        }
    }
    for root in roots {
        for candidate in candidates {
            let path = root.join(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
        let side_by_side = root.join(if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        });
        if side_by_side.is_file() {
            return Some(side_by_side);
        }
    }
    None
}

fn free_port() -> u16 {
    use std::net::TcpListener;
    TcpListener::bind("127.0.0.1:0")
        .map(|listener| listener.local_addr().map(|addr| addr.port()).unwrap_or(0))
        .unwrap_or(0)
}

fn free_ram_gb() -> Option<f64> {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    Some(sys.available_memory() as f64 / 1e9)
}

fn process_ram_mb(pid: u32) -> Option<f64> {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, false);
    let pid = sysinfo::Pid::from(pid as usize);
    sys.processes()
        .get(&pid)
        .map(|process| process.memory() as f64 / 1e6)
}

fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(900))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("HTTP client builds")
}

fn post_completion(
    client: &reqwest::blocking::Client,
    base: &str,
    body: &Value,
    stream: bool,
) -> Result<reqwest::blocking::Response, String> {
    let mut payload = body.clone();
    if let Some(object) = payload.as_object_mut() {
        object.insert("stream".to_string(), json!(stream));
    }
    client
        .post(format!("{base}/completion"))
        .header("Content-Type", "application/json")
        .body(payload.to_string())
        .send()
        .map_err(|err| format!("POST /completion failed: {err}"))
}

fn wait_ready(
    client: &reqwest::blocking::Client,
    base: &str,
    child: &mut Child,
    deadline: Instant,
) -> Result<(), String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(format!("llama-server exited during load (status {status})"))
            }
            Ok(None) => {}
            Err(err) => return Err(format!("could not poll llama-server: {err}")),
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for the model to load".to_string());
        }
        match client.get(format!("{base}/props")).send() {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(_) => std::thread::sleep(Duration::from_secs(2)),
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    }
}

/// Read one streamed completion, returning TTFT (ms), the final timings, and
/// the token counts. `None` TTFT means the stream never produced a content
/// token (reported, not imputed).
fn run_streamed_request(
    client: &reqwest::blocking::Client,
    base: &str,
    body: &Value,
) -> Result<(Option<f64>, Option<Value>), String> {
    let started = Instant::now();
    let response = post_completion(client, base, body, true)?;
    if !response.status().is_success() {
        return Err(format!("/completion returned {}", response.status()));
    }
    let mut reader = BufReader::new(response);
    let mut line = String::new();
    let mut ttft_ms: Option<f64> = None;
    let mut final_json: Option<Value> = None;
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|err| format!("reading stream: {err}"))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if !trimmed.starts_with("data:") {
            continue;
        }
        let payload = trimmed.trim_start_matches("data:").trim();
        if payload == "[DONE]" {
            break;
        }
        let value: Value = match serde_json::from_str(payload) {
            Ok(value) => value,
            Err(_) => continue, // partial JSON, keep reading
        };
        if ttft_ms.is_none() {
            let has_content = value
                .get("content")
                .and_then(|content| content.as_str())
                .map(|content| !content.is_empty())
                .unwrap_or(false);
            if has_content {
                ttft_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
            }
        }
        let is_final = value
            .get("final")
            .and_then(|flag| flag.as_bool())
            .unwrap_or(false);
        if is_final || value.get("timings").is_some() {
            final_json = Some(value);
        }
    }
    Ok((ttft_ms, final_json))
}

fn run_buffered_request(
    client: &reqwest::blocking::Client,
    base: &str,
    body: &Value,
) -> Result<Value, String> {
    let response = post_completion(client, base, body, false)?;
    if !response.status().is_success() {
        return Err(format!("/completion returned {}", response.status()));
    }
    response
        .json::<Value>()
        .map_err(|err| format!("parsing /completion JSON: {err}"))
}

fn timings_from(value: &Value) -> (Option<f64>, Option<f64>, Option<u32>, Option<u32>) {
    let timings = value.get("timings").cloned().unwrap_or(Value::Null);
    let prompt_tps = timings
        .get("prompt_per_second")
        .and_then(|value| value.as_f64());
    let decode_tps = timings
        .get("predicted_per_second")
        .and_then(|value| value.as_f64());
    let prompt_tokens = timings
        .get("prompt_n")
        .and_then(|value| value.as_u64())
        .map(|value| value as u32);
    let generated_tokens = timings
        .get("predicted_n")
        .and_then(|value| value.as_u64())
        .map(|value| value as u32);
    (prompt_tps, decode_tps, prompt_tokens, generated_tokens)
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some((sorted[mid - 1] + sorted[mid]) / 2.0)
    }
}

impl Runner for LlamaServerRunner {
    fn available(&self) -> bool {
        self.bin.is_file()
    }

    fn missing_reason(&self) -> String {
        format!(
            "llama-server not found at {} (pass --llama-server or put it on PATH)",
            self.bin.display()
        )
    }

    fn measure(
        &self,
        cfg: &SweepConfig,
        model: &Path,
        opts: &TuneOptions,
        host: &HostInfo,
        prompt: &str,
    ) -> Result<Trial, String> {
        let model_info = placement_plan::describe_model(model, opts.kv_dtype)
            .map_err(|err| format!("cannot read model metadata: {err}"))?;
        let duplication_assumed = host.no_vram_reported();
        let estimate = estimate_memory(cfg, &model_info, duplication_assumed);
        let free_gb = free_ram_gb().unwrap_or(0.0);
        let duplication_note = if estimate.duplication_assumed && estimate.offload_fraction > 0.0 {
            format!(
                ", {:.2} GB assumed duplicated on an iGPU",
                model_info.file_gb * estimate.offload_fraction
            )
        } else {
            String::new()
        };
        if estimate.ram_gb > free_gb - opts.min_free_gb {
            return Err(format!(
                "memory guard: needs {:.2} GB RAM ({} GB weights/CPU layers + {:.2} GB KV + overhead{}) but only {:.2} GB free; not launched",
                estimate.ram_gb,
                model_info.file_gb * (1.0 - estimate.offload_fraction),
                model_info.kv_bytes_per_token * cfg.ctx as f64 / 1e9,
                duplication_note,
                free_gb
            ));
        }
        if estimate.gpu_gb > host.vram_gb as f64 + 1e-9 && host.vram_gb > 0.0 {
            return Err(format!(
                "memory guard: needs {:.2} GB VRAM (weights + KV) but the host reports {:.2} GB; not launched",
                estimate.gpu_gb,
                host.vram_gb
            ));
        }

        let port = free_port();
        if port == 0 {
            return Err("could not find a free localhost port".to_string());
        }
        let base = format!("http://127.0.0.1:{port}");
        let log_path = std::env::temp_dir().join(format!(
            "ghostlink-tune-{}-{}-{}.log",
            std::process::id(),
            cfg.index,
            cfg.ngl
        ));
        let mut command = Command::new(&self.bin);
        command
            .arg("-m")
            .arg(model)
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--no-warmup")
            .arg("-c")
            .arg(cfg.ctx.to_string())
            .arg("-t")
            .arg(cfg.threads.to_string())
            .arg("-b")
            .arg(cfg.batch.to_string())
            .arg("-ub")
            .arg(cfg.ubatch.to_string())
            .arg("-fa")
            .arg("on")
            .arg("-ctk")
            .arg(opts.kv_dtype.as_str())
            .arg("-ctv")
            .arg(opts.kv_dtype.as_str())
            .arg("-np")
            .arg("1")
            .arg("-ngl")
            .arg(cfg.ngl.to_string());
        if let Some(split) = &cfg.tensor_split {
            command.arg("-ts").arg(split);
        }
        let log_file = File::create(&log_path)
            .map_err(|err| format!("cannot open {}: {err}", log_path.display()))?;
        let log_file_err = log_file
            .try_clone()
            .map_err(|err| format!("cannot clone log handle: {err}"))?;
        command
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_file_err));

        let spawned = Instant::now();
        let mut child = command.spawn().map_err(|err| {
            format!(
                "failed to spawn {} for cfg {} (-ngl {}): {err}",
                self.bin.display(),
                cfg.index,
                cfg.ngl
            )
        })?;
        let pid = child.id();
        let client = http_client();
        let load_timeout = Duration::from_secs(900);
        let load_result = wait_ready(&client, &base, &mut child, Instant::now() + load_timeout);
        let load_s = spawned.elapsed().as_secs_f64();

        let mut trial = Trial {
            config: cfg.clone(),
            status: TrialStatus::Ok,
            note: String::new(),
            load_s: Some(load_s),
            ttft_ms: None,
            prompt_tps: None,
            decode_tps: None,
            prompt_tokens: None,
            generated_tokens: None,
            ram_mb_after_load: process_ram_mb(pid),
            ram_mb_after_run: None,
            gpu_mem_mb: None,
        };

        if let Err(reason) = load_result {
            trial.status = TrialStatus::Failed;
            trial.note = reason.clone();
            let log_tail = read_log_tail(&log_path, 600);
            if !log_tail.is_empty() {
                trial.note = format!("{reason}; log: {log_tail}");
            }
            let _ = child.kill();
            let _ = child.wait();
            return Ok(trial);
        }

        let body = json!({
            "prompt": prompt,
            "stream": true,
            "max_tokens": opts.max_tokens,
            "temperature": 0.0,
            "cache_prompt": false,
        });

        let mut prompt_tps = Vec::new();
        let mut decode_tps = Vec::new();
        let mut ttfts = Vec::new();
        let mut prompt_tokens = None;
        let mut generated_tokens = None;
        let mut ok_runs = 0usize;
        for _ in 0..opts.runs {
            match run_streamed_request(&client, &base, &body) {
                Ok((ttft, final_json)) => {
                    let value = final_json.unwrap_or(Value::Null);
                    let (prompt, decode, prompt_n, predicted_n) = timings_from(&value);
                    if let (Some(decode), Some(prompt)) = (decode, prompt) {
                        if decode > 0.0 && prompt > 0.0 {
                            ok_runs += 1;
                            if let Some(ttft) = ttft {
                                ttfts.push(ttft);
                            }
                            prompt_tps.push(prompt);
                            decode_tps.push(decode);
                            prompt_tokens = prompt_n;
                            generated_tokens = predicted_n;
                            continue;
                        }
                    }
                    // Fall back to a buffered request for timings.
                    match run_buffered_request(&client, &base, &body) {
                        Ok(value) => {
                            let (prompt, decode, prompt_n, predicted_n) = timings_from(&value);
                            if let (Some(decode), Some(prompt)) = (decode, prompt) {
                                if decode > 0.0 && prompt > 0.0 {
                                    ok_runs += 1;
                                    prompt_tps.push(prompt);
                                    decode_tps.push(decode);
                                    prompt_tokens = prompt_n;
                                    generated_tokens = predicted_n;
                                    continue;
                                }
                            }
                            trial.note = "llama.cpp returned no usable timings".to_string();
                        }
                        Err(err) => trial.note = err,
                    }
                }
                Err(err) => {
                    if trial.note.is_empty() {
                        trial.note = err;
                    } else {
                        trial.note = format!("{}; {err}", trial.note);
                    }
                }
            }
        }

        trial.ram_mb_after_run = process_ram_mb(pid);
        if ok_runs == 0 {
            trial.status = TrialStatus::Failed;
            if trial.note.is_empty() {
                trial.note = "no run produced prompt/decode timings".to_string();
            }
            let _ = child.kill();
            let _ = child.wait();
            return Ok(trial);
        }
        trial.prompt_tps = median(&prompt_tps);
        trial.decode_tps = median(&decode_tps);
        trial.ttft_ms = median(&ttfts);
        trial.prompt_tokens = prompt_tokens;
        trial.generated_tokens = generated_tokens;
        if ttfts.is_empty() && trial.note.is_empty() {
            trial.note = "TTFT unavailable (stream produced no content token)".to_string();
        }
        let _ = child.kill();
        let _ = child.wait();
        Ok(trial)
    }
}

fn read_log_tail(path: &Path, max_chars: usize) -> String {
    let Ok(mut contents) = std::fs::read_to_string(path) else {
        return String::new();
    };
    if contents.len() > max_chars {
        contents = contents[contents.len() - max_chars..].to_string();
    }
    contents.replace('\n', " | ")
}

// ---------------------------------------------------------------- report

#[derive(Debug, Clone, PartialEq)]
pub struct Recommendation {
    pub config_index: usize,
    pub ngl: i32,
    pub decode_tps: f64,
    pub ttft_ms: Option<f64>,
    pub ram_mb: Option<f64>,
    pub within_noise_of: Option<usize>,
    pub command: String,
    pub rationale: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SweepReport {
    pub schema_version: u32,
    pub model_path: String,
    pub model: ModelSummary,
    pub host: HostInfo,
    pub ctx: u32,
    pub kv_dtype: KvDtype,
    pub runs: usize,
    pub max_configs: usize,
    pub max_tokens: u32,
    pub measured: bool,
    pub configs: Vec<Trial>,
    pub recommendation: Option<Recommendation>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelSummary {
    pub path: String,
    pub file_bytes: u64,
    pub file_gb: f64,
    pub arch: String,
    pub quant: String,
    pub n_layer: u32,
    pub kv_bytes_per_token: f64,
}

impl SweepReport {
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        if self.measured {
            out.push_str("Ghost-link tune (capped sweep; nothing is switched automatically)\n");
        } else {
            out.push_str("Ghost-link tune (NOT MEASURED - dry run / no measurements below)\n");
        }
        out.push_str("=================================================================\n\n");
        out.push_str(&format!(
            "model  : {} ({:.3} GB, {} layers, {}, {:.0} B/token KV)\n",
            self.model.path,
            self.model.file_gb,
            self.model.n_layer,
            self.model.quant,
            self.model.kv_bytes_per_token
        ));
        out.push_str(&format!(
            "host   : {} ({:.1} GB VRAM / {:.1} GB RAM, {} cores)\n",
            self.host.id, self.host.vram_gb, self.host.system_memory_gb, self.host.logical_cores
        ));
        out.push_str(&format!(
            "sweep  : ctx {} tokens, KV {}, {} run(s) per config, max_tokens {}, fixed prompt ({} chars), up to {} configs\n",
            self.ctx,
            self.kv_dtype.as_str(),
            self.runs,
            self.max_tokens,
            DEFAULT_PROMPT_CHARS,
            self.max_configs
        ));
        if self.measured {
            out.push('\n');
        } else {
            out.push_str("mode   : dry run - no llama-server launch, so no timings exist\n\n");
        }

        out.push_str("cfg  ngl    ts          batch   ctx   thr  load_s   ttft_ms  prefill_tps  decode_tps  server_rss_mb   status\n");
        out.push_str("------------------------------------------------------------------------------------------------------\n");
        for trial in &self.configs {
            let cfg = &trial.config;
            let split = cfg.tensor_split.clone().unwrap_or_else(|| "-".to_string());
            let load = trial
                .load_s
                .map(|value| format!("{value:>7.2}"))
                .unwrap_or_else(|| "     -".to_string());
            let ttft = trial
                .ttft_ms
                .map(|value| format!("{value:>8.1}"))
                .unwrap_or_else(|| "       -".to_string());
            let prefill = trial
                .prompt_tps
                .map(|value| format!("{value:>12.1}"))
                .unwrap_or_else(|| "           -".to_string());
            let decode = trial
                .decode_tps
                .map(|value| format!("{value:>11.2}"))
                .unwrap_or_else(|| "          -".to_string());
            let ram = trial
                .ram_mb_after_load
                .map(|value| format!("{value:>15.0}"))
                .unwrap_or_else(|| "              -".to_string());
            out.push_str(&format!(
                "{:>3}  {:>4}  {:<11} {:>7}  {:>4}  {:>3}  {}  {}  {}  {}  {}   {}\n",
                cfg.index,
                cfg.ngl,
                split,
                cfg.batch,
                cfg.ctx,
                cfg.threads,
                load,
                ttft,
                prefill,
                decode,
                ram,
                trial.status.as_str()
            ));
            if !trial.note.is_empty() {
                out.push_str(&format!("     note: {}\n", trial.note.replace('\n', " | ")));
            }
        }
        out.push('\n');

        let skipped: Vec<&Trial> = self
            .configs
            .iter()
            .filter(|trial| trial.status != TrialStatus::Ok)
            .collect();
        if !skipped.is_empty() {
            out.push_str(&format!(
                "not measured: {} config(s) not measured ({})\n\n",
                skipped.len(),
                skipped
                    .iter()
                    .map(|trial| format!("cfg {} ({})", trial.config.index, trial.note))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }

        match &self.recommendation {
            Some(recommendation) => {
                let chosen = self
                    .configs
                    .iter()
                    .find(|trial| trial.config.index == recommendation.config_index);
                out.push_str(&format!(
                    "recommendation: cfg {} (-ngl {}, batch {}, ctx {}, threads {}) - decode {:.2} tok/s, TTFT {} ms, RAM after load {} MB\n",
                    recommendation.config_index,
                    recommendation.ngl,
                    chosen.map(|trial| trial.config.batch).unwrap_or(0),
                    self.ctx,
                    chosen.map(|trial| trial.config.threads).unwrap_or(0),
                    recommendation.decode_tps,
                    recommendation
                        .ttft_ms
                        .map(|value| format!("{value:.1}"))
                        .unwrap_or_else(|| "-".to_string()),
                    recommendation
                        .ram_mb
                        .map(|value| format!("{value:.0}"))
                        .unwrap_or_else(|| "-".to_string())
                ));
                if let Some(other) = recommendation.within_noise_of {
                    out.push_str(&format!(
                        "  within {NOISE_RATIO:.0}% noise of cfg {other}; preferred for lower memory / simpler config\n"
                    ));
                }
                out.push_str(&format!("  rationale: {}\n", recommendation.rationale));
                out.push_str(&format!("  rerun    : {}\n", recommendation.command));
            }
            None => out.push_str("recommendation: none - no config produced measurable timings\n"),
        }
        if !self.notes.is_empty() {
            out.push_str("\nnotes:\n");
            for note in &self.notes {
                out.push_str(&format!("  - {note}\n"));
            }
        }
        out.push('\n');
        out.push_str("This report does not change defaults, write a runtime policy, or move\n");
        out.push_str("layers while running. Speculative decoding and mid-token migration are\n");
        out.push_str("out of scope here (W3b).\n");
        out
    }

    pub fn to_json(&self) -> Value {
        json!({
            "schema_version": self.schema_version,
            "command": "tune",
            "measured": self.measured,
            "model": {
                "path": self.model.path,
                "file_bytes": self.model.file_bytes,
                "file_gb": self.model.file_gb,
                "arch": self.model.arch,
                "quant": self.model.quant,
                "n_layer": self.model.n_layer,
                "kv_bytes_per_token": self.model.kv_bytes_per_token,
            },
            "host": {
                "id": self.host.id,
                "vram_gb": self.host.vram_gb,
                "system_memory_gb": self.host.system_memory_gb,
                "logical_cores": self.host.logical_cores,
            },
            "ctx": self.ctx,
            "kv_dtype": self.kv_dtype.as_str(),
            "runs": self.runs,
            "max_configs": self.max_configs,
            "max_tokens": self.max_tokens,
            "configs": self.configs.iter().map(|trial| {
                let cfg = &trial.config;
                json!({
                    "index": cfg.index,
                    "ngl": cfg.ngl,
                    "tensor_split": cfg.tensor_split,
                    "ctx": cfg.ctx,
                    "batch": cfg.batch,
                    "ubatch": cfg.ubatch,
                    "threads": cfg.threads,
                    "status": trial.status.as_str(),
                    "note": trial.note,
                    "load_s": trial.load_s,
                    "ttft_ms": trial.ttft_ms,
                    "prompt_tps": trial.prompt_tps,
                    "decode_tps": trial.decode_tps,
                    "prompt_tokens": trial.prompt_tokens,
                    "generated_tokens": trial.generated_tokens,
                    "ram_mb_after_load": trial.ram_mb_after_load,
                    "ram_mb_after_run": trial.ram_mb_after_run,
                    "gpu_mem_mb": trial.gpu_mem_mb,
                })
            }).collect::<Vec<_>>(),
            "recommendation": self.recommendation.as_ref().map(|recommendation| json!({
                "config_index": recommendation.config_index,
                "ngl": recommendation.ngl,
                "decode_tps": recommendation.decode_tps,
                "ttft_ms": recommendation.ttft_ms,
                "ram_mb": recommendation.ram_mb,
                "within_noise_of": recommendation.within_noise_of,
                "rationale": recommendation.rationale,
                "command": recommendation.command,
            })),
            "notes": self.notes,
        })
    }
}

pub fn select_recommendation(report: &SweepReport) -> Option<Recommendation> {
    let ok: Vec<&Trial> = report
        .configs
        .iter()
        .filter(|trial| trial.status == TrialStatus::Ok)
        .collect();
    let best = ok.iter().copied().max_by(|a, b| {
        a.decode_tps
            .unwrap_or(0.0)
            .partial_cmp(&b.decode_tps.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    })?;
    let mut best_index = best.config.index;
    let mut best_decode = best.decode_tps.unwrap_or(0.0);
    let mut within_noise_of = None;
    if let Some(second) = ok
        .iter()
        .copied()
        .filter(|trial| trial.config.index != best_index)
        .max_by(|a, b| {
            a.decode_tps
                .unwrap_or(0.0)
                .partial_cmp(&b.decode_tps.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    {
        let second_decode = second.decode_tps.unwrap_or(0.0);
        if best_decode > 0.0 && (best_decode - second_decode) / best_decode < NOISE_RATIO {
            within_noise_of = Some(second.config.index);
            // Prefer the lower-memory config when the difference is noise.
            let second_ram = second.ram_mb_after_load.unwrap_or(f64::INFINITY);
            let best_ram = best.ram_mb_after_load.unwrap_or(f64::INFINITY);
            if second_ram < best_ram {
                best_index = second.config.index;
                best_decode = second_decode;
            }
        }
    }
    let chosen = report
        .configs
        .iter()
        .find(|trial| trial.config.index == best_index && trial.status == TrialStatus::Ok)?;
    let rationale = match within_noise_of {
        Some(other) => format!(
            "highest decode is cfg {} ({:.2} tok/s); cfg {other} is within {:.0}% noise and uses less RAM, so the lower-memory config is recommended",
            best.config.index,
            best_decode,
            NOISE_RATIO * 100.0
        ),
        None => format!(
            "highest measured decode ({:.2} tok/s) of {} measured configs",
            best_decode,
            report
                .configs
                .iter()
                .filter(|trial| trial.status == TrialStatus::Ok)
                .count()
        ),
    };
    Some(Recommendation {
        config_index: chosen.config.index,
        ngl: chosen.config.ngl,
        decode_tps: chosen.decode_tps.unwrap_or(best_decode),
        ttft_ms: chosen.ttft_ms,
        ram_mb: chosen.ram_mb_after_load,
        within_noise_of,
        command: chosen
            .config
            .command(Path::new(&report.model.path), report.kv_dtype),
        rationale,
    })
}

// ---------------------------------------------------------------- execution

pub fn execute_tune(opts: &TuneOptions) -> i32 {
    if !opts.model.is_file() {
        eprintln!("Error: model not found: {}", opts.model.display());
        return 2;
    }
    let model_info = match placement_plan::describe_model(&opts.model, opts.kv_dtype) {
        Ok(info) => info,
        Err(err) => {
            eprintln!("Error: cannot read model metadata: {err}");
            return 2;
        }
    };
    let profile = ghostlink_core::host::detect_runtime_profile("tune-local");
    let host = HostInfo::from_profile(&profile);
    let tensor_split = match resolve_tensor_split(opts, &host) {
        Ok(split) => split,
        Err(err) => {
            eprintln!("Error: {err}");
            return 3;
        }
    };
    let generated = generate_configs(opts, &model_info, &host, tensor_split);
    let duplication_assumed = host.no_vram_reported();
    let mut notes = generated.notes.clone();

    let explicit_bin = opts
        .llama_server
        .clone()
        .or_else(|| find_llama_server(None));
    let runner = explicit_bin.map(LlamaServerRunner::new);
    let measured = runner.as_ref().is_some_and(|runner| runner.available()) && !opts.dry_run;

    if !measured {
        if let Some(runner) = &runner {
            notes.push(runner.missing_reason());
        } else {
            notes.push(
                "no llama-server found; install one or pass --llama-server to measure a real sweep"
                    .to_string(),
            );
        }
        if opts.dry_run {
            notes.push("dry run requested with --dry-run".to_string());
        }
        notes.push(
            "no timings below are measurements; configs shown with their memory verdicts and exact commands"
                .to_string(),
        );
        let report = SweepReport {
            schema_version: TUNE_SCHEMA_VERSION,
            model_path: opts.model.display().to_string(),
            model: ModelSummary {
                path: opts.model.display().to_string(),
                file_bytes: model_info.file_bytes,
                file_gb: model_info.file_gb,
                arch: model_info.arch.clone(),
                quant: model_info.quant.clone(),
                n_layer: model_info.n_layer,
                kv_bytes_per_token: model_info.kv_bytes_per_token,
            },
            host: host.clone(),
            ctx: opts.ctx,
            kv_dtype: opts.kv_dtype,
            runs: opts.runs,
            max_configs: opts.max_configs,
            max_tokens: opts.max_tokens,
            measured: false,
            configs: generated
                .configs
                .iter()
                .map(|cfg| {
                    let estimate = estimate_memory(cfg, &model_info, duplication_assumed);
                    let free = free_ram_gb().unwrap_or(0.0);
                    let note = if estimate.ram_gb > free - opts.min_free_gb {
                        format!(
                            "memory guard: needs {:.2} GB RAM, {:.2} GB free - would not launch",
                            estimate.ram_gb, free
                        )
                    } else if estimate.gpu_gb > host.vram_gb as f64 + 1e-9 && host.vram_gb > 0.0 {
                        format!(
                            "memory guard: needs {:.2} GB VRAM, host reports {:.2} GB - would not launch",
                            estimate.gpu_gb, host.vram_gb
                        )
                    } else {
                        "dry run: memory ok, would launch (not launched)".to_string()
                    };
                    Trial {
                        config: cfg.clone(),
                        status: TrialStatus::Skipped,
                        note,
                        load_s: None,
                        ttft_ms: None,
                        prompt_tps: None,
                        decode_tps: None,
                        prompt_tokens: None,
                        generated_tokens: None,
                        ram_mb_after_load: None,
                        ram_mb_after_run: None,
                        gpu_mem_mb: None,
                    }
                })
                .collect(),
            recommendation: None,
            notes,
        };
        return emit_report(&report, opts);
    }

    let runner = runner.expect("measured implies a runner");
    let prompt = make_prompt(opts.prompt_chars);
    let mut trials = Vec::with_capacity(generated.configs.len());
    for cfg in &generated.configs {
        match runner.measure(cfg, &opts.model, opts, &host, &prompt) {
            Ok(trial) => trials.push(trial),
            Err(err) => trials.push(Trial::failed(cfg.clone(), err)),
        }
    }
    let mut report = SweepReport {
        schema_version: TUNE_SCHEMA_VERSION,
        model_path: opts.model.display().to_string(),
        model: ModelSummary {
            path: opts.model.display().to_string(),
            file_bytes: model_info.file_bytes,
            file_gb: model_info.file_gb,
            arch: model_info.arch.clone(),
            quant: model_info.quant.clone(),
            n_layer: model_info.n_layer,
            kv_bytes_per_token: model_info.kv_bytes_per_token,
        },
        host: host.clone(),
        ctx: opts.ctx,
        kv_dtype: opts.kv_dtype,
        runs: opts.runs,
        max_configs: opts.max_configs,
        max_tokens: opts.max_tokens,
        measured: true,
        configs: trials,
        recommendation: None,
        notes,
    };
    report.recommendation = select_recommendation(&report);
    emit_report(&report, opts)
}

fn make_prompt(chars: usize) -> String {
    let sentence = "Validate the rollout manifest, checksum every artifact, and refuse to promote a build whose rollback target is unreachable. ";
    if chars <= sentence.len() {
        return sentence[..chars].to_string();
    }
    let reps = chars / sentence.len();
    let mut prompt = sentence.repeat(reps);
    while prompt.len() < chars {
        prompt.push('x');
    }
    prompt.truncate(chars);
    prompt
}

fn emit_report(report: &SweepReport, opts: &TuneOptions) -> i32 {
    if opts.json {
        match serde_json::to_string_pretty(&report.to_json()) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("Error: failed to serialize report: {err}");
                return 2;
            }
        }
    } else {
        print!("{}", report.render_text());
    }
    if let Some(out) = &opts.out {
        let json = match serde_json::to_string_pretty(&report.to_json()) {
            Ok(json) => json,
            Err(err) => {
                eprintln!("Error: failed to serialize report: {err}");
                return 2;
            }
        };
        if let Err(err) = std::fs::write(out, json) {
            eprintln!("Error: failed to write {}: {err}", out.display());
            return 2;
        }
        println!("wrote JSON report to {}", out.display());
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| value.to_string()).collect()
    }

    fn model_info() -> ModelInfo {
        ModelInfo {
            path: "model.gguf".to_string(),
            file_bytes: 1_000_000_000,
            file_gb: 1.0,
            arch: "llama".to_string(),
            n_layer: 8,
            n_embd: 64,
            n_head: 4,
            n_head_kv: 2,
            head_dim: 16,
            head_dim_derived: false,
            ctx_default: 2048,
            ctx_from_metadata: true,
            quant: "Q4_K".to_string(),
            tensor_count: 100,
            kv_bytes_per_token: 1024.0,
            weight_bytes_per_layer: 125_000_000,
        }
    }

    fn host(vram_gb: f32, ram_gb: f32, cores: usize) -> HostInfo {
        HostInfo {
            id: "local".to_string(),
            vram_gb,
            system_memory_gb: ram_gb,
            logical_cores: cores,
        }
    }

    fn opts() -> TuneOptions {
        TuneOptions {
            model: PathBuf::from("model.gguf"),
            ctx: 4096,
            kv_dtype: KvDtype::F16,
            runs: 2,
            max_configs: 6,
            ..TuneOptions::default()
        }
    }

    fn cfg(index: usize, ngl: i32) -> SweepConfig {
        SweepConfig {
            index,
            ngl,
            tensor_split: None,
            ctx: 4096,
            batch: 512,
            ubatch: 128,
            threads: 8,
        }
    }

    fn trial(index: usize, ngl: i32, decode: f64, ram: f64) -> Trial {
        Trial {
            config: cfg(index, ngl),
            status: TrialStatus::Ok,
            note: String::new(),
            load_s: Some(1.0),
            ttft_ms: Some(100.0),
            prompt_tps: Some(100.0),
            decode_tps: Some(decode),
            prompt_tokens: Some(100),
            generated_tokens: Some(64),
            ram_mb_after_load: Some(ram),
            ram_mb_after_run: Some(ram),
            gpu_mem_mb: None,
        }
    }

    fn report(configs: Vec<Trial>) -> SweepReport {
        SweepReport {
            schema_version: TUNE_SCHEMA_VERSION,
            model_path: "model.gguf".to_string(),
            model: ModelSummary {
                path: "model.gguf".to_string(),
                file_bytes: 0,
                file_gb: 1.0,
                arch: "llama".to_string(),
                quant: "Q4_K".to_string(),
                n_layer: 8,
                kv_bytes_per_token: 1024.0,
            },
            host: host(8.0, 32.0, 8),
            ctx: 4096,
            kv_dtype: KvDtype::F16,
            runs: 2,
            max_configs: 6,
            max_tokens: 64,
            measured: true,
            configs,
            recommendation: None,
            notes: Vec::new(),
        }
    }

    #[test]
    fn memory_guard_scales_with_offload_fraction() {
        let info = model_info();
        let cpu_only = cfg(1, 0);
        let full = cfg(2, -1);
        let cpu = estimate_memory(&cpu_only, &info, false);
        let full = estimate_memory(&full, &info, false);
        assert_eq!(cpu.offload_fraction, 0.0);
        assert_eq!(full.offload_fraction, 1.0);
        // Without duplication, GPU weights don't occupy system RAM: full
        // offload lowers RAM need but raises GPU need.
        assert!((cpu.ram_gb - 1.504).abs() < 0.01, "cpu got {}", cpu.ram_gb);
        assert!(
            (full.ram_gb - 0.504).abs() < 0.01,
            "full got {}",
            full.ram_gb
        );
        assert!(full.gpu_gb > cpu.gpu_gb);
        assert!(
            (full.gpu_gb - 1.004).abs() < 0.01,
            "full gpu got {}",
            full.gpu_gb
        );
    }

    #[test]
    fn memory_guard_includes_duplication_only_when_assumed() {
        let info = model_info();
        let host = host(0.0, 32.0, 8);
        let cfg = cfg(1, -1);
        let assumed = estimate_memory(&cfg, &info, true);
        let not_assumed = estimate_memory(&cfg, &info, false);
        assert!(assumed.duplication_assumed);
        assert!(assumed.ram_gb > not_assumed.ram_gb);
        // 1 GB duplicated + 4 MB KV + 0.5 GB overhead.
        assert!(
            (assumed.ram_gb - 1.504).abs() < 0.01,
            "got {}",
            assumed.ram_gb
        );
        assert!(
            (not_assumed.ram_gb - 0.504).abs() < 0.01,
            "got {}",
            not_assumed.ram_gb
        );
        assert!(host.no_vram_reported());
    }

    #[test]
    fn configs_include_zero_and_full_offload_and_are_capped() {
        let info = model_info();
        let host = host(8.0, 32.0, 8);
        let opts = TuneOptions {
            max_configs: 4,
            ..opts()
        };
        let generated = generate_configs(&opts, &info, &host, None);
        assert!(generated.configs.len() <= 4);
        assert!(generated.configs.iter().any(|cfg| cfg.ngl == 0));
        assert!(generated.configs.iter().any(|cfg| cfg.ngl == -1));
        let indexes: Vec<usize> = generated.configs.iter().map(|cfg| cfg.index).collect();
        assert_eq!(
            indexes,
            (1..=indexes.len()).collect::<Vec<_>>(),
            "indexes must be dense"
        );
        assert!(
            generated.notes.iter().any(|note| note.contains("trimmed")),
            "notes should explain truncation: {:?}",
            generated.notes
        );
    }

    #[test]
    fn configs_are_deterministic_and_cover_the_offload_grid() {
        let info = model_info();
        let host = host(16.0, 64.0, 16);
        let opts = opts();
        let first = generate_configs(&opts, &info, &host, None);
        let second = generate_configs(&opts, &info, &host, None);
        assert_eq!(first, second);
        let ngls: Vec<i32> = first.configs.iter().map(|cfg| cfg.ngl).collect();
        assert!(ngls.contains(&0));
        assert!(ngls.contains(&2));
        assert!(ngls.contains(&4));
        assert!(ngls.contains(&-1));
        assert!(first.configs.iter().all(|cfg| cfg.ctx == 4096));
    }

    #[test]
    fn varying_an_axis_is_skipped_when_it_would_exceed_the_cap() {
        let info = model_info();
        let host = host(8.0, 32.0, 8);
        let opts = TuneOptions {
            max_configs: 6,
            vary_batch: true,
            ..opts()
        };
        let generated = generate_configs(&opts, &info, &host, None);
        assert!(
            generated
                .notes
                .iter()
                .any(|note| note.contains("--vary-batch ignored")),
            "notes: {:?}",
            generated.notes
        );
        assert_eq!(generated.configs.len(), 6);
    }

    #[test]
    fn invalid_options_are_rejected() {
        assert!(TuneOptions::parse(args(&["--model"])).is_err());
        assert!(TuneOptions::parse(args(&["--model", "m.gguf", "--runs", "0"])).is_err());
        assert!(TuneOptions::parse(args(&["--model", "m.gguf", "--max-configs", "0"])).is_err());
        assert!(TuneOptions::parse(args(&["--model", "m.gguf", "--max-configs", "25"])).is_err());
        assert!(TuneOptions::parse(args(&["--model", "m.gguf", "--ctx", "0"])).is_err());
        assert!(TuneOptions::parse(args(&["--model", "m.gguf", "--max-tokens", "0"])).is_err());
        assert!(TuneOptions::parse(args(&["--model", "m.gguf", "--prompt-chars", "0"])).is_err());
        assert!(TuneOptions::parse(args(&["--model", "m.gguf", "--bogus"])).is_err());
        assert!(TuneOptions::parse(args(&["--model", "m.gguf", "--kv-dtype", "fp8"])).is_err());
        assert!(TuneOptions::parse(args(&["m.gguf"])).is_ok());
    }

    #[test]
    fn recommendation_prefers_highest_decode_and_lower_memory_within_noise() {
        let report = report(vec![
            trial(1, 0, 8.0, 2000.0),
            trial(2, 4, 9.0, 3000.0),
            trial(3, -1, 9.2, 4000.0),
        ]);
        let recommendation = select_recommendation(&report).expect("recommendation");
        // cfg 3 is best at 9.2; cfg 2 is within 3% and uses less RAM, so the
        // lower-memory config wins the tie.
        assert_eq!(recommendation.config_index, 2);
        // The config it is within noise of is the runner-up (cfg 2), while the
        // fastest raw measurement was cfg 3.
        assert_eq!(recommendation.within_noise_of, Some(2));
        assert!(recommendation.rationale.contains("noise"));

        let mut loud = report.clone();
        loud.configs[2].decode_tps = Some(20.0);
        let recommendation = select_recommendation(&loud).expect("recommendation");
        assert_eq!(recommendation.config_index, 3);
        assert_eq!(recommendation.within_noise_of, None);
    }

    #[test]
    fn recommendation_is_none_when_nothing_measured() {
        let mut skipped_report = report(vec![Trial::skipped(cfg(1, 0), "memory guard")]);
        skipped_report.measured = true;
        assert!(select_recommendation(&skipped_report).is_none());
        assert!(skipped_report
            .render_text()
            .contains("recommendation: none"));
    }

    #[test]
    fn dry_run_report_is_not_measured_and_is_deterministic() {
        let info = model_info();
        let host = host(8.0, 32.0, 8);
        let opts = TuneOptions {
            dry_run: true,
            max_configs: 3,
            ..opts()
        };
        let generated = generate_configs(&opts, &info, &host, None);
        let report = SweepReport {
            schema_version: TUNE_SCHEMA_VERSION,
            model_path: "model.gguf".to_string(),
            model: ModelSummary {
                path: "model.gguf".to_string(),
                file_bytes: info.file_bytes,
                file_gb: info.file_gb,
                arch: info.arch.clone(),
                quant: info.quant.clone(),
                n_layer: info.n_layer,
                kv_bytes_per_token: info.kv_bytes_per_token,
            },
            host: host.clone(),
            ctx: opts.ctx,
            kv_dtype: opts.kv_dtype,
            runs: opts.runs,
            max_configs: opts.max_configs,
            max_tokens: opts.max_tokens,
            measured: false,
            configs: generated
                .configs
                .iter()
                .map(|cfg| Trial::skipped(cfg.clone(), "dry run"))
                .collect(),
            recommendation: None,
            notes: generated.notes,
        };
        assert_eq!(report.render_text(), report.render_text());
        assert!(report.render_text().contains("NOT MEASURED"));
        assert!(report.render_text().contains("dry run"));
        assert!(report.render_text().contains("recommendation: none"));
        assert_eq!(report.to_json()["measured"], false);
    }

    #[test]
    fn prompt_is_fixed_length_and_deterministic() {
        let prompt = make_prompt(250);
        assert_eq!(prompt.len(), 250);
        assert_eq!(prompt, make_prompt(250));
        assert_ne!(prompt, make_prompt(251));
    }

    #[test]
    fn config_command_includes_ngl_ts_and_kv_dtype() {
        let cfg = SweepConfig {
            index: 1,
            ngl: -1,
            tensor_split: Some("0.25,0.75".to_string()),
            ctx: 8192,
            batch: 1024,
            ubatch: 512,
            threads: 8,
        };
        let command = cfg.command(Path::new("m.gguf"), KvDtype::Q8_0);
        assert!(command.contains("-ngl -1"));
        assert!(command.contains("-ts 0.25,0.75"));
        assert!(command.contains("-ctk q8_0"));
        assert!(command.contains("-c 8192"));
        assert!(command.contains("-b 1024"));
    }
}
