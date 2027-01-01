# Auto-placement and tuning: scope, contracts, and handoff

Status: W3a slice (`ghost-link plan` and `ghost-link tune`) on branch
`perf/runtime-tune-plan`. This document describes what those commands do, what
they deliberately do **not** do, and how the runtime policy work (W3b) can use
their output. The `off`/`auto`/`forced` runtime policy, continuous rebalancing,
mid-token migration, and speculative decoding are **not** implemented here and
are owned by W3b.

---

## 1. `ghost-link plan <model>` — static dry-run plan

`plan` answers one question without changing state: *if this model were loaded
here with these peers at this context and KV dtype, which layers would live
where, and does it fit?*

Inputs: the GGUF file (header only), `--ctx` (default 4096), `--kv-dtype`
(default f16), and zero or more `--peer id:vram_gb,ram_gb[:build]` specs. The
local host's VRAM/RAM/cores come from the runtime profile.

Outputs (text or JSON, schema version 1):

- per-node `layers`, `weights_gb`, `kv_gb`, `total_gb`, `capacity_gb`,
  `headroom_gb`, and `is_local`;
- `allocation` (`capacity-weighted` or `greedy-fallback`), `ngl` for the local
  node, and `tensor_split` shares summing to 1;
- `single_node.plausible` / `mode` (`gpu` | `cpu`) / `shortfall_gb`;
- `warnings[]` with stable `code` + message;
- `recommended_command` (a `ghost-link tune` invocation) and
  `example_command` (an explicit `llama-server` line, with
  `<peer-host:port>` placeholders when peers are named);
- `measured: false` — always, for this command.

Formulas (also printed with the plan):

- weights = file size; per-layer weights = file size / `block_count`.
- KV = `2 * n_layer * n_head_kv * head_dim * bytes_per_element`, with f16 = 2 B,
  f32 = 4 B, q8_0 = 0.5 B (conservative approximation). The plan prints
  bytes/token and the KV total so the assumption is auditable.
- node capacity = VRAM when present, else 90% of system RAM (CPU-resident).
- allocation = `compute_tensor_split` weights, largest-remainder layer counts,
  with a greedy free-capacity fallback when the proportional split would
  over-commit a node; if even that cannot fit, the command exits 3 instead of
  producing a plan that cannot load.

Exit codes: `0` ok (warnings are not failures), `2` model/metadata/settings
error (missing file, non-GGUF, missing/zero layers, embedding/head count
incompatible, invalid `--ctx`/`--kv-dtype`/peer spec), `3` insufficient
capacity.

Warning codes: `no-peers`, `single-node-infeasible`, `build-unverified`,
`build-mismatch`, `ngl-0`, `cpu-only`, `ctx-assumed`, `head-dim-derived`.

Determinism: same inputs and same host profile produce identical text and JSON
(verified by test). GGUF parsing reads the header only, so it works on large
files without loading tensors; malformed/truncated metadata is an error, not a
guess.

JSON: `--json` prints the plan; `--out <path>` writes the same JSON and prints
the path. Consumers should key on `schema_version` (currently `1`) and treat
`measured: false` as "estimate only".

## 2. `ghost-link tune --model <gguf>` — capped, explainable sweep

