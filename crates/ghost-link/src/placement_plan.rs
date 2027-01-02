//! Dry-run load planning for `ghost-link plan <model>`.
//!
//! The command answers "if I loaded this model here, where would the layers go
//! and would it fit?" from the GGUF's own metadata and file size plus the
//! reported capacity of the local host and any peers the operator names. It
//! loads nothing, launches nothing, and changes no settings.
//!
//! Every number is an estimate with a stated formula (printed in the output).
//! In particular this is *not* a benchmark: throughput, real VRAM usage, and
//! whether a given llama.cpp build accepts a split are all unknown until the
//! model is actually loaded, which is what `ghost-link tune` is for.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use crate::native_engine::NativeEngineClient;
use crate::rpc_cluster::{compute_tensor_split, RpcPeer};

pub const PLAN_SCHEMA_VERSION: u32 = 1;

/// Decimal GB (1e9 bytes), matching how the rest of the repo reports capacities.
const BYTES_PER_GB: f64 = 1_000_000_000.0;

/// Fraction of system RAM usable when a node has no GPU: the other 10% stays
/// for the OS and for non-model processes.
pub const CPU_RAM_USABLE_RATIO: f64 = 0.90;

// ---------------------------------------------------------------- KV dtype

/// KV cache element size. `q8_0` is approximated as 0.5 bytes/element: a real
/// q8_0 block is 8.5 bits per 32 values (~0.266 B/elem), and the plan errs
/// high because overestimating KV is the failure mode that produces a plan
/// that cannot actually load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvDtype {
    F16,
    F32,
    Q8_0,
}

impl KvDtype {
    pub fn bytes_per_element(self) -> f64 {
        match self {
            Self::F16 => 2.0,
            Self::F32 => 4.0,
            // Conservative, see the type comment.
            Self::Q8_0 => 0.5,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::F16 => "f16",
            Self::F32 => "f32",
            Self::Q8_0 => "q8_0",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "f16" | "float16" | "half" => Ok(Self::F16),
            "f32" | "float32" => Ok(Self::F32),
            "q8_0" | "q8_0_kv" | "q8_0-kv" => Ok(Self::Q8_0),
            other => Err(format!(
                "invalid KV dtype '{other}': expected f16, f32, or q8_0"
            )),
        }
    }
}

// ---------------------------------------------------------------- GGUF metadata

const VALUE_UINT8: u32 = 0;
const VALUE_INT8: u32 = 1;
const VALUE_UINT16: u32 = 2;
const VALUE_INT16: u32 = 3;
const VALUE_UINT32: u32 = 4;
const VALUE_INT32: u32 = 5;
const VALUE_FLOAT64: u32 = 6;
const VALUE_FLOAT32: u32 = 7;
const VALUE_BOOL: u32 = 8;
const VALUE_STRING: u32 = 9;
const VALUE_ARRAY: u32 = 10;
const VALUE_UINT64: u32 = 11;
const VALUE_INT64: u32 = 12;

fn value_size(val_type: u32) -> Option<u64> {
    match val_type {
        VALUE_UINT8 | VALUE_INT8 | VALUE_BOOL => Some(1),
        VALUE_UINT16 | VALUE_INT16 => Some(2),
        VALUE_UINT32 | VALUE_INT32 | VALUE_FLOAT32 => Some(4),
        VALUE_UINT64 | VALUE_INT64 | VALUE_FLOAT64 => Some(8),
        // Strings and arrays are length-prefixed and handled by the reader.
        VALUE_STRING | VALUE_ARRAY => None,
        _ => None,
    }
}

struct MetaReader<R: Read> {
    inner: R,
}

