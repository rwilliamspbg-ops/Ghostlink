import { resolveApiBase } from "./config";

export interface Project {
  id: string;
  name: string;
  kind: 'code' | 'work';
  root_path: string;
  allowed_tools: string[];
  default_model?: string;
  created_at: string;
}

export interface TaskBudget {
  max_steps: number;
  max_tokens?: number;
  max_minutes: number;
}

export interface Task {
  id: string;
  project_id: string;
  goal: string;
  acceptance_criteria?: string;
  status: 'queued' | 'running' | 'needs_review' | 'accepted' | 'rejected' | 'blocked' | 'cancelled';
  parent_id?: string;
  budget: TaskBudget;
  created_at: string;
  updated_at: string;
}

export interface AgentRun {
  id: string;
  task_id: string;
  role: string;
  model: string;
  status: string;
  step_count: number;
  token_count: number;
  started_at: string;
  finished_at?: string;
  error?: string;
}

export interface ReviewDiff {
  path: string;
  unified_diff: string;
  original: string;
  proposed: string;
}

export interface ReviewCommand {
  argv: string[];
  judge: 'allow' | 'deny' | 'pause';
  exit: number;
  excerpt: string;
}

export interface VerificationResult {
  argv: string[];
  exit: number;
  passed: boolean;
  /** Captured output, truncated by the backend -- enough to see why it failed. */
  excerpt: string;
  timed_out?: boolean;
}

export interface ReviewPacket {
  id: string;
  task_id: string;
  run_id: string;
  summary: string;
  diffs: ReviewDiff[];
  commands: ReviewCommand[];
  checks: string[];
  risks: string[];
  /**
   * Results of the project's own verification plan. Absent or empty means
   * nothing was run -- which is NOT the same as "passed". The backend keeps that
   * distinction (see `ReviewPacket::verification_passed` returning Option<bool>)
   * and the review pane has to preserve it too, or an unverified change renders
   * as green.
   */
  verification?: VerificationResult[];
  /**
   * Which cluster node this run was placed on, and why. Absent in single-node
   * mode -- the backend omits the field rather than sending null, so `undefined`
   * here means "no cluster", never "cluster but unplaced".
   */
  placement?: PlacementDecision;
  /**
   * What accelerator work the run actually did. Absent in single-node mode.
   */
  accelerator_usage?: AcceleratorUsage;
  /**
   * What was dropped when the transcript no longer fit the context budget.
   * Absent when nothing was compacted.
   */
  context_summary?: ContextSummary;
  created_at: string;
}

export interface PlacementDecision {
  task_id: string;
  assigned_node: string;
  node_capability: NodeCapability;
  rationale: string;
  alternative_nodes: string[];
}

export interface NodeCapability {
  node_id: string;
  name: string;
  status: string;
  vram_gb: number;
  system_memory_gb: number;
  compute_capability: string;
  gpu_name?: string;
  available_vram_gb: number;
  avg_latency_us: number;
  streaming_layers?: [number, number];
}

export interface AcceleratorUsage {
  node_id: string;
  compute_capability: string;
  gpu_name?: string;
  vram_free_gb: number;
  commands_executed: number;
  tokens_generated: number;
}

export interface ContextSummary {
  original_turn_count: number;
  summary_text: string;
  key_decisions: string[];
  files_modified: string[];
}

export interface TaskEvent {
  task_id: string;
  ts: number;
  kind: string;
  payload: any;
}

import axios, { AxiosInstance } from 'axios';
import { Model, Metric, MetricSample, Session, Worker, Settings, McpServer, McpServerInput, WorkspaceEntry, PendingApproval } from './store';
import { InferenceEngineDescriptor } from './types/engines';

export type MetricsHistoryPoint = MetricSample;

export interface ClusterTopologyNode {
  id: string;
  label: string;
  compute_capability: string;
  vram_gb: number;
  system_memory_gb: number;
  status: string;
  latency_us: number;
  throughput_gbps: number;
  latency_history_us: number[];
  throughput_history_gbps: number[];
  ip_address?: string | null;
  streaming_layers?: { start: number; end: number } | null;
  rpc_port?: number | null;
  contribute_compute?: boolean;
  build_id_status?: string;
  secret_status?: string;
  allowlist_status?: string;
  role?: string;
  excluded_reason?: string | null;
}

export interface TensorSplitDetail {
  node_id: string;
  label: string;
  weight: number;
  percentage: number;
  vram_gb: number;
}

export interface ClusterTopologyPlacementPlan {
  distributed_active: boolean;
  has_plan: boolean;
  model_name?: string | null;
  summary_text: string;
  tensor_splits: TensorSplitDetail[];
  rpc_hosts: string[];
}

export interface ClusterTopologyEdge {
  from: string;
  to: string;
  latency_us: number;
  throughput_gbps: number;
}

export interface ClusterTopology {
  summary: {
    node_count: number;
    active_nodes: number;
    total_vram_gb: number;
    total_system_memory_gb: number;
  };
  nodes: ClusterTopologyNode[];
  edges: ClusterTopologyEdge[];
  placement_plan?: ClusterTopologyPlacementPlan;
}

type CircuitState = 'closed' | 'open' | 'half-open';

export interface CircuitBreakerState {
  failures: number;
  successes: number;
  state: CircuitState;
  lastFailureTime: number;
}

let unauthorizedHandler: (() => void) | null = null;

/** Register a callback invoked when an unauthenticated request returns 401
 * and no key is set (first run / key gate). Pass null to unregister. */
export function setUnauthorizedHandler(handler: (() => void) | null): void {
  unauthorizedHandler = handler;
}