`tune` measures candidate `llama-server` configurations on the machine that
runs the command (or across named peers, reusing the plan's split) and recommends
one. It does not modify any default, does not start a service, and never
silently switches backends: every row is an explicit command line.

Behavior:

- Candidate configs: `-ngl` 0, quarter/half/three-quarter/full, and `-1`
  (full offload), plus optional batch/thread variants. Hard cap 24, default 6
  (`--max-configs`); when the cap trims, the note states how many candidates
  were dropped and the kept set includes `-ngl 0` and `-1` when they fit.
- Before every launch: a memory estimate (CPU-layer weights + KV + 0.5 GB
  overhead, plus assumed iGPU duplication when no VRAM is reported) against free
  RAM minus `--min-free-gb` (default 1 GB), and the GPU estimate against
  reported VRAM. Refusals are `skipped` rows with the reason — never launched,
  never retried with different settings.
- Measurement: one fixed prompt (`--prompt-chars`, default 1200) and fixed
  `--max-tokens` (default 64), temperature 0, `cache_prompt: false`, `--runs`
  per config (default 2). TTFT is wall time to the first content token; prefill
  and decode come from llama.cpp `timings`. Median across runs.
- Report: per-config `load_s`, `ttft_ms`, `prompt_tps`, `decode_tps`,
  `ram_mb_after_load`, status/note; then a recommendation with rationale and the
  exact rerun command.
- Recommendation rule: highest measured decode; if the runner-up is within 3%
  (noise), prefer the lower-RAM config and record `within_noise_of`. If nothing
  produced timings, `recommendation: null` and the report says so explicitly.
- No llama-server / `--dry-run`: prints the table with memory verdicts and
  commands, marks rows `skipped`, and states that no timings exist. This is a
  dry run, not a measurement.
- JSON: `--json` / `--out <path>` (schema version 1, `measured` flag,
  per-config timings, recommendation or null, notes).

`tune` measures the raw `llama-server` it launches, not the Ghostlink proxy
path, so its numbers are llama.cpp timings plus wall-clock TTFT. Point it at a
built binary with `--llama-server` or `GHOSTLINK_LLAMA_SERVER_BIN`.

## 3. What this slice deliberately does not do

- No runtime policy: no `off`/`auto`/`forced` mode, no automatic placement at
  request time, no writes to config/defaults, no backend switching.
- No continuous rebalancing, no mid-token/mid-request migration, no speculative
  decoding (W3b).
- No benchmark claims: `plan` never measures; `tune` measures only the configs
  it runs, with the run counts and prompt/output lengths stated in the report.
  Stub or synthetic timings are never presented as model throughput.
- No GPU assumptions: planning works with VRAM or RAM, and reports when VRAM is
  unknown. GPU testing is out of scope for this slice.

## 4. Handoff to W3b (runtime policy)

The runtime policy can consume, without re-deriving anything:

1. `plan --json` for the static split/`-ngl`/`-ts`, capacity/headroom, and
   warnings (in particular `build-mismatch`, `single-node-infeasible`,
   `ngl-0`, `build-unverified`) when a request is scheduled.
2. `tune --json` for measured decode/TTFT/memory per candidate and the
   recommendation, when a human asks "what should I run here?" — with the
   caveat that it is a capped, one-shot measurement on that machine, not a
   per-request decision.

W3b's policy should treat `measured: false` and `recommendation: null` as
"no evidence" and fall back to explicit/operator configuration, not to a guess.
Planners do not own runtime state; the policy layer does. Any future automatic
placement must re-check capacity and build ids at request time rather than
relying on a plan produced earlier, and must keep the same exit-code/warning
semantics so an infeasible plan is a visible error.

## 5. Measurement status of this slice

Measured (this environment, CPU/loopback, no GPU, no real GGUF weights or
llama-server build): plan output and determinism, split/warning logic, exit
codes for missing model/invalid settings/insufficient capacity, the tune loop
against a loopback stub `llama-server` returning synthetic timings (spawn,
readiness, TTFT, timings, memory guard, recommendation, JSON), and the
no-server dry run (all rows `skipped`, no timings).

Not measured: real model latency/throughput, real VRAM/RAM use, real
llama.cpp flag acceptance (e.g. `-ts`, `-ctk/-ctv` on a specific build), and
anything GPU-related. The stub timings are synthetic. Those remain open and must
be measured on the reference hardware (see the earlier manual numbers in
`docs/LOCAL_INFERENCE_TUNING.md`) before being quoted as results.
## 6. W3b: optional `distribution_mode` and `doctor --distributed`

New optional setting `distribution_mode` = `off | auto | forced`. When the key
is absent (or `null`), behavior is exactly the legacy
`distributed_inference` bool / `require_cluster_offload` semantics: no default
change.

Precedence (explicit `distribution_mode` wins over the legacy flags):

1. `off`: single-node. If the model does not fit locally, the decision fails
   closed (`mode-off-infeasible`) instead of silently distributing; this beats
   `require_cluster_offload` (explicit `off` is authoritative).
2. `auto` (v1, safe): single-node when the model fits locally; distributed only
   when single-node is infeasible or explicitly required
   (`distributed_inference` or `require_cluster_offload`). A fitting model is
   never split for an assumed speedup; no split-speedup threshold exists.
3. `forced`: distributed required; fails closed when peers are missing,
   build IDs mismatch (unless `rpc_allow_unknown_build_id`), offload is a no-op
   (`-ngl 0`, split total zero, or remote share below the 1% minimum), or no
   valid split exists. `require_cluster_offload` is satisfied by `forced` and
   does not override `off`/`auto` (with `auto`, it acts as "explicitly
   required"; with `off`, `off` wins).

`auto` never guesses throughput: a fitting model stays single-node, and a
measured split-speedup threshold, if ever added, must be opt-in.

`ghost-link doctor --distributed [--model <gguf>]` adds a `distributed` area to
the existing doctor JSON/text (and `"skip"` counts), covering peer discovery,
build IDs, TLS/admission, aggregate VRAM/RAM, the W3a split plan via `--model`,
`-ngl 0`/no-op detection, and a recommendation. Without `--model` it reports
cluster readiness/limitations and states that a model-specific plan needs
`--model` (split-plan/no-op checks are `SKIP`). `--local-vram`/`--local-ram`
override reported capacity for fixtures/CI; `--json` writes the report and
nonzero exit signals a failed check under `--strict`/distributed failure.

Not measured here: real model latency/throughput, real VRAM/RAM use, GPU
behavior, and live load-path enforcement of `distribution_mode`. The decision
policy lives in `placement_policy::decide_placement` and is exercised by the
doctor/unit tests; enforcing it in the live load path (GUI auto-placement) is a
follow-up, with no throughput claims in this slice.