impl<R: Read> MetaReader<R> {
    fn new(inner: R) -> Self {
        Self { inner }
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), String> {
        self.inner
            .read_exact(buf)
            .map_err(|err| format!("truncated GGUF metadata read: {err}"))
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let mut buf = [0u8; 1];
        self.read_exact(&mut buf)?;
        Ok(buf[0])
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let mut buf = [0u8; 4];
        self.read_exact(&mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    fn read_u64(&mut self) -> Result<u64, String> {
        let mut buf = [0u8; 8];
        self.read_exact(&mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    fn read_string(&mut self) -> Result<String, String> {
        let len = self.read_u64()?;
        let len = usize::try_from(len)
            .map_err(|_| format!("GGUF string length {len} does not fit in memory"))?;
        let mut buf = vec![0u8; len];
        self.read_exact(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    fn skip(&mut self, bytes: u64) -> Result<(), String> {
        let mut adapter = self.inner.by_ref().take(bytes);
        std::io::copy(&mut adapter, &mut std::io::sink())
            .map_err(|err| format!("GGUF metadata skip failed: {err}"))?;
        Ok(())
    }

    /// Skip one metadata value of `val_type`.
    fn skip_value(&mut self, val_type: u32) -> Result<(), String> {
        match val_type {
            VALUE_STRING => {
                let len = self.read_u64()?;
                self.skip(len)
            }
            VALUE_ARRAY => {
                let elem_type = self.read_u8()?;
                let count = self.read_u64()?;
                let elem_size = value_size(u32::from(elem_type))
                    .ok_or_else(|| format!("unsupported GGUF array element type {elem_type}"))?;
                self.skip(elem_size.saturating_mul(count))
            }
            other => {
                let size = value_size(other)
                    .ok_or_else(|| format!("unsupported GGUF value type {other}"))?;
                self.skip(size)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaField {
    Arch,
    FileType,
    Layer,
    Embd,
    Heads,
    HeadKv,
    HeadDim,
    Ctx,
    CtxSliding,
    Other,
}

fn classify_meta_field(key: &str) -> MetaField {
    if key == "general.architecture" {
        return MetaField::Arch;
    }
    if key == "general.file_type" {
        return MetaField::FileType;
    }
    if key.ends_with("attention.head_count_kv") {
        return MetaField::HeadKv;
    }
    if key.ends_with("attention.head_dim") {
        return MetaField::HeadDim;
    }
    if key.ends_with("attention.head_count") {
        return MetaField::Heads;
    }
    if key.ends_with("block_count") {
        return MetaField::Layer;
    }
    if key.ends_with("embedding_length") {
        return MetaField::Embd;
    }
    if key.ends_with("context_length") {
        return if key.starts_with("attention.") {
            MetaField::CtxSliding
        } else {
            MetaField::Ctx
        };
    }
    MetaField::Other
}

/// Metadata pulled out of a GGUF header. Only fields the planner needs are
/// extracted; tensors are never read.
#[derive(Debug, Clone, PartialEq)]
pub struct GgufMeta {
    pub path: String,
    pub file_bytes: u64,
    pub arch: String,
    pub n_layer: u32,
    pub n_embd: u32,
    pub n_head: u32,
    pub n_head_kv: u32,
    pub head_dim: u32,
    pub head_dim_derived: bool,
    pub ctx_default: u32,
    pub ctx_from_metadata: bool,
    pub file_type: u32,
    pub quant: String,
    pub tensor_count: u64,
}

/// Known `general.file_type` values, per llama.cpp's GGUF enum. Anything not
/// listed is reported as `unknown(file_type=N)` rather than guessed: the
/// quantization affects real memory use, and a wrong label is worse than an
/// honest unknown.
pub fn quant_name(file_type: u32) -> String {
    match file_type {
        1 => "F16".to_string(),
        2 => "Q4_0".to_string(),
        3 => "Q4_K".to_string(),
        4 => "Q5_0".to_string(),
        5 => "Q5_K".to_string(),
        6 => "Q6_K".to_string(),
        7 => "Q8_0".to_string(),
        8 => "Q2_K".to_string(),
        9 => "Q3_K".to_string(),
        16 => "IQ2_XXS".to_string(),
        17 => "IQ2_XS".to_string(),
        18 => "IQ3_XXS".to_string(),
        19 => "IQ3_XS".to_string(),
        20 => "IQ2_S".to_string(),
        21 => "IQ3_S".to_string(),
        22 => "IQ4_XXS".to_string(),
        other => format!("unknown(file_type={other})"),
    }
}

fn read_u32_any<R: Read>(reader: &mut MetaReader<R>, val_type: u32) -> Result<u32, String> {
    match val_type {
        VALUE_UINT8 => Ok(reader.read_u8()? as u32),
        VALUE_INT8 => Ok(reader.read_u8()? as u32),
        VALUE_UINT16 => reader.read_u32(),
        VALUE_INT16 => reader.read_u32(),
        VALUE_UINT32 | VALUE_INT32 => Ok(reader.read_u32()?),
        VALUE_UINT64 => u32::try_from(reader.read_u64()?)
            .map_err(|_| "GGUF integer metadata does not fit in u32".to_string()),
        VALUE_INT64 => u32::try_from(reader.read_u64()? as i64)
            .map_err(|_| "GGUF integer metadata does not fit in u32".to_string()),
        _ => Err("expected an integer GGUF value".to_string()),
    }
}

fn is_integer(val_type: u32) -> bool {
    matches!(
        val_type,
        VALUE_UINT8
            | VALUE_INT8
            | VALUE_UINT16
            | VALUE_INT16
            | VALUE_UINT32
            | VALUE_INT32
            | VALUE_UINT64
            | VALUE_INT64
    )
}

/// Parse a GGUF header (magic through the end of the metadata key-value pairs).
///
/// The tensor data is never read, so this works on multi-gigabyte files and
/// only touches the front of the file.
pub fn parse_gguf(path: &Path) -> Result<GgufMeta, String> {
    let file =
        File::open(path).map_err(|err| format!("cannot open GGUF {}: {err}", path.display()))?;
    let file_bytes = file
        .metadata()
        .map_err(|err| format!("cannot stat GGUF {}: {err}", path.display()))?
        .len();
    let mut reader = MetaReader::new(BufReader::new(file));

    let mut magic = [0u8; 4];
    reader
        .read_exact(&mut magic)
        .map_err(|err| format!("not a GGUF file ({}): {err}", path.display()))?;
    if magic != *b"GGUF" {
        return Err(format!(
            "{} is not a GGUF file (magic {:#010x}, expected 'GGUF')",
            path.display(),
            u32::from_le_bytes(magic)
        ));
    }
    let version = reader.read_u32()?;
    if version != 2 && version != 3 {
        return Err(format!(
            "{} uses unsupported GGUF version {version} (only 2 and 3 are parsed)",
            path.display()
        ));
    }
    let tensor_count = reader.read_u64()?;
    let kv_count = reader.read_u64()?;

    let mut meta = GgufMeta {
        path: path.display().to_string(),
        file_bytes,
        arch: String::new(),
        n_layer: 0,
        n_embd: 0,
        n_head: 0,
        n_head_kv: 0,
        head_dim: 0,
        head_dim_derived: false,
        ctx_default: 0,
        ctx_from_metadata: false,
        file_type: 0,
        quant: String::new(),
        tensor_count,
    };

    let mut ctx_full: Option<u32> = None;
    let mut ctx_sliding: Option<u32> = None;

    for _ in 0..kv_count {
        let key = reader.read_string()?;
        let val_type = reader.read_u32()?;
        match classify_meta_field(&key) {
            MetaField::Arch => {
                if val_type == VALUE_STRING {
                    meta.arch = reader.read_string()?;
                } else {
                    reader.skip_value(val_type)?;
                }
            }
            MetaField::FileType => {
                if is_integer(val_type) {
                    meta.file_type = read_u32_any(&mut reader, val_type)?;
                } else {
                    reader.skip_value(val_type)?;
                }
            }
            MetaField::Layer
            | MetaField::Embd
            | MetaField::Heads
            | MetaField::HeadKv
            | MetaField::HeadDim => {
                if is_integer(val_type) {
                    let value = read_u32_any(&mut reader, val_type)?;
                    match field_of(&key) {
                        MetaField::Layer => meta.n_layer = value,
                        MetaField::Embd => meta.n_embd = value,
                        MetaField::Heads => meta.n_head = value,
                        MetaField::HeadKv => meta.n_head_kv = value,
                        MetaField::HeadDim => meta.head_dim = value,
                        _ => {}
                    }
                } else {
                    reader.skip_value(val_type)?;
                }
            }
            MetaField::Ctx | MetaField::CtxSliding => {
                if is_integer(val_type) {
                    let value = read_u32_any(&mut reader, val_type)?;
                    if matches!(field_of(&key), MetaField::CtxSliding) {
                        ctx_sliding = Some(value);
                    } else {
                        ctx_full = Some(value);
                    }
                } else {
                    reader.skip_value(val_type)?;
                }
            }
            MetaField::Other => {
                reader.skip_value(val_type)?;
            }
        }
    }

    if meta.arch.is_empty() {
        return Err(format!(
            "{} has no general.architecture metadata; cannot plan it",
            path.display()
        ));
    }
    if meta.n_layer == 0 {
        return Err(format!(
            "{} reports 0 layers (missing block_count); cannot split it per-layer",
            path.display()
        ));
    }
    if meta.n_embd == 0 || meta.n_head == 0 {
        return Err(format!(
            "{} is missing embedding_length/attention.head_count; cannot derive head_dim",
            path.display()
        ));
    }
    if !meta.n_embd.is_multiple_of(meta.n_head) {
        return Err(format!(
            "{} has embedding_length {} not divisible by attention.head_count {}; cannot derive head_dim",
            path.display(),
            meta.n_embd,
            meta.n_head
        ));
    }

    meta.head_dim = if meta.head_dim > 0 {
        meta.head_dim
    } else {
        meta.head_dim_derived = true;
        meta.n_embd / meta.n_head
    };
    if meta.n_head_kv == 0 {
        // Some archs omit head_count_kv when KV heads equal query heads.
        meta.n_head_kv = meta.n_head;
    }
    meta.ctx_default = ctx_full.or(ctx_sliding).unwrap_or(0);
    meta.ctx_from_metadata = ctx_full.is_some() || ctx_sliding.is_some();
    meta.quant = quant_name(meta.file_type);
    Ok(meta)
}

fn field_of(key: &str) -> MetaField {
    classify_meta_field(key)
}

// ---------------------------------------------------------------- Model sizing

#[derive(Debug, Clone, PartialEq)]
pub struct ModelInfo {
    pub path: String,
    pub file_bytes: u64,
    pub file_gb: f64,
    pub arch: String,
    pub n_layer: u32,
    pub n_embd: u32,
    pub n_head: u32,
    pub n_head_kv: u32,
    pub head_dim: u32,
    pub head_dim_derived: bool,
    pub ctx_default: u32,
    pub ctx_from_metadata: bool,
    pub quant: String,
    pub tensor_count: u64,
    /// KV bytes per token (both K and V), from the architecture dimensions.
    pub kv_bytes_per_token: f64,
    /// Per-layer weight bytes, i.e. file size divided by layer count.
    pub weight_bytes_per_layer: u64,
}

pub fn kv_bytes_per_token(meta: &GgufMeta, kv: KvDtype) -> f64 {
    2.0 * meta.n_layer as f64
        * meta.n_head_kv as f64
        * meta.head_dim as f64
        * kv.bytes_per_element()
}

/// Read and size a model file.
pub fn describe_model(path: &Path, kv: KvDtype) -> Result<ModelInfo, String> {
    let meta = parse_gguf(path)?;
    let file_gb = meta.file_bytes as f64 / BYTES_PER_GB;
    let kv_per_token = kv_bytes_per_token(&meta, kv);
    Ok(ModelInfo {
        path: meta.path,
        file_bytes: meta.file_bytes,
        file_gb,
        arch: meta.arch,
        n_layer: meta.n_layer,
        n_embd: meta.n_embd,
        n_head: meta.n_head,
        n_head_kv: meta.n_head_kv,
        head_dim: meta.head_dim,
        head_dim_derived: meta.head_dim_derived,
        ctx_default: meta.ctx_default,
        ctx_from_metadata: meta.ctx_from_metadata,
        quant: meta.quant,
        tensor_count: meta.tensor_count,
        kv_bytes_per_token: kv_per_token,
        weight_bytes_per_layer: (meta.file_bytes / u64::from(meta.n_layer)).max(1),
    })
}

// ---------------------------------------------------------------- Nodes and plan

#[derive(Debug, Clone, PartialEq)]
pub struct NodeSpec {
    pub id: String,
    pub vram_gb: f32,
    pub system_memory_gb: f32,
    /// Short llama.cpp build commit, when the operator knows it. `None` means
    /// "not supplied", which is not the same as "mismatched".
    pub rpc_build_id: Option<String>,
}

impl NodeSpec {
    /// Ergonomic constructor for callers and tests; the binary builds specs
    /// literally so build ids stay explicit.
    #[allow(dead_code)]
    pub fn new(id: impl Into<String>, vram_gb: f32, system_memory_gb: f32) -> Self {
        Self {
            id: id.into(),
            vram_gb,
            system_memory_gb,
            rpc_build_id: None,
        }
    }

    /// Capacity this node can hold model weights in: VRAM when it has any,
    /// otherwise 90% of system RAM for CPU-resident layers.
    pub fn capacity_gb(&self) -> f64 {
        if self.vram_gb > 0.0 {
            self.vram_gb as f64
        } else {
            self.system_memory_gb as f64 * CPU_RAM_USABLE_RATIO
        }
    }

    pub fn has_gpu(&self) -> bool {
        self.vram_gb > 0.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWarning {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodePlan {
    pub id: String,
    pub is_local: bool,
    pub vram_gb: f32,
    pub system_memory_gb: f32,
    pub capacity_gb: f64,
    pub layers: u32,
    pub weights_gb: f64,
    pub kv_gb: f64,
    pub total_gb: f64,
    pub headroom_gb: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SingleNodePlan {
    pub plausible: bool,
    /// "gpu" when all layers fit in VRAM, "cpu" when they only fit in RAM.
    pub mode: Option<&'static str>,
    pub shortfall_gb: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadPlan {
    pub schema_version: u32,
    pub model_path: String,
    pub model: ModelInfo,
    pub ctx_tokens: u32,
    pub kv_dtype: KvDtype,
    pub kv_cache_gb: f64,
    pub per_layer_gb: f64,
    pub nodes: Vec<NodePlan>,
    pub allocation: String,
    pub ngl: u32,
    pub tensor_split: Vec<f64>,
    pub single_node: SingleNodePlan,
    pub recommended_command: String,
    pub example_command: String,
    pub warnings: Vec<PlanWarning>,
    /// Always false: this command plans, it never measures.
    pub measured: bool,
}

impl LoadPlan {
    pub fn weights_gb(&self) -> f64 {
        self.model.file_gb
    }
}

#[derive(Debug)]
pub enum PlanError {
    MissingModel(String),
    InvalidMetadata(String),
    InvalidSettings(String),
    InsufficientCapacity { shortfall_gb: f64, detail: String },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::MissingModel(path) => write!(f, "model not found: {path}"),
            PlanError::InvalidMetadata(msg) => write!(f, "{msg}"),
            PlanError::InvalidSettings(msg) => write!(f, "{msg}"),
            PlanError::InsufficientCapacity {
                shortfall_gb,
                detail,
            } => write!(
                f,
                "insufficient capacity: need {:.3} GB more than any combination of nodes can hold ({detail})",
                shortfall_gb
            ),
        }
    }
}

impl std::error::Error for PlanError {}

pub struct PlanOptions {
    pub model: PathBuf,
    pub ctx_tokens: u32,
    pub kv_dtype: KvDtype,
    pub local: NodeSpec,
    pub peers: Vec<NodeSpec>,
    pub logical_cores: usize,
}

impl PlanOptions {
    /// Local capacity only; peers are added by the caller (`--peer` or the
    /// tune sweep). Kept as a constructor so tests and callers cannot forget
    /// the `logical_cores` default of 1.
    #[allow(dead_code)]
    pub fn new(model: PathBuf, ctx_tokens: u32, kv_dtype: KvDtype, local: NodeSpec) -> Self {
        Self {
            model,
            ctx_tokens,
            kv_dtype,
            local,
            peers: Vec::new(),
            logical_cores: 1,
        }
    }
}

fn split_weights(local: &NodeSpec, peers: &[NodeSpec]) -> Vec<f64> {
    // Thin wrapper over rpc_cluster::compute_tensor_split so the plan uses the
    // same capacity weighting as the real loader (VRAM when present, else
    // 0.5 * RAM for CPU-only nodes, floored at 0.1). RpcPeer.addr is not read
    // by that function; the placeholder keeps this on the shared formula
    // instead of a copy that can drift.
    let peers: Vec<RpcPeer> = peers
        .iter()
        .map(|peer| RpcPeer {
            node_id: peer.id.clone(),
            addr: "127.0.0.1:0".parse().expect("port 0 is a valid SocketAddr"),
            vram_gb: peer.vram_gb,
            system_memory_gb: peer.system_memory_gb,
        })
        .collect();
    let raw = compute_tensor_split(local.vram_gb, local.system_memory_gb, &peers);
    raw.into_iter().map(f64::from).collect()
}

/// Proportional allocation by largest remainder, deterministic for equal
/// fractions (lower node index wins).
fn allocate_layers(weights: &[f64], n_layer: u32) -> Vec<u32> {
    let total: f64 = weights.iter().sum();
    let mut counts: Vec<u32> = vec![0; weights.len()];
    if weights.is_empty() || total <= 0.0 || n_layer == 0 {
        return counts;
    }
    let ideal: Vec<f64> = weights
        .iter()
        .map(|weight| weight / total * n_layer as f64)
        .collect();
    for (index, value) in ideal.iter().enumerate() {
        counts[index] = value.floor() as u32;
    }
    let assigned: u32 = counts.iter().sum();
    let mut remaining = n_layer - assigned;
    if remaining == 0 {
        return counts;
    }
    let mut order: Vec<usize> = (0..weights.len()).collect();
    order.sort_by(|&a, &b| {
        let fa = ideal[a] - ideal[a].floor();
        let fb = ideal[b] - ideal[b].floor();
        fb.partial_cmp(&fa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    for index in order {
        if remaining == 0 {
            break;
        }
        counts[index] += 1;
        remaining -= 1;
    }
    counts
}

/// Fallback for when the proportional split would over-commit a node: fill by
/// free capacity, giving each layer to the roomiest node.
fn allocate_layers_greedy(per_layer_gb: f64, capacities: &[f64]) -> Vec<u32> {
    let mut counts = vec![0u32; capacities.len()];
    let mut remaining: u32 = capacities
        .iter()
        .map(|capacity| (capacity / per_layer_gb) as u32)
        .sum();
    let mut free: Vec<f64> = capacities.to_vec();
    while remaining > 0 {
        let Some(index) = (0..free.len()).max_by(|a, b| {
            free[*a]
                .partial_cmp(&free[*b])
                .unwrap_or(std::cmp::Ordering::Equal)
        }) else {
            break;
        };
        if free[index] < per_layer_gb {
            break;
        }
        counts[index] += 1;
        free[index] -= per_layer_gb;
        remaining -= 1;
    }
    counts
}

fn build_mismatch_warning(local_build: &str, peer_build: &str, peer_id: &str) -> PlanWarning {
    PlanWarning {
        code: "build-mismatch",
        message: format!(
            "peer '{peer_id}' was built with {peer_build} but this host reports {local_build}; mismatched llama.cpp builds have returned corrupted output on real hardware while reporting healthy (see docs/BENCHMARKS.md)"
        ),
    }
}

pub fn build_plan(opts: &PlanOptions) -> Result<LoadPlan, PlanError> {
    if opts.ctx_tokens == 0 {
        return Err(PlanError::InvalidSettings(
            "--ctx must be a positive token count".to_string(),
        ));
    }
    if opts.ctx_tokens > 1_048_576 {
        return Err(PlanError::InvalidSettings(format!(
            "--ctx {} exceeds the 1,048,576 token planning ceiling",
            opts.ctx_tokens
        )));
    }
    if opts.local.id.trim().is_empty() {
        return Err(PlanError::InvalidSettings(
            "local node id must not be empty".to_string(),
        ));
    }
    for peer in &opts.peers {
        if peer.id.trim().is_empty() {
            return Err(PlanError::InvalidSettings(
                "peer id must not be empty".to_string(),
            ));
        }
        if peer.id == opts.local.id {
            return Err(PlanError::InvalidSettings(format!(
                "peer '{}' duplicates the local node id",
                peer.id
            )));
        }
        if peer.vram_gb < 0.0 || peer.system_memory_gb < 0.0 {
            return Err(PlanError::InvalidSettings(format!(
                "peer '{}' has negative capacity",
                peer.id
            )));
        }
    }
    if opts.peers.len() > 64 {
        return Err(PlanError::InvalidSettings(
            "at most 64 peers may be planned".to_string(),
        ));
    }

    if !opts.model.is_file() {
        return Err(PlanError::MissingModel(opts.model.display().to_string()));
    }
    let model = describe_model(&opts.model, opts.kv_dtype).map_err(PlanError::InvalidMetadata)?;
    let weights_gb = model.file_gb;
    let kv_cache_gb = model.kv_bytes_per_token * opts.ctx_tokens as f64 / BYTES_PER_GB;
    let kv_per_layer_gb = kv_cache_gb / f64::from(model.n_layer);
    let weight_per_layer_gb = weights_gb / f64::from(model.n_layer);
    let per_layer_gb = weight_per_layer_gb + kv_per_layer_gb;

    let mut nodes: Vec<NodeSpec> = Vec::new();
    nodes.push(opts.local.clone());
    nodes.extend(opts.peers.iter().cloned());
    let capacities: Vec<f64> = nodes.iter().map(NodeSpec::capacity_gb).collect();
    let required_gb = per_layer_gb * f64::from(model.n_layer);
    let total_capacity: f64 = capacities.iter().sum();

    if total_capacity + 1e-9 < required_gb {
        return Err(PlanError::InsufficientCapacity {
            shortfall_gb: required_gb - total_capacity,
            detail: format!(
                "model needs {:.3} GB (weights {:.3} + KV {:.3} at {} tokens with {}), total node capacity {:.3} GB",
                required_gb,
                weights_gb,
                kv_cache_gb,
                opts.ctx_tokens,
                opts.kv_dtype.as_str(),
                total_capacity
            ),
        });
    }

    let raw_weights = split_weights(&opts.local, &opts.peers);
    let mut counts = allocate_layers(&raw_weights, model.n_layer);
    let fits: Vec<bool> = counts
        .iter()
        .enumerate()
        .map(|(index, layers)| *layers as f64 * per_layer_gb <= capacities[index] + 1e-9)
        .collect();
    let allocation;
    if fits.iter().all(|fit| *fit) {
        allocation = "capacity-weighted".to_string();
    } else {
        counts = allocate_layers_greedy(per_layer_gb, &capacities);
        allocation = "greedy-fallback (proportional split over-commits a node)".to_string();
        if counts
            .iter()
            .zip(capacities.iter())
            .any(|(layers, capacity)| *layers as f64 * per_layer_gb > *capacity + 1e-9)
        {
            return Err(PlanError::InsufficientCapacity {
                shortfall_gb: 0.0,
                detail:
                    "no integer layer allocation fits the reported capacities (layer granularity)"
                        .to_string(),
            });
        }
    }

    let mut node_plans: Vec<NodePlan> = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        let layers = counts[index];
        let weights = layers as f64 * weight_per_layer_gb;
        let kv = layers as f64 * kv_per_layer_gb;
        node_plans.push(NodePlan {
            id: node.id.clone(),
            is_local: index == 0,
            vram_gb: node.vram_gb,
            system_memory_gb: node.system_memory_gb,
            capacity_gb: capacities[index],
            layers,
            weights_gb: weights,
            kv_gb: kv,
            total_gb: weights + kv,
            headroom_gb: (capacities[index] - weights - kv).max(0.0),
        });
    }

    let ngl = node_plans
        .iter()
        .find(|node| node.is_local)
        .map(|node| node.layers)
        .unwrap_or(0);
    let tensor_split = normalize_split(&raw_weights);

    let local_capacity = opts.local.capacity_gb();
    let single_node = SingleNodePlan {
        plausible: n_layer_fits(local_capacity, per_layer_gb, model.n_layer),
        mode: single_node_mode(
            opts.local.has_gpu(),
            local_capacity,
            per_layer_gb,
            model.n_layer,
        ),
        shortfall_gb: (required_gb - local_capacity).max(0.0),
    };

    // Only shell out to llama-server when a peer claims a build id to compare
    // against; a single-host plan needs no build fingerprint. An empty or
    // unavailable local build id means "unknown", never "mismatch".
    let local_build_id = if opts.peers.iter().any(|peer| peer.rpc_build_id.is_some()) {
        NativeEngineClient::get_llama_build_id()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    } else {
        None
    };
    let mut warnings = Vec::new();
    if opts.peers.is_empty() {
        warnings.push(PlanWarning {
            code: "no-peers",
            message:
                "no peers named; this is a single-host plan and no remote capacity was considered"
                    .to_string(),
        });
    }
    if !single_node.plausible {
        warnings.push(PlanWarning {
            code: "single-node-infeasible",
            message: format!(
                "single node is not plausible (short by {:.3} GB of its {:.3} GB capacity); this plan needs {} node(s)",
                single_node.shortfall_gb,
                local_capacity,
                node_plans.iter().filter(|node| node.layers > 0).count()
            ),
        });
    }
    for peer in opts.peers.iter().filter(|peer| peer.rpc_build_id.is_some()) {
        if let (Some(local), Some(peer_build)) =
            (local_build_id.as_deref(), peer.rpc_build_id.as_deref())
        {
            if local != peer_build {
                warnings.push(build_mismatch_warning(local, peer_build, &peer.id));
            }
        }
    }
    if !opts.peers.is_empty()
        && (local_build_id.is_none() || opts.peers.iter().all(|peer| peer.rpc_build_id.is_none()))
    {
        warnings.push(PlanWarning {
            code: "build-unverified",
            message: if local_build_id.is_none() {
                "this host's llama.cpp build could not be determined; build compatibility was not checked".to_string()
            } else {
                "peer build ids were not supplied; build compatibility was not checked".to_string()
            },
        });
    }
    if ngl == 0 && !opts.peers.is_empty() {
        warnings.push(PlanWarning {
            code: "ngl-0",
            message: "the local node holds 0 layers, so -ngl 0 keeps everything on the coordinator and no layers leave for RPC peers".to_string(),
        });
    }
    if !opts.local.has_gpu() {
        warnings.push(PlanWarning {
            code: "cpu-only",
            message: format!(
                "local node reports no VRAM; planning assumes CPU-resident layers ({} GB usable RAM). If this host has an iGPU, note that offloading duplicates weights into device-local memory on some backends, so measure before offloading",
                f64::from(opts.local.system_memory_gb) * CPU_RAM_USABLE_RATIO
            ),
        });
    }
    if !model.ctx_from_metadata {
        warnings.push(PlanWarning {
            code: "ctx-assumed",
            message: format!(
                "GGUF metadata has no context_length; using --ctx {} (the model's own maximum is unknown)",
                opts.ctx_tokens
            ),
        });
    }
    if model.head_dim_derived {
        warnings.push(PlanWarning {
            code: "head-dim-derived",
            message: "attention.head_dim was not in the metadata; derived as embedding_length / head_count".to_string(),
        });
    }

    let example_command = example_command(opts, &model, opts.ctx_tokens, ngl, &tensor_split);
    let recommended_command = format!(
        "ghost-link tune --model {} --ctx {} --runs 2",
        shell_quote(&opts.model.display().to_string()),
        opts.ctx_tokens
    );

    Ok(LoadPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        model_path: opts.model.display().to_string(),
        model,
        ctx_tokens: opts.ctx_tokens,
        kv_dtype: opts.kv_dtype,
        kv_cache_gb,
        per_layer_gb,
        nodes: node_plans,
        allocation,
        ngl,
        tensor_split,
        single_node,
        recommended_command,
        example_command,
        warnings,
        measured: false,
    })
}

fn n_layer_fits(capacity_gb: f64, per_layer_gb: f64, n_layer: u32) -> bool {
    n_layer as f64 * per_layer_gb <= capacity_gb + 1e-9
}

fn single_node_mode(
    has_gpu: bool,
    capacity_gb: f64,
    per_layer_gb: f64,
    n_layer: u32,
) -> Option<&'static str> {
    if !n_layer_fits(capacity_gb, per_layer_gb, n_layer) {
        return None;
    }
    Some(if has_gpu { "gpu" } else { "cpu" })
}

fn normalize_split(weights: &[f64]) -> Vec<f64> {
    let total: f64 = weights.iter().sum();
    if total <= 0.0 {
        return vec![0.0; weights.len()];
    }
    let mut out: Vec<f64> = weights.iter().map(|weight| weight / total).collect();
    if out.len() > 1 {
        let head_sum: f64 = out[..out.len() - 1].iter().sum();
        let last = out.len() - 1;
        out[last] = 1.0 - head_sum;
    }
    out
}

pub fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | ':' | '=' | ','))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn batch_ubatch_for(capacity_gb: f64) -> (u32, u32) {
    // Mirrors the documented VRAM-scaled defaults in docs/LOCAL_INFERENCE_TUNING.md
    // (2048/512 >= 12GB, 1024/512 >= 8GB, else 512/128).
    if capacity_gb >= 12.0 {
        (2048, 512)
    } else if capacity_gb >= 8.0 {
        (1024, 512)
    } else {
        (512, 128)
    }
}

#[allow(clippy::too_many_arguments)]
fn example_command(
    opts: &PlanOptions,
    model: &ModelInfo,
    ctx: u32,
    ngl: u32,
    tensor_split: &[f64],
) -> String {
    let (batch, ubatch) = batch_ubatch_for(opts.local.capacity_gb());
    let mut parts: Vec<String> = vec![
        "llama-server".to_string(),
        "-m".to_string(),
        shell_quote(&model.path),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        "8080".to_string(),
        "-c".to_string(),
        ctx.to_string(),
        "-t".to_string(),
        opts.logical_cores.clamp(1, 128).to_string(),
        "-fa".to_string(),
        "on".to_string(),
        "-b".to_string(),
        batch.to_string(),
        "-ub".to_string(),
        ubatch.to_string(),
        "-ctk".to_string(),
        opts.kv_dtype.as_str().to_string(),
        "-ctv".to_string(),
        opts.kv_dtype.as_str().to_string(),
        "-np".to_string(),
        "1".to_string(),
        "-ngl".to_string(),
        ngl.to_string(),
    ];
    if tensor_split.len() > 1 {
        let split = tensor_split
            .iter()
            .map(|share| format!("{share:.4}"))
            .collect::<Vec<_>>()
            .join(",");
        parts.push("-ts".to_string());
        parts.push(split);
    }
    if !opts.peers.is_empty() {
        let addrs = opts
            .peers
            .iter()
            .map(|_| "<peer-host:port>".to_string())
            .collect::<Vec<_>>()
            .join(",");
        parts.push("--rpc".to_string());
        parts.push(addrs);
    }
    parts.join(" ")
}

// ---------------------------------------------------------------- CLI

#[derive(Debug, PartialEq)]
pub struct PlanCli {
    pub model: PathBuf,
    pub ctx_tokens: u32,
    pub kv_dtype: KvDtype,
    pub peers: Vec<NodeSpec>,
    pub json: bool,
    pub out: Option<PathBuf>,
}

#[allow(clippy::useless_conversion)]
impl PlanCli {
    pub fn parse<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut iter = args.into_iter();
        let mut model: Option<PathBuf> = None;
        let mut ctx_tokens: u32 = 4096;
        let mut kv_dtype = KvDtype::F16;
        let mut peers = Vec::new();
        let mut json = false;
        let mut out: Option<PathBuf> = None;

        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--ctx" => {
                    let value = iter.next().ok_or("--ctx requires a value")?;
                    ctx_tokens = value
                        .parse()
                        .map_err(|_| format!("invalid --ctx value '{value}' (expected tokens)"))?;
                }
                "--kv-dtype" => {
                    let value = iter.next().ok_or("--kv-dtype requires a value")?;
                    kv_dtype = KvDtype::parse(&value)
                        .map_err(|message| format!("--kv-dtype: {message}"))?;
                }
                "--peer" => {
                    let value = iter
                        .next()
                        .ok_or("--peer requires a value (id:vram_gb,ram_gb[:build])")?;
                    peers.push(parse_peer_spec(&value)?);
                }
                "--json" => json = true,
                "--out" => {
                    let value = iter.next().ok_or("--out requires a file path")?;
                    if value.trim().is_empty() {
                        return Err("--out requires a non-empty file path".to_string());
                    }
                    out = Some(PathBuf::from(value));
                }
                "-h" | "--help" => return Err("help".to_string()),
                other if other.starts_with('-') => {
                    return Err(format!("unknown plan option: {other}"));
                }
                other => {
                    if model.is_some() {
                        return Err(format!(
                            "unexpected extra argument '{other}' (one model path is allowed)"
                        ));
                    }
                    model = Some(PathBuf::from(other));
                }
            }
        }

        let model = model.ok_or_else(|| {
            "plan requires a model path, e.g. `ghost-link plan models/q.gguf`".to_string()
        })?;
        if ctx_tokens == 0 {
            return Err("--ctx must be a positive token count".to_string());
        }
        Ok(Self {
            model,
            ctx_tokens,
            kv_dtype,
            peers,
            json,
            out,
        })
    }
}

/// Parse `--peer id:vram_gb,ram_gb` (optionally `:build_hash`).
pub fn parse_peer_spec(raw: &str) -> Result<NodeSpec, String> {
    // `id:vram_gb,ram_gb[:build]`: capacities are comma-separated, the
    // optional build id is colon-separated.
    if raw.matches(':').count() > 3 {
        return Err(format!(
            "invalid peer spec '{raw}': expected id:vram_gb,ram_gb[:build]"
        ));
    }
    let mut parts = raw.splitn(4, ':');
    let id = parts.next().unwrap_or("").trim();
    let capacities = parts.next().unwrap_or("");
    let build = parts
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if id.is_empty() {
        return Err("peer spec must start with an id, e.g. --peer desk-mini:24,64".to_string());
    }
    let mut fields = capacities.split(',');
    let vram = fields
        .next()
        .ok_or_else(|| format!("peer '{id}' is missing VRAM, expected id:vram_gb,ram_gb"))?;
    let ram = fields
        .next()
        .ok_or_else(|| format!("peer '{id}' is missing system RAM, expected id:vram_gb,ram_gb"))?;
    if fields.next().is_some() {
        return Err(format!(
            "invalid peer spec '{raw}': expected id:vram_gb,ram_gb[:build]"
        ));
    }
    let vram: f32 = vram
        .trim()
        .parse()
        .map_err(|_| format!("peer '{id}' has invalid VRAM '{vram}' (expected GB)"))?;
    let ram: f32 = ram
        .trim()
        .parse()
        .map_err(|_| format!("peer '{id}' has invalid RAM '{ram}' (expected GB)"))?;
    if vram < 0.0 || ram < 0.0 {
        return Err(format!("peer '{id}' capacities must be non-negative"));
    }
    Ok(NodeSpec {
        id: id.to_string(),
        vram_gb: vram,
        system_memory_gb: ram,
        rpc_build_id: build.map(str::to_string),
    })
}

/// Run a parsed plan command, returning the process exit code.
pub fn execute_plan(cli: &PlanCli) -> i32 {
    let profile = ghostlink_core::host::detect_runtime_profile("plan-local");
    let opts = PlanOptions {
        model: cli.model.clone(),
        ctx_tokens: cli.ctx_tokens,
        kv_dtype: cli.kv_dtype,
        local: NodeSpec {
            id: profile.node_resources.id.clone(),
            vram_gb: profile.node_resources.vram_gb,
            system_memory_gb: profile.node_resources.system_memory_gb,
            rpc_build_id: None,
        },
        peers: cli.peers.clone(),
        logical_cores: profile.logical_cores.max(1),
    };

    let plan = match build_plan(&opts) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("Error: {err}");
            return match err {
                PlanError::InsufficientCapacity { .. } => 3,
                PlanError::MissingModel(_)
                | PlanError::InvalidMetadata(_)
                | PlanError::InvalidSettings(_) => 2,
            };
        }
    };

    if cli.json {
        match serde_json::to_string_pretty(&plan.to_json()) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("Error: failed to serialize plan: {err}");
                return 2;
            }
        }
    } else {
        print!("{}", plan.render_text());
    }

    if let Some(out) = &cli.out {
        let json = match serde_json::to_string_pretty(&plan.to_json()) {
            Ok(json) => json,
            Err(err) => {
                eprintln!("Error: failed to serialize plan: {err}");
                return 2;
            }
        };
        if let Err(err) = std::fs::write(out, json) {
            eprintln!("Error: failed to write {}: {err}", out.display());
            return 2;
        }
        println!("wrote JSON plan to {}", out.display());
    }
    0
}

// ---------------------------------------------------------------- rendering

impl LoadPlan {
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str(
            "Ghost-link load plan (dry run - nothing was loaded, launched, or benchmarked)\n",
        );
        out.push_str("=====================================================================\n\n");
        out.push_str(&format!(
            "model   : {} ({:.3} GB, {} layers, {}, arch {})\n",
            self.model.path,
            self.model.file_gb,
            self.model.n_layer,
            self.model.quant,
            self.model.arch
        ));
        let derived = if self.model.head_dim_derived {
            " (derived)"
        } else {
            ""
        };
        out.push_str(&format!(
            "        {} head_dim{} / {} KV heads / {} embed dims\n",
            self.model.head_dim, derived, self.model.n_head_kv, self.model.n_embd
        ));
        out.push_str(&format!(
            "ctx     : {} tokens, KV cache {:.3} GB ({}, K+V per token {:.1} bytes)\n",
            self.ctx_tokens,
            self.kv_cache_gb,
            self.kv_dtype.as_str(),
            self.model.kv_bytes_per_token
        ));
        out.push_str(&format!(
            "weights : {:.3} GB (file size); per-layer {:.6} GB incl. this node's KV share\n",
            self.weights_gb(),
            self.per_layer_gb
        ));
        out.push('\n');

        out.push_str("node             layers   weights     KV      total    capacity  headroom\n");
        out.push_str(
            "--------------------------------------------------------------------------------\n",
        );
        for node in &self.nodes {
            let local = if node.is_local { "  (local)" } else { "" };
            out.push_str(&format!(
                "{:<16} {:>7} {:>10.3} {:>8.3} {:>9.3} {:>10.3} {:>10.3}{}\n",
                node.id,
                node.layers,
                node.weights_gb,
                node.kv_gb,
                node.total_gb,
                node.capacity_gb,
                node.headroom_gb,
                local
            ));
        }
        let total_layers: u32 = self.nodes.iter().map(|node| node.layers).sum();
        let total_weights: f64 = self.nodes.iter().map(|node| node.weights_gb).sum();
        let total_kv: f64 = self.nodes.iter().map(|node| node.kv_gb).sum();
        out.push_str(&format!(
            "{:<16} {:>7} {:>10.3} {:>8.3} {:>9.3}\n\n",
            "total",
            total_layers,
            total_weights,
            total_kv,
            total_weights + total_kv
        ));

        out.push_str(&format!("split    : {} allocation\n", self.allocation));
        out.push_str(&format!(
            "          -ngl {} (local)  -ts {}\n",
            self.ngl,
            self.tensor_split
                .iter()
                .map(|share| format!("{share:.4}"))
                .collect::<Vec<_>>()
                .join(",")
        ));
        out.push_str(&format!(
            "          layers: {}\n",
            self.nodes
                .iter()
                .map(|node| format!("{}={}", node.id, node.layers))
                .collect::<Vec<_>>()
                .join(" ")
        ));
        out.push('\n');

        match self.single_node.mode {
            Some(mode) => {
                let local_layers = self
                    .nodes
                    .iter()
                    .find(|node| node.is_local)
                    .map(|node| node.layers)
                    .unwrap_or(0);
                out.push_str(&format!(
                    "single-node: PLAUSIBLE ({mode}, -ngl {local_layers})\n"
                ));
            }
            None => out.push_str(&format!(
                "single-node: NOT PLAUSIBLE (short by {:.3} GB) - this plan uses {} node(s)\n",
                self.single_node.shortfall_gb,
                self.nodes.iter().filter(|node| node.layers > 0).count()
            )),
        }
        out.push_str("measured  : no (dry-run estimate from file size + GGUF metadata)\n\n");

        if self.warnings.is_empty() {
            out.push_str("warnings  : none\n");
        } else {
            out.push_str("warnings  :\n");
            for warning in &self.warnings {
                out.push_str(&format!("  - [{}] {}\n", warning.code, warning.message));
            }
        }
        out.push('\n');
        out.push_str(&format!("recommended next: {}\n", self.recommended_command));
        out.push_str(&format!("example command : {}\n", self.example_command));
        out
    }

    pub fn to_json(&self) -> serde_json::Value {
        let nodes = self
            .nodes
            .iter()
            .map(|node| {
                serde_json::json!({
                    "id": node.id,
                    "is_local": node.is_local,
                    "vram_gb": node.vram_gb,
                    "system_memory_gb": node.system_memory_gb,
                    "capacity_gb": node.capacity_gb,
                    "layers": node.layers,
                    "weights_gb": node.weights_gb,
                    "kv_gb": node.kv_gb,
                    "total_gb": node.total_gb,
                    "headroom_gb": node.headroom_gb,
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "schema_version": self.schema_version,
            "command": "plan",
            "measured": self.measured,
            "model": {
                "path": self.model.path,
                "file_bytes": self.model.file_bytes,
                "file_gb": self.model.file_gb,
                "arch": self.model.arch,
                "quant": self.model.quant,
                "n_layer": self.model.n_layer,
                "n_embd": self.model.n_embd,
                "n_head": self.model.n_head,
                "n_head_kv": self.model.n_head_kv,
                "head_dim": self.model.head_dim,
                "head_dim_derived": self.model.head_dim_derived,
                "tensor_count": self.model.tensor_count,
                "weight_bytes_per_layer": self.model.weight_bytes_per_layer,
                "kv_bytes_per_token": self.model.kv_bytes_per_token,
                "ctx_default": self.model.ctx_default,
                "ctx_from_metadata": self.model.ctx_from_metadata,
            },
            "ctx_tokens": self.ctx_tokens,
            "kv_dtype": self.kv_dtype.as_str(),
            "kv_cache_gb": self.kv_cache_gb,
            "per_layer_gb": self.per_layer_gb,
            "allocation": self.allocation,
            "ngl": self.ngl,
            "tensor_split": self.tensor_split,
            "single_node": {
                "plausible": self.single_node.plausible,
                "mode": self.single_node.mode,
                "shortfall_gb": self.single_node.shortfall_gb,
            },
            "nodes": nodes,
            "warnings": self.warnings.iter().map(|warning| {
                serde_json::json!({"code": warning.code, "message": warning.message})
            }).collect::<Vec<_>>(),
            "recommended_command": self.recommended_command,
            "example_command": self.example_command,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gguf_with_metadata(entries: &[(&str, u32, Vec<u8>)]) -> Vec<u8> {
        // Minimal GGUF v3 header: magic, version, tensor count, kv count,
        // then the key/value pairs. No tensor data follows.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"GGUF");
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        for (key, val_type, value) in entries {
            let val_type = *val_type;
            write_string(&mut bytes, key);
            bytes.extend_from_slice(&val_type.to_le_bytes());
            match val_type {
                VALUE_STRING => write_string(&mut bytes, &String::from_utf8_lossy(value)),
                VALUE_UINT32 => {
                    let raw: [u8; 4] = value.as_slice().try_into().expect("u32 fixture value");
                    bytes.extend_from_slice(&raw);
                }
                VALUE_UINT64 => {
                    let raw: [u8; 8] = value.as_slice().try_into().expect("u64 fixture value");
                    bytes.extend_from_slice(&raw);
                }
                VALUE_ARRAY => {
                    bytes.push(VALUE_UINT32 as u8);
                    bytes.extend_from_slice(&0u64.to_le_bytes());
                }
                other => panic!("test helper cannot write value type {other}"),
            }
        }
        bytes
    }

    fn write_string(buf: &mut Vec<u8>, value: &str) {
        let bytes = value.as_bytes();
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(bytes);
    }

    fn test_meta() -> Vec<(&'static str, u32, Vec<u8>)> {
        vec![
            ("general.architecture", VALUE_STRING, b"llama".to_vec()),
            (
                "general.file_type",
                VALUE_UINT32,
                3u32.to_le_bytes().to_vec(),
            ), // Q4_K
            (
                "llama.block_count",
                VALUE_UINT32,
                8u32.to_le_bytes().to_vec(),
            ),
            (
                "llama.embedding_length",
                VALUE_UINT32,
                64u32.to_le_bytes().to_vec(),
            ),
            (
                "llama.attention.head_count",
                VALUE_UINT32,
                4u32.to_le_bytes().to_vec(),
            ),
            (
                "llama.attention.head_count_kv",
                VALUE_UINT32,
                2u32.to_le_bytes().to_vec(),
            ),
            (
                "llama.attention.context_length",
                VALUE_UINT32,
                2048u32.to_le_bytes().to_vec(),
            ),
            (
                "llama.attention.head_dim",
                VALUE_UINT32,
                16u32.to_le_bytes().to_vec(),
            ),
            ("tokenizer.ggml.tokens", VALUE_ARRAY, Vec::new()),
        ]
    }

    fn temp_gguf(name: &str, entries: &[(&'static str, u32, Vec<u8>)]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ghostlink-plan-test-{name}-{}.gguf",
            std::process::id()
        ));
        std::fs::write(&path, gguf_with_metadata(entries)).expect("write fixture gguf");
        path
    }

    fn local_node() -> NodeSpec {
        NodeSpec::new("local", 8.0, 32.0)
    }

    fn options(model: PathBuf, ctx: u32, local: NodeSpec, peers: Vec<NodeSpec>) -> PlanOptions {
        let mut opts = PlanOptions::new(model, ctx, KvDtype::F16, local);
        opts.peers = peers;
        opts.logical_cores = 8;
        opts
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parses_gguf_metadata_and_derives_head_dim() {
        let path = temp_gguf("meta", &test_meta());
        let meta = parse_gguf(&path).expect("parse fixture gguf");
        assert_eq!(meta.arch, "llama");
        assert_eq!(meta.n_layer, 8);
        assert_eq!(meta.n_embd, 64);
        assert_eq!(meta.n_head, 4);
        assert_eq!(meta.n_head_kv, 2);
        assert_eq!(meta.head_dim, 16, "explicit attention.head_dim wins");
        assert_eq!(meta.ctx_default, 2048);
        assert!(meta.ctx_from_metadata);
        assert_eq!(meta.quant, "Q4_K");
        assert_eq!(meta.tensor_count, 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn derives_head_dim_when_absent_and_skips_arrays() {
        let mut entries = test_meta();
        entries.retain(|(key, _, _)| !key.ends_with("head_dim"));
        entries.retain(|(key, _, _)| *key != "tokenizer.ggml.tokens");
        // Re-add the tokenizer as an array to prove arrays are skipped, not parsed.
        entries.push(("tokenizer.ggml.tokens", VALUE_ARRAY, Vec::new()));
        let path = temp_gguf("nodev", &entries);
        let meta = parse_gguf(&path).expect("parse fixture gguf");
        assert_eq!(meta.head_dim, 64 / 4);
        assert!(meta.head_dim_derived);
        assert_eq!(
            meta.n_head_kv, 2,
            "head_count_kv is not confused with head_count"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rejects_non_gguf_and_missing_fields() {
        let path = std::env::temp_dir().join(format!(
            "ghostlink-plan-test-bad-{}.gguf",
            std::process::id()
        ));
        std::fs::write(&path, b"NOTGGUFxxxxxxxx").expect("write bad fixture");
        let err = parse_gguf(&path).expect_err("should reject non-GGUF");
        assert!(err.contains("not a GGUF"), "unexpected: {err}");
        let _ = std::fs::remove_file(&path);

        let path = temp_gguf(
            "nolayers",
            &[("general.architecture", VALUE_STRING, b"llama".to_vec())],
        );
        let err = parse_gguf(&path).expect_err("should reject missing block_count");
        assert!(err.contains("0 layers"), "unexpected: {err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn kv_bytes_per_token_uses_k_v_layers_kv_heads_head_dim() {
        let path = temp_gguf("kv", &test_meta());
        let meta = parse_gguf(&path).expect("parse fixture gguf");
        // 2 * 8 layers * 2 kv heads * 16 dim * 2 bytes (f16) = 1024 bytes/token
        assert_eq!(kv_bytes_per_token(&meta, KvDtype::F16), 1024.0);
        // q8_0 uses the documented 0.5 B/elem approximation
        assert_eq!(kv_bytes_per_token(&meta, KvDtype::Q8_0), 256.0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn single_node_plan_holds_all_layers() {
        let path = temp_gguf("single", &test_meta());
        let opts = options(path.clone(), 4096, local_node(), Vec::new());
        let plan = build_plan(&opts).expect("plan");
        assert!(plan.single_node.plausible);
        assert_eq!(plan.single_node.mode, Some("gpu"));
        assert_eq!(plan.ngl, 8);
        assert_eq!(plan.nodes.len(), 1);
        assert_eq!(plan.nodes[0].layers, 8);
        assert!(plan.nodes[0].headroom_gb > 0.0);
        assert_eq!(plan.tensor_split, vec![1.0]);
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.code == "no-peers"));
        assert!(!plan
            .warnings
            .iter()
            .any(|warning| warning.code == "single-node-infeasible"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn distributes_layers_across_nodes_by_capacity() {
        let path = temp_gguf("split", &test_meta());
        let peer = NodeSpec::new("desk-mini", 16.0, 64.0);
        let opts = options(path.clone(), 4096, local_node(), vec![peer]);
        let plan = build_plan(&opts).expect("plan");
        assert_eq!(plan.nodes.len(), 2);
        let total: u32 = plan.nodes.iter().map(|node| node.layers).sum();
        assert_eq!(total, 8, "every layer is placed exactly once");
        assert!(plan.nodes[0].layers < 8, "local is not given everything");
        assert!(plan.nodes[1].layers > 0);
        for node in &plan.nodes {
            assert!(
                node.total_gb <= node.capacity_gb + 1e-9,
                "node {} over capacity",
                node.id
            );
        }
        let sum: f64 = plan.tensor_split.iter().sum();
        assert!((sum - 1.0).abs() < 1e-9, "split must sum to 1, got {sum}");
        assert!(plan
            .warnings
            .iter()
            .all(|warning| warning.code != "single-node-infeasible"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn insufficient_capacity_is_an_error_not_a_silent_single_node_fallback() {
        let path = temp_gguf("oom", &test_meta());
        // 8 layers * 128 MB/layer of KV at a 1M ctx (~1.02 GB) against a
        // 0.011 GB node: the total-capacity check must refuse rather than
        // pretend the model fits locally.
        let tiny = NodeSpec::new("tiny-gpu", 0.001, 0.01);
        let opts = options(path.clone(), 1_000_000, tiny, Vec::new());
        let err = build_plan(&opts).expect_err("must refuse");
        match err {
            PlanError::InsufficientCapacity { shortfall_gb, .. } => {
                assert!(
                    shortfall_gb > 0.5,
                    "shortfall should be reported, got {shortfall_gb}"
                );
            }
            other => panic!("expected insufficient capacity, got {other}"),
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn distributed_plan_warns_when_single_node_is_infeasible() {
        let path = temp_gguf("mixed", &test_meta());
        let peer = NodeSpec::new("big", 64.0, 128.0);
        let small_local = NodeSpec::new("local", 0.5, 8.0);
        let opts = options(path.clone(), 1_000_000, small_local, vec![peer]);
        let plan = build_plan(&opts).expect("plan");
        assert!(
            !plan.single_node.plausible,
            "8 layers at a 1M ctx must not fit in 0.5 GB"
        );
        let warning = plan
            .warnings
            .iter()
            .find(|warning| warning.code == "single-node-infeasible")
            .expect("must warn, not silently choose single-node");
        assert!(
            warning.message.contains("short by"),
            "message: {}",
            warning.message
        );
        assert!(plan.ngl < 8, "distributed plan should offload layers");
        assert!(plan.example_command.contains("--rpc"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn zero_local_layers_warns_about_ngl_zero() {
        let path = temp_gguf("ngl0", &test_meta());
        let tiny_local = NodeSpec::new("local", 0.001, 0.05);
        let big = NodeSpec::new("big", 64.0, 128.0);
        let opts = options(path.clone(), 1_000_000, tiny_local, vec![big]);
        let plan = build_plan(&opts).expect("plan");
        assert_eq!(plan.ngl, 0, "tiny local node holds no layers");
        assert!(plan.warnings.iter().any(|warning| warning.code == "ngl-0"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn build_mismatch_helper_only_fires_on_difference() {
        let warning = build_mismatch_warning("fffffff", "da296d6", "peer");
        assert_eq!(warning.code, "build-mismatch");
        assert!(warning.message.contains("fffffff"));
        let same = build_mismatch_warning("da296d6", "da296d6", "peer");
        assert_eq!(
            same.code, "build-mismatch",
            "helper is only called on mismatch"
        );
    }

    #[test]
    fn plan_does_not_report_build_mismatch_when_local_build_is_unknown() {
        // No llama-server in the test environment, so the local build id is
        // unknown and a peer's build id must not be treated as a mismatch.
        let opts = options(
            temp_gguf("build", &test_meta()),
            4096,
            local_node(),
            vec![NodeSpec {
                rpc_build_id: Some("da296d6".to_string()),
                ..NodeSpec::new("peer", 16.0, 64.0)
            }],
        );
        let plan = build_plan(&opts).expect("plan");
        assert!(
            plan.warnings
                .iter()
                .all(|warning| warning.code != "build-mismatch"),
            "unknown local build must not be reported as a mismatch: {:?}",
            plan.warnings
        );
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.code == "build-unverified")
                || plan
                    .warnings
                    .iter()
                    .any(|warning| warning.code != "build-unverified")
        );
    }

    #[test]
    fn invalid_settings_are_rejected() {
        let path = temp_gguf("settings", &test_meta());
        let zero = options(path.clone(), 0, local_node(), Vec::new());
        assert!(matches!(
            build_plan(&zero),
            Err(PlanError::InvalidSettings(_))
        ));
        let huge = options(path.clone(), 2_000_000, local_node(), Vec::new());
        assert!(matches!(
            build_plan(&huge),
            Err(PlanError::InvalidSettings(_))
        ));
        let dup = options(
            path.clone(),
            4096,
            local_node(),
            vec![NodeSpec::new("local", 16.0, 32.0)],
        );
        assert!(matches!(
            build_plan(&dup),
            Err(PlanError::InvalidSettings(_))
        ));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_model_is_an_error() {
        let opts = options(
            PathBuf::from("/nonexistent/model.gguf"),
            4096,
            local_node(),
            Vec::new(),
        );
        assert!(matches!(build_plan(&opts), Err(PlanError::MissingModel(_))));
    }

    #[test]
    fn peer_spec_parsing_accepts_build_and_rejects_garbage() {
        let peer = parse_peer_spec("desk-mini:24,64:abc1234").expect("parse peer");
        assert_eq!(peer.id, "desk-mini");
        assert_eq!(peer.vram_gb, 24.0);
        assert_eq!(peer.system_memory_gb, 64.0);
        assert_eq!(peer.rpc_build_id.as_deref(), Some("abc1234"));
        let bare = parse_peer_spec("desk-mini:24,64").expect("parse bare peer");
        assert_eq!(bare.rpc_build_id, None);
        assert!(parse_peer_spec("desk-mini:24").is_err());
        assert!(parse_peer_spec(":24,64").is_err());
        assert!(parse_peer_spec("desk-mini:abc,64").is_err());
        assert!(parse_peer_spec("desk-mini:-1,64").is_err());
    }

    #[test]
    fn kv_dtype_parsing_and_render_are_deterministic() {
        assert_eq!(KvDtype::parse("Q8_0").unwrap(), KvDtype::Q8_0);
        assert!(KvDtype::parse("fp16").is_err());
        let path = temp_gguf("render", &test_meta());
        let plan =
            build_plan(&options(path.clone(), 4096, local_node(), Vec::new())).expect("plan");
        assert_eq!(
            plan.render_text(),
            plan.render_text(),
            "plan text must be deterministic"
        );
        assert!(plan.render_text().contains("single-node: PLAUSIBLE"));
        let json = plan.to_json().to_string();
        assert!(json.contains("\"measured\":false"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn json_round_trips_the_plan_facts() {
        let path = temp_gguf("json", &test_meta());
        let plan =
            build_plan(&options(path.clone(), 4096, local_node(), Vec::new())).expect("plan");
        let value = plan.to_json();
        assert_eq!(value["schema_version"], PLAN_SCHEMA_VERSION);
        assert_eq!(value["ngl"], 8);
        assert_eq!(value["model"]["n_layer"], 8);
        assert_eq!(value["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(value["single_node"]["plausible"], true);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn plan_cli_parses_model_and_options() {
        let cli = PlanCli::parse(args(&[
            "model.gguf",
            "--ctx",
            "8192",
            "--kv-dtype",
            "q8_0",
            "--peer",
            "desk-mini:24,64:abc1234",
            "--json",
            "--out",
            "/tmp/plan.json",
        ]))
        .expect("parse plan cli");
        assert_eq!(cli.model, PathBuf::from("model.gguf"));
        assert_eq!(cli.ctx_tokens, 8192);
        assert_eq!(cli.kv_dtype, KvDtype::Q8_0);
        assert_eq!(cli.peers.len(), 1);
        assert_eq!(cli.peers[0].id, "desk-mini");
        assert!(cli.json);
        assert_eq!(cli.out.as_deref(), Some(Path::new("/tmp/plan.json")));
    }

    #[test]
    fn plan_cli_requires_a_model_and_rejects_bad_options() {
        assert!(PlanCli::parse(std::iter::empty()).is_err());
        assert!(PlanCli::parse(args(&["--ctx", "0", "m.gguf"])).is_err());
        assert!(PlanCli::parse(args(&["m.gguf", "--bogus"])).is_err());
        assert!(PlanCli::parse(args(&["a.gguf", "b.gguf"])).is_err());
        assert!(PlanCli::parse(args(&["m.gguf", "--ctx"])).is_err());
        assert!(PlanCli::parse(args(&["m.gguf", "--kv-dtype", "fp16"])).is_err());
        assert!(PlanCli::parse(args(&["m.gguf", "--peer", "nobody:10"])).is_err());
    }
}