export class GhostlinkAPI {
  private http: AxiosInstance;
  private requestTimeout = [5000, 120000] as const;
  // Keep credentials in memory only (not localStorage/sessionStorage) to avoid
  // clear-text persistence in browser storage.
  private apiKey = '';
  // Tool-calling turns (initial send and tool-confirm resume) can run several
  // full generate() rounds plus a real MCP tool call each, on top of however
  // long the model itself takes - confirmed live at just over 2 minutes with
  // a reasoning model and a Docker MCP gateway call, past the 120s default
  // above. That silently aborted the request client-side with no error and no
  // UI update, leaving a stale "Approval needed" prompt even though the
  // backend had actually finished. Give both call sites real headroom.
  private toolCallTimeout = 300000;
  private circuitBreaker: CircuitBreakerState = {
    failures: 0,
    successes: 0,
    state: 'closed',
    lastFailureTime: 0,
  };

  constructor(apiBase: string) {
    this.http = axios.create({
      baseURL: apiBase.trim(),
      timeout: this.requestTimeout[1],
    });

    this.http.interceptors.request.use((config) => {
      const apiKey = this.getApiKey();
      if (apiKey) {
        config.headers = config.headers ?? {};
        config.headers.Authorization = `Bearer ${apiKey}`;
      }
      return config;
    });

    this.http.interceptors.response.use(
      (response) => {
        this.recordSuccess();
        return response;
      },
      (error) => {
        if (error?.response?.status === 401 && !this.getApiKey()) {
          unauthorizedHandler?.();
        }
        this.recordFailure();
        return Promise.reject(error);
      }
    );
  }

  /** Reads the API key/token currently set for this app session. */
  getApiKey(): string {
    return this.apiKey;
  }

  getApiBaseUrl(): string {
    return this.http.defaults.baseURL || resolveApiBase();
  }

  private recordSuccess(): void {
    this.circuitBreaker.failures = 0;
    this.circuitBreaker.successes += 1;
    this.circuitBreaker.state = "closed";
  }

  private recordFailure(): void {
    this.circuitBreaker.failures += 1;
    this.circuitBreaker.lastFailureTime = Date.now();
    if (this.circuitBreaker.failures >= 5) {
      this.circuitBreaker.state = "open";
    }
  }

  /** Sets the in-memory API key (or JWT) used to authenticate every request from
   * here on — every call already in flight keeps its old header, but the
   * interceptor reads fresh on each new request, so this takes effect
   * immediately. Pass an empty string to clear it. */
  setApiKey(key: string): void {
    this.apiKey = key;
  }

  private isNotFound(error: any): boolean {
    return Number(error?.response?.status) === 404;
  }

  getCircuitBreakerState(): CircuitBreakerState {
    return { ...this.circuitBreaker };
  }

  resetCircuitBreaker(): void {
    this.circuitBreaker = {
      failures: 0,
      successes: 0,
      state: 'closed',
      lastFailureTime: 0,
    };
  }

  async getHealth() {
    try {
      const response = await this.http.get('/health', { timeout: 4000 });
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error?.message ?? String(error) };
    }
  }

  async getModels(): Promise<{ models: Model[]; current_model: string; error?: string }> {
    try {
      const response = await this.http.get('/api/models', { timeout: 4000 });
      const models = (response.data.models || []).map((m: any) => {
        const rawStatus = (m.status || 'unknown').toString().trim();
        const normalizedStatus =
          rawStatus.toLowerCase() === 'loaded'
            ? 'Loaded'
            : rawStatus.toLowerCase() === 'ready'
            ? 'Ready'
            : rawStatus;
        const type = m.type || 'unknown';
        // The backend marks catalog/placeholder entries (never downloaded,
        // no local_path) with status "Ready" too — it doesn't distinguish
        // them from a real, loadable local file. Status alone can't tell
        // them apart; a non-empty local_path is the only reliable signal
        // that the model actually exists on disk and can be loaded.
        const hasLocalFile = typeof m.local_path === 'string' && m.local_path.trim() !== '';
        const usable = normalizedStatus === 'Loaded' || (normalizedStatus === 'Ready' && hasLocalFile);
        return {
          ...m,
          status: normalizedStatus,
          type,
          usable,
        };
      });
      return { models, current_model: response.data.current_model };
    } catch (error: any) {
      return { models: [], current_model: 'none', error: error.message };
    }
  }

  async loadModel(modelName: string) {
    try {
      const response = await this.http.post('/api/models/load', { model: modelName });
      // The backend returns HTTP 200 with an `error` field in the body when
      // it rejects the load (e.g. no local GGUF path for a catalog/placeholder
      // model) — it never throws for this case, so axios never lands in catch.
      // Without this check, a rejected load looked identical to a real one.
      if (response.data?.error) {
        return { success: false, error: response.data.error };
      }
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async downloadModel(modelId: string) {
    try {
      const response = await this.http.post('/api/models/download', { model_id: modelId });
      // Same 200-with-error-body pattern as loadModel above.
      if (response.data?.error) {
        return { success: false, error: response.data.error };
      }
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async getDownloadProgress(
    modelId: string
  ): Promise<{ progress: number; status: string; bytesDownloaded?: number; totalBytes?: number; error?: string }> {
    try {
      const response = await this.http.get('/api/models/download/progress', { params: { model_id: modelId } });
      const rawProgress = Number(response.data?.progress ?? 0);
      const progress = Number.isFinite(rawProgress) ? Math.max(0, Math.min(1, rawProgress)) : 0;
      const status = String(response.data?.status ?? 'unknown');
      const bytesDownloaded = Number(response.data?.bytes_downloaded);
      const totalBytes = Number(response.data?.total_bytes);
      return {
        progress,
        status,
        bytesDownloaded: Number.isFinite(bytesDownloaded) ? bytesDownloaded : undefined,
        totalBytes: Number.isFinite(totalBytes) && totalBytes > 0 ? totalBytes : undefined,
        error: response.data?.error ?? undefined,
      };
    } catch (error: any) {
      try {
        // Fallback for backends that expose aggregate status instead of a per-model progress endpoint.
        const statusResponse = await this.http.get('/api/models/status');
        const downloadingModels = statusResponse.data?.downloading_models;

        if (Array.isArray(downloadingModels)) {
          const isDownloading = downloadingModels.includes(modelId);
          return {
            progress: isDownloading ? 0 : 1,
            status: isDownloading ? 'downloading' : 'completed',
          };
        }

        if (downloadingModels && typeof downloadingModels === 'object') {
          const rawValue = Number((downloadingModels as Record<string, unknown>)[modelId] ?? 0);
          const progress = Number.isFinite(rawValue) ? Math.max(0, Math.min(1, rawValue)) : 0;
          return {
            progress,
            status: progress >= 1 ? 'completed' : 'downloading',
          };
        }

        return { progress: 0, status: 'unknown', error: error.message };
      } catch (fallbackError: any) {
        return {
          progress: 0,
          status: 'unknown',
          error: fallbackError.response?.data?.error || fallbackError.message || error.message,
        };
      }
    }
  }

  async deleteModel(modelName: string) {
    try {
      const response = await this.http.delete(`/api/models/${encodeURIComponent(modelName)}`);
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async unloadModel(modelName: string) {
    try {
      const response = await this.http.post(`/api/models/${encodeURIComponent(modelName)}/unload`);
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async listPartialDownloads(): Promise<{ partials: { filename: string; size_bytes: number; age_secs: number }[]; error?: string }> {
    try {
      const response = await this.http.get('/api/models/partial');
      return { partials: response.data.partial_downloads || [] };
    } catch (error: any) {
      return { partials: [], error: error.response?.data?.error || error.message };
    }
  }

  async discardPartialDownload(filename: string): Promise<{ success: boolean; error?: string }> {
    try {
      const response = await this.http.post('/api/models/partial/discard', { filename });
      if (response.data?.error) {
        return { success: false, error: response.data.error };
      }
      return { success: true };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async searchHuggingFace(query: string) {
    try {
      const response = await this.http.get('/api/models/search/huggingface', { params: { q: query } });
      return { models: response.data.models || [] };
    } catch (error: any) {
      return { models: [], error: error.response?.data?.error || error.message };
    }
  }

  async discoverPeers() {
    try {
      const response = await this.http.get('/api/workers/discover');
      return { success: true, count: response.data.count || 0 };
    } catch (error: any) {
      return { success: false, error: error.message };
    }
  }

  async discoverWorkers() {
    return this.discoverPeers();
  }

  async disconnectWorker(workerId: string) {
    try {
      const response = await this.http.post(`/api/workers/${workerId}/disconnect`);
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async sendMessage(
    payload: {
      message: string;
      /** Full transcript (oldest first, including the latest turn) so the
       *  model has memory of the conversation instead of seeing `message`
       *  alone. Optional only for older callers — always pass it in new code. */
      messages?: { role: string; content: string }[];
      model?: string;
      temperature: number;
      top_p: number;
      top_k: number;
      penalty: number;
      max_tokens: number;
      system_prompt: string;
      mcp?: object;
      stream?: boolean;
      signal?: AbortSignal;
    },
    onToken?: (token: string) => void
  ) {
    try {
      if (payload.stream) {
        // Use the baseURL if it's not empty, otherwise default to current origin (Vite proxy)
        const url = this.http.defaults.baseURL
            ? `${this.http.defaults.baseURL}/api/inference/chat`
            : '/api/inference/chat';

        const apiKey = this.getApiKey();
        const response = await fetch(url, {
          method: 'POST',
          headers: {
            'Content-Type': 'application/json',
            ...(apiKey ? { Authorization: `Bearer ${apiKey}` } : {}),
          },
          body: JSON.stringify(payload),
          signal: payload.signal,
        });

        if (!response.ok) {
          const errorData = await response.json().catch(() => ({}));
          throw new Error(errorData.error || `HTTP error! status: ${response.status}`);
        }

        const reader = response.body?.getReader();
        if (!reader) throw new Error('Response body is null');

        const decoder = new TextDecoder();
        let fullText = '';
        let truncated = false;
        // The terminal SSE chunk carries the same per-turn signal the
        // non-streaming JSON body returns (tools_run, recall counts, the
        // action-claim-correction flag, ...). Streaming used to discard all
        // of it and return only `truncated`, leaving the GUI unable to tell
        // a tool-backed answer from a plain one. Captured here so
        // `sendMessage` returns a uniform shape regardless of `stream`.
        let doneMeta: Record<string, unknown> = {};
        // SSE frames can straddle a network read boundary. Splitting each
        // decoded chunk on '\n' without carrying the remainder forward
        // silently dropped any JSON frame that got cut mid-line, losing
        // tokens from the final text. Keep the partial tail for the next read.
        let lineBuffer = '';

        const handleLine = (rawLine: string) => {
          const line = rawLine.trim();
          if (!line.startsWith('data: ')) return;
          try {
            const data = JSON.parse(line.slice(6));
            if (typeof data.token === 'string' && data.token.length > 0) {
              fullText += data.token;
              if (onToken) onToken(data.token);
            }
            // Backend reports truncation the moment llama-server sends
            // finish_reason:"length" — not only on the terminal chunk.
            if (typeof data.truncated === 'boolean' && data.truncated) {
              truncated = true;
            }
            // Terminal chunk: everything except `token`/`done` is per-turn
            // metadata the GUI renders suggestions and badges from.
            if (data.done === true) {
              const meta = { ...data };
              delete meta.done;
              delete meta.token;
              doneMeta = meta;
            }
          } catch {
            // Ignore incomplete JSON
          }
        };

        while (true) {
          const { done, value } = await reader.read();
          if (done) break;

          lineBuffer += decoder.decode(value, { stream: true });
          const lines = lineBuffer.split('\n');
          // Last element is either '' (chunk ended on a newline) or a partial
          // frame to carry into the next read.
          lineBuffer = lines.pop() ?? '';
          for (const line of lines) handleLine(line);
        }
        // Flush any trailing frame that arrived without a final newline.
        if (lineBuffer) handleLine(lineBuffer);

        return { success: true, data: { response: fullText, truncated, ...doneMeta } };
      } else {
        // Non-streaming is also the path tool-calling always takes (see
        // useStreaming above) - give it the longer tool-call budget rather
        // than the default 120s.
        const response = await this.http.post('/api/inference/chat', payload, {
          timeout: this.toolCallTimeout,
        });
        return { success: true, data: response.data };
      }
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  /** Approves or denies a tool call the model requested that needed confirmation
   *  first (see the `pending_tool_call` field `sendMessage` can return) — resumes
   *  the same chat turn on the backend. */
  async confirmToolCall(requestId: string, approve: boolean) {
    try {
      const response = await this.http.post(
        '/api/inference/chat/tool-confirm',
        { request_id: requestId, approve },
        { timeout: this.toolCallTimeout }
      );
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  /** Lists queued approvals for a workspace. The backend returns summaries
   *  only — tool arguments are deliberately absent from the list payload, so a
   *  tray never has access to the arguments of a pending action. */
  async listApprovals(
    options: { workspaceId?: string; all?: boolean } = {}
  ): Promise<{ approvals: PendingApproval[]; workspaceId?: string; error?: string }> {
    try {
      const params = new URLSearchParams();
      if (options.workspaceId) params.set('workspace_id', options.workspaceId);
      if (options.all) params.set('all', '1');
      const qs = params.toString();
      const response = await this.http.get(`/api/inference/approvals${qs ? `?${qs}` : ''}`);
      return {
        approvals: response.data.approvals || [],
        workspaceId: response.data.workspace_id,
      };
    } catch (error: any) {
      return { approvals: [], error: error.response?.data?.error || error.message };
    }
  }

  /** Resolves a queued approval. When approved, the backend executes the action
   *  immediately and returns the tool's result. `editedArgs` turns the decision
   *  into an "edited" approval. */
  async decideApproval(
    id: string,
    approve: boolean,
    options: { approveForSession?: boolean; editedArgs?: unknown; workspaceId?: string } = {}
  ): Promise<{
    success: boolean;
    status?: string;
    result?: string;
    sessionGranted?: boolean;
    error?: string;
  }> {
    try {
      const response = await this.http.post(
        `/api/inference/approvals/${encodeURIComponent(id)}/decide`,
        {
          id,
          approve,
          approve_for_session: options.approveForSession ?? false,
          edited_args: options.editedArgs,
          workspace_id: options.workspaceId,
        },
        { timeout: this.toolCallTimeout }
      );
      return { success: true, ...response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async listMcpServers(): Promise<{ servers: McpServer[]; error?: string }> {
    try {
      const response = await this.http.get('/api/mcp/servers');
      return { servers: response.data.servers || [], error: response.data.error };
    } catch (error: any) {
      return { servers: [], error: error.response?.data?.error || error.message };
    }
  }

  async toggleMcpServer(
    name: string,
    enabled: boolean
  ): Promise<{ success: boolean; servers?: McpServer[]; error?: string }> {
    try {
      const response = await this.http.post(
        `/api/mcp/servers/${encodeURIComponent(name)}/toggle`,
        { enabled }
      );
      return {
        success: response.data.success !== false,
        servers: response.data.servers,
        error: response.data.error,
      };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async createMcpServer(
    config: McpServerInput
  ): Promise<{ success: boolean; servers?: McpServer[]; error?: string }> {
    try {
      const response = await this.http.post('/api/mcp/servers', config);
      return {
        success: response.data.success !== false,
        servers: response.data.servers,
        error: response.data.error,
      };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async updateMcpServer(
    name: string,
    config: McpServerInput
  ): Promise<{ success: boolean; servers?: McpServer[]; error?: string }> {
    try {
      const response = await this.http.post(
        `/api/mcp/servers/${encodeURIComponent(name)}/update`,
        config
      );
      return {
        success: response.data.success !== false,
        servers: response.data.servers,
        error: response.data.error,
      };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async deleteMcpServer(name: string): Promise<{ success: boolean; servers?: McpServer[]; error?: string }> {
    try {
      const response = await this.http.delete(`/api/mcp/servers/${encodeURIComponent(name)}`);
      return {
        success: response.data.success !== false,
        servers: response.data.servers,
        error: response.data.error,
      };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async getMetrics(): Promise<{ metrics: Metric; error?: string }> {
    try {
      // Short timeout — metrics must never block the UI like long chat calls.
      const response = await this.http.get('/api/metrics', { timeout: 4000 });
      const raw = response.data?.metrics ?? {};
      const metrics: Metric = {
        throughput: Number(raw.throughput) || 0,
        cpu: Number(raw.cpu) || 0,
        memory: Number(raw.memory) || 0,
        gpu: Number(raw.gpu) || 0,
        latency_p50: Number(raw.latency_p50) || 0,
        latency_p95: Number(raw.latency_p95) || 0,
        active_nodes: Number(raw.active_nodes) || 0,
        total_vram_gb: Number(raw.total_vram_gb) || 0,
        total_memory_gb: Number(raw.total_memory_gb) || 0,
        used_memory_gb: Number(raw.used_memory_gb) || 0,
        gpu_available: Boolean(raw.gpu_available),
        real_inference: Boolean(raw.real_inference),
        samples: Number(raw.samples) || 0,
        last_latency_ms: Number(raw.last_latency_ms) || 0,
        last_tokens: Number(raw.last_tokens) || 0,
        uptime_s: Number(raw.uptime_s) || 0,
        inference_backend: raw.inference_backend ? String(raw.inference_backend) : undefined,
        ttft_p50_ms: Number(raw.ttft_p50_ms) || 0,
        ttft_p95_ms: Number(raw.ttft_p95_ms) || 0,
        last_ttft_ms: Number(raw.last_ttft_ms) || 0,
        ttft_samples: Number(raw.ttft_samples) || 0,
      };
      return { metrics };
    } catch (error: any) {
      return { metrics: {} as Metric, error: error.message };
    }
  }

  async getMetricsHistory(): Promise<{ history: MetricsHistoryPoint[]; error?: string }> {
    try {
      const response = await this.http.get('/api/metrics/history', { timeout: 4000 });
      const history = Array.isArray(response.data?.history)
        ? response.data.history.map((point: any): MetricsHistoryPoint => ({
            t: Number(point.timestamp_ms) || Date.now(),
            throughput: Number(point.throughput) || 0,
            cpu: Number(point.cpu) || 0,
            memory: Number(point.memory) || 0,
            gpu: Number(point.gpu) || 0,
            latency_p50: Number(point.latency_p50) || 0,
            latency_p95: Number(point.latency_p95) || 0,
            active_nodes: Number(point.active_nodes) || 0,
            inference_backend: point.inference_backend ? String(point.inference_backend) : undefined,
          }))
        : [];
      return { history };
    } catch (error: any) {
      return { history: [], error: error.message };
    }
  }

  async getSessions(): Promise<{ sessions: Session[]; error?: string }> {
    try {
      const response = await this.http.get('/api/sessions', { timeout: 4000 });
      return { sessions: response.data.sessions || [] };
    } catch (error: any) {
      return { sessions: [], error: error.message };
    }
  }

  async cancelSession(sessionId: string) {
    try {
      const response = await this.http.post(`/api/sessions/${sessionId}/cancel`);
      if (response.data?.status === 'error') {
        return { success: false, error: response.data.error || 'Failed to cancel session' };
      }
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async saveSession(sessionData: { id: string; name: string; messages: any[]; model: string }): Promise<{ success: boolean; session_id?: string; error?: string }> {
    try {
      const response = await this.http.post('/api/sessions/save', sessionData);
      return { success: true, session_id: response.data.session_id };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async loadSession(sessionId: string): Promise<{ success: boolean; session?: any; error?: string }> {
    try {
      const response = await this.http.get(`/api/sessions/${sessionId}`);
      if (response.data?.status === 'error' || !response.data?.session) {
        return { success: false, error: response.data?.error || 'Session not found' };
      }
      return { success: true, session: response.data.session };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async getRuntimes(): Promise<{ available_runtimes: any[]; error?: string }> {
    try {
      const response = await this.http.get('/api/runtime/detect');
      return { available_runtimes: response.data.available_runtimes || [] };
    } catch (error: any) {
      return { available_runtimes: [], error: error.message };
    }
  }

  async getModelsByRuntime(runtime: string): Promise<{ models: any[]; best_model?: any; error?: string }> {
    try {
      const response = await this.http.get('/api/runtime/models', { params: { runtime } });
      return { models: response.data.models || [], best_model: response.data.best_model };
    } catch (error: any) {
      return { models: [], error: error.message };
    }
  }

  async getModelRecommendations(runtime: string, memoryGb?: number): Promise<{ recommended_models: any[]; detected_runtime: string; available_memory_gb: number; error?: string }> {
    try {
      const params: Record<string, string> = { runtime };
      if (memoryGb) params.memory_gb = memoryGb.toString();
      const response = await this.http.get('/api/runtime/recommend', { params });
      return {
        recommended_models: response.data.recommended_models || [],
        detected_runtime: response.data.detected_runtime || runtime,
        available_memory_gb: response.data.available_memory_gb || 0,
      };
    } catch (error: any) {
      return { recommended_models: [], detected_runtime: runtime, available_memory_gb: 0, error: error.message };
    }
}

  async listSessions(): Promise<{ sessions: Session[]; error?: string }> {
    return this.getSessions();
  }

  async deleteSession(sessionId: string): Promise<{ success: boolean; error?: string }> {
    try {
      const response = await this.http.delete(`/api/sessions/${encodeURIComponent(sessionId)}`);
      if (response.data?.status === 'error' || response.data?.deleted === false) {
        return { success: false, error: response.data.error || 'Failed to delete session' };
      }
      return { success: true };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async getSettings(): Promise<{ settings: Settings; error?: string }> {
    try {
      const response = await this.http.get('/api/settings');
      return { settings: response.data };
    } catch (error: any) {
      return { settings: {} as Settings, error: error.message };
    }
  }

  async updateSettings(settings: Partial<Settings>): Promise<{ success: boolean; settings?: Settings; error?: string }> {
    try {
      const response = await this.http.post('/api/settings', settings);
      return { success: true, settings: response.data.settings };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async resetSettings(): Promise<{ success: boolean; settings?: Settings; error?: string }> {
    try {
      const response = await this.http.post('/api/settings/reset');
      return { success: true, settings: response.data.settings };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async getWorkers(): Promise<{ workers: Worker[]; error?: string }> {
    try {
      const response = await this.http.get('/api/workers', { timeout: 4000 });
      return { workers: response.data.workers || [] };
    } catch (error: any) {
      return { workers: [], error: error.message };
    }
  }

  async getClusterTopology(): Promise<{ topology?: ClusterTopology; error?: string }> {
    try {
      const response = await this.http.get('/api/cluster/topology');
      return { topology: response.data };
    } catch (error: any) {
      return { error: error.response?.data?.error || error.message };
    }
  }

  async addWorker(host: string, port: number): Promise<{ success: boolean; error?: string; data?: any }> {
    try {
      const response = await this.http.post('/api/workers/add', { host, port });
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async selectRuntime(runtime: string): Promise<{ success: boolean; error?: string; data?: any }> {
    try {
      const response = await this.http.post('/api/runtime/select', { runtime });
      return { success: true, data: response.data };
    } catch (error: any) {
      if (this.isNotFound(error)) {
        // Compatibility fallback: newer backend switching API.
        try {
          const normalized = runtime.trim().toLowerCase();
          const backend =
            normalized === 'directml'
              ? 'cpu'
              : normalized;
          const response = await this.http.post('/api/backends/switch', { backend });
          return { success: response.data?.status === 'success', data: response.data };
        } catch (fallbackError: any) {
          return {
            success: false,
            error: fallbackError.response?.data?.error || fallbackError.message || error.message,
          };
        }
      }
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async getBackends(): Promise<{ available: any[]; current: string; error?: string }> {
    try {
      const response = await this.http.get('/api/backends');
      return {
        available: response.data.available || [],
        current: response.data.current || 'cpu',
      };
    } catch (error: any) {
      return { available: [], current: 'cpu', error: error.response?.data?.error || error.message };
    }
  }

  async getInferenceEngines(): Promise<{ engines: InferenceEngineDescriptor[]; current: string; error?: string }> {
    try {
      const response = await this.http.get('/api/inference/engines');
      return {
        engines: response.data.engines || [],
        current: response.data.current || '',
      };
    } catch (error: any) {
      // Previously fabricated a full "Ollama, active" result here with no
      // `error` field set on a 404 specifically — indistinguishable from a
      // real successful response to any caller that only checks
      // `result.error`, so a stale build or misconfigured proxy in front of
      // this route looked exactly like the user had genuinely selected
      // Ollama (which doesn't support tool calls in this app), silently
      // disabling tool calling with no indication anything was wrong.
      return {
        engines: [],
        current: '',
        error: error.response?.data?.error || error.message,
      };
    }
  }

  async switchBackend(backend: string): Promise<{ success: boolean; restart_required?: boolean; error?: string; data?: any }> {
    try {
      const response = await this.http.post('/api/backends/switch', { backend });
      return {
        success: true,
        restart_required: !!response.data?.restart_required,
        data: response.data,
      };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.message || error.response?.data?.error || error.message };
    }
  }

  async getBackendStatus(name: string): Promise<{ status?: any; error?: string }> {
    try {
      const response = await this.http.get(`/api/backends/${encodeURIComponent(name)}/status`);
      return { status: response.data };
    } catch (error: any) {
      return { error: error.response?.data?.error || error.response?.data?.message || error.message };
    }
  }

  async getPQCState(): Promise<{ enabled: boolean; error?: string }> {
    try {
      const response = await this.http.get('/api/security/pqc/state');
      return { enabled: !!response.data?.enabled };
    } catch (error: any) {
      return { enabled: false, error: error.response?.data?.error || error.message };
    }
  }

  async enablePQC(): Promise<{ success: boolean; data?: any; error?: string }> {
    try {
      const response = await this.http.post('/api/security/pqc/enable');
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async getAuditLog(): Promise<{ entries: any[]; error?: string }> {
    try {
      const response = await this.http.get('/api/security/audit-log');
      return { entries: response.data?.entries || [] };
    } catch (error: any) {
      return { entries: [], error: error.response?.data?.error || error.message };
    }
  }

  async refreshJWT(): Promise<{ success: boolean; data?: any; error?: string }> {
    try {
      const response = await this.http.post('/api/security/jwt/refresh');
      return { success: true, data: response.data };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  // Workspace file API (Editor tab) — distinct from the MCP file_operations
  // tool (sandboxed to ./mcp_workspace, only invoked mid tool-call); these
  // hit the new /api/workspace/* routes directly so the GUI can browse/open/
  // save real project files.
  async getWorkspaceTree(path = ''): Promise<{ path: string; entries: WorkspaceEntry[]; error?: string }> {
    try {
      const response = await this.http.get('/api/workspace/tree', { params: { path } });
      if (response.data?.error) {
        return { path, entries: [], error: response.data.error };
      }
      return { path: response.data.path ?? path, entries: response.data.entries || [] };
    } catch (error: any) {
      return { path, entries: [], error: error.response?.data?.error || error.message };
    }
  }

  async getWorkspaceFile(path: string): Promise<{ path: string; content: string; error?: string }> {
    try {
      const response = await this.http.get('/api/workspace/file', { params: { path } });
      if (response.data?.error) {
        return { path, content: '', error: response.data.error };
      }
      return { path: response.data.path ?? path, content: response.data.content ?? '' };
    } catch (error: any) {
      return { path, content: '', error: error.response?.data?.error || error.message };
    }
  }

  async writeWorkspaceFile(path: string, content: string): Promise<{ success: boolean; error?: string }> {
    try {
      const response = await this.http.put('/api/workspace/file', { path, content });
      if (response.data?.error) {
        return { success: false, error: response.data.error };
      }
      return { success: true };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  /** Feeds the workspace into the `rag` MCP server's retrieval index so chat
   *  has repo context without the user calling index_document by hand.
   *  `status: "skipped"` (not an error) is the expected result whenever the
   *  `rag` server isn't configured/connected — most installs won't have it. */
  async indexWorkspace(): Promise<{ status: string; indexed?: number; failed?: number; scanned?: number; capped?: boolean; reason?: string; error?: string }> {
    try {
      const response = await this.http.post('/api/workspace/index');
      return response.data;
    } catch (error: any) {
      return { status: 'error', error: error.response?.data?.error || error.message };
    }
  }

  // Ollama-specific API methods
  async getOllamaHealth(): Promise<{ reachable: boolean; model_count: number; error?: string }> {
    try {
      const response = await this.http.get('/api/ollama/health');
      return { 
        reachable: response.data.reachable, 
        model_count: response.data.model_count 
      };
    } catch (error: any) {
      return { reachable: false, model_count: 0, error: error.message };
    }
  }

  async getVllmHealth(): Promise<{ reachable: boolean; model_count: number; error?: string }> {
    try {
      const response = await this.http.get('/api/vllm/health');
      return {
        reachable: response.data.reachable,
        model_count: response.data.model_count,
      };
    } catch (error: any) {
      return { reachable: false, model_count: 0, error: error.message };
    }
  }

  async getVllmModels(): Promise<{ models: any[]; error?: string }> {
    try {
      const response = await this.http.get('/api/vllm/models');
      return { models: response.data.models || [] };
    } catch (error: any) {
      if (this.isNotFound(error)) {
        try {
          const fallback = await this.getModels();
          const models = (fallback.models || []).map((m: any) => ({
            name: m.name,
            status: m.status || 'Ready',
            source: 'local',
          }));
          return { models };
        } catch (fallbackError: any) {
          return { models: [], error: fallbackError.message || error.message };
        }
      }
      return { models: [], error: error.message };
    }
  }

  async getOllamaModels(): Promise<{ models: any[]; error?: string }> {
    try {
      const response = await this.http.get('/api/ollama/models');
      return { models: response.data.models || [] };
    } catch (error: any) {
      if (this.isNotFound(error)) {
        try {
          const fallback = await this.getModels();
          const models = (fallback.models || []).map((m: any) => ({
            name: m.name,
            size: Math.max(0, Number(m.size_gb || 0)) * 1024 * 1024 * 1024,
            details: {
              family: m.model_type || 'LLM',
              quantization_level: m.quantization || 'unknown',
            },
          }));
          return { models };
        } catch (fallbackError: any) {
          return { models: [], error: fallbackError.message || error.message };
        }
      }
      return { models: [], error: error.message };
    }
  }

  async pullOllamaModel(modelName: string): Promise<{ success: boolean; error?: string }> {
    try {
      const response = await this.http.post('/api/ollama/pull', { model: modelName });
      if (response.data?.error) {
        return { success: false, error: response.data.error };
      }
      return { success: true };
    } catch (error: any) {
      if (this.isNotFound(error)) {
        try {
          const fallback = await this.downloadModel(modelName);
          return { success: !!fallback.success, error: fallback.error };
        } catch (fallbackError: any) {
          return { success: false, error: fallbackError.message || error.message };
        }
      }
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async pullOllamaModelStream(modelName: string, onProgress: (progress: any) => void): Promise<{ success: boolean; error?: string }> {
    try {
      const apiKey = this.getApiKey();
      const response = await fetch(`${this.http.defaults.baseURL}/api/ollama/pull/stream`, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          ...(apiKey ? { Authorization: `Bearer ${apiKey}` } : {}),
        },
        body: JSON.stringify({ model: modelName }),
      });

      if (!response.ok) {
        throw new Error(`HTTP ${response.status}`);
      }

      const reader = response.body?.getReader();
      if (!reader) throw new Error('No response body');

      const decoder = new TextDecoder();
      let buffer = '';

      while (true) {
        const { done, value } = await reader.read();
        if (done) break;

        buffer += decoder.decode(value, { stream: true });
        const lines = buffer.split('\n');
        buffer = lines.pop() || '';

        for (const line of lines) {
          if (line.startsWith('data: ')) {
            try {
              const data = JSON.parse(line.slice(6));
              onProgress(data);
            } catch {
              // Ignore parse errors
            }
          }
        }
      }
      return { success: true };
    } catch (error: any) {
      const is404 = error?.message?.includes('HTTP 404') || this.isNotFound(error);
      if (is404) {
        onProgress({ completed: 0, total: 1, status: 'starting' });
        const fallback = await this.pullOllamaModel(modelName);
        onProgress({ completed: fallback.success ? 1 : 0, total: 1, status: fallback.success ? 'success' : 'failed' });
        return fallback;
      }
      return { success: false, error: error.message };
    }
  }

  async showOllamaModel(modelName: string): Promise<{ info?: any; modelfile?: string; error?: string }> {
    try {
      const response = await this.http.post('/api/ollama/show', { model: modelName });
      return {
        info: response.data,
        modelfile: response.data?.modelfile || response.data?.template || '',
      };
    } catch (error: any) {
      if (this.isNotFound(error)) {
        const fallback = await this.getModels();
        const model = (fallback.models || []).find((m: any) => m.name === modelName);
        if (model) {
          const localPath = (model as any).local_path as string | undefined;
          const generated = [
            `FROM ${model.name}`,
            model.quantization ? `# quantization: ${model.quantization}` : '',
            localPath ? `# local_path: ${localPath}` : '',
          ]
            .filter(Boolean)
            .join('\n');
          return { info: model, modelfile: generated };
        }
      }
      return { info: null, modelfile: '', error: error.response?.data?.error || error.message };
    }
  }

  async createOllamaModel(name: string, modelfile: string): Promise<{ success: boolean; error?: string }> {
    try {
      await this.http.post('/api/ollama/create', { name, modelfile });
      return { success: true };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async copyOllamaModel(source: string, destination: string): Promise<{ success: boolean; error?: string }> {
    try {
      await this.http.post('/api/ollama/copy', { source, destination });
      return { success: true };
    } catch (error: any) {
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async deleteOllamaModel(name: string): Promise<{ success: boolean; error?: string }> {
    try {
      await this.http.post('/api/ollama/delete', { name });
      return { success: true };
    } catch (error: any) {
      if (this.isNotFound(error)) {
        try {
          const fallback = await this.deleteModel(name);
          return { success: !!fallback.success, error: fallback.error };
        } catch (fallbackError: any) {
          return { success: false, error: fallbackError.message || error.message };
        }
      }
      return { success: false, error: error.response?.data?.error || error.message };
    }
  }

  async getOllamaRunningModels(): Promise<{ models: any[]; error?: string }> {
    try {
      const response = await this.http.get('/api/ollama/ps');
      return { models: response.data.models || [] };
    } catch (error: any) {
      if (this.isNotFound(error)) {
        const fallback = await this.getModels();
        const loaded = (fallback.models || []).filter((m: any) => String(m.status).toLowerCase() === 'loaded');
        return { models: loaded, error: fallback.error };
      }
      return { models: [], error: error.message };
    }
  }

  async getOllamaEmbeddings(model: string, prompt: string): Promise<{ embedding: number[]; error?: string }> {
    try {
      const response = await this.http.post('/api/ollama/embeddings', { model, prompt });
      return { embedding: response.data.embedding || [] };
    } catch (error: any) {
      return { embedding: [], error: error.response?.data?.error || error.message };
    }
  }

  async getOllamaVersion(): Promise<{ version: string; error?: string }> {
    try {
      const response = await this.http.get('/api/ollama/version');
      return { version: response.data.version };
    } catch (error: any) {
      return { version: 'unknown', error: error.message };
    }
  }

  async chatOllama(model: string, messages: any[], options: any = {}): Promise<{ response: any; error?: string }> {
    try {
      const response = await this.http.post('/api/ollama/chat', { 
        model, 
        messages, 
        stream: options.stream || false,
        temperature: options.temperature,
        top_p: options.top_p,
        top_k: options.top_k,
        repeat_penalty: options.repeat_penalty,
        max_tokens: options.max_tokens,
      });
      return { response: response.data };
    } catch (error: any) {
      return { response: null, error: error.response?.data?.error || error.message };
    }
  }


  // Projects & Task Agents (v2.3)
  async listProjects(): Promise<Project[]> {
    const res = await this.http.get('/api/projects');
    return res.data;
  }

  async createProject(data: { name: string; kind?: 'code' | 'work'; root_path: string; allowed_tools?: string[]; default_model?: string }): Promise<Project> {
    const res = await this.http.post('/api/projects', data);
    return res.data;
  }

  async getProject(id: string): Promise<Project> {
    const res = await this.http.get(`/api/projects/${id}`);
    return res.data;
  }

  async updateProject(id: string, data: { name?: string; default_model?: string; allowed_tools?: string[] }): Promise<Project> {
    const res = await this.http.patch(`/api/projects/${id}`, data);
    return res.data;
  }

  async listProjectTasks(projectId: string): Promise<Task[]> {
    const res = await this.http.get(`/api/projects/${projectId}/tasks`);
    return res.data;
  }

  async createTask(projectId: string, data: { goal: string; acceptance_criteria?: string; budget?: Partial<TaskBudget>; model?: string; parent_id?: string }): Promise<Task> {
    const res = await this.http.post(`/api/projects/${projectId}/tasks`, data);
    return res.data;
  }

    async listTaskChildren(id: string): Promise<Task[]> {
    const res = await this.http.get(`/api/tasks/${id}/children`);
    return res.data;
  }

  async getTask(id: string): Promise<Task> {
    const res = await this.http.get(`/api/tasks/${id}`);
    return res.data;
  }

  async spawnTask(id: string, data?: { role?: string; model?: string; brief?: string }): Promise<AgentRun> {
    const res = await this.http.post(`/api/tasks/${id}/spawn`, data || {});
    return res.data;
  }

  async cancelTask(id: string): Promise<Task> {
    const res = await this.http.post(`/api/tasks/${id}/cancel`);
    return res.data;
  }

  async getTaskReview(taskId: string): Promise<ReviewPacket> {
    const res = await this.http.get(`/api/tasks/${taskId}/review`);
    return res.data;
  }

  async decideReview(reviewId: string, data: { decision: 'accept' | 'request_changes' | 'reject'; note?: string }): Promise<{ status: string; task_id: string }> {
    const res = await this.http.post(`/api/reviews/${reviewId}/decide`, data);
    return res.data;
  }

  async startChatAgent(payload: { prompt: string; root_path?: string; model?: string; project_id?: string }): Promise<{ project: Project; task: Task; run: AgentRun }> {
    try {
      const res = await this.http.post("/api/chat/agent", payload);
      return res.data;
    } catch (error: any) {
      const is404 = error?.response?.status === 404 || this.isNotFound(error);
      if (is404) {
        let project: Project;
        if (payload.project_id) {
          project = await this.getProject(payload.project_id);
        } else {
          const root = payload.root_path || ".";
          const projects = await this.listProjects();
          const existing = projects.find((p) => p.root_path === root);
          if (existing) {
            project = existing;
          } else {
            project = await this.createProject({
              name: "Studio Chat Project",
              kind: "code",
              root_path: root,
              default_model: payload.model,
            });
          }
        }

        const task = await this.createTask(project.id, {
          goal: payload.prompt,
          model: payload.model,
        });

        const run = await this.spawnTask(task.id, {
          role: "implementer",
          model: payload.model,
          brief: payload.prompt,
        });

        return { project, task, run };
      }
      throw error;
    }
  }

}
