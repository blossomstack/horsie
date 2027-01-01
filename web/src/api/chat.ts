import type { HorsieApiClient } from "./client";
import type {
  AgentTarget,
  ContentBlock,
  InterruptSessionResponse,
  OkResponse,
  PermissionMode,
  Session,
  SessionViewResponse,
  ThinkingLevel,
} from "./types";

// ---- Chat-specific API types (camelCase mirroring api/*.fl) ----

export interface SendMessageRequest {
  text: string;
  thinkingLevel?: ThinkingLevel;
  content?: ContentBlock[];
  messageId?: string;
}

export interface SendMessageResponse {
  sessionId: string;
  messageId: string;
  queued: boolean;
  delivery?: string;
}

export interface UploadAttachmentResponse {
  id: string;
  filename: string;
  mediaType: string;
  sizeBytes: number;
  sourcePath?: string;
  textContent?: string;
  dataBase64?: string;
  isImage: boolean;
}

export interface ForkSessionRequest {
  messageId: string;
  title?: string;
}

export interface CompactSessionRequest {
  keepRecent: number;
}

export interface CompactSessionResponse {
  compactedCount: number;
  session: Session;
}

export type ApprovalDecision =
  | { type: "AllowOnce" }
  | { type: "AllowForSession" }
  | { type: "Deny"; value: string };

export interface SubmitApprovalDecisionRequest {
  decision: ApprovalDecision;
}

export interface SubmitQuestionAnswerRequest {
  selectedOptions: string[];
  freeformText?: string;
  declined: boolean;
}

export interface BrokerSubmitResponse {
  delivered: boolean;
}

export interface SubagentStartedPayload {
  sessionId: string;
  spaceId?: string;
  subagentId: string;
  toolCallId: string;
  task: string;
  used: number;
  limit: number;
}

export interface SubagentFinishedPayload {
  sessionId: string;
  spaceId?: string;
  subagentId: string;
  toolCallId: string;
  title: string;
  summary: string;
  steps: number;
  used: number;
  limit: number;
  isAsync: boolean;
}

export interface RuntimeProbeInfo {
  runtimeId: string;
  available: boolean;
  resolvedBinaryPath?: string;
  version?: string;
  discoveredModels: string[];
  defaultModel?: string;
  error?: string;
}

export interface ProbeExternalAgentsResponse {
  runtimes: RuntimeProbeInfo[];
}

export interface UpdateBotTargetRequest {
  target?: AgentTarget;
  clearTarget?: boolean;
  thinkingLevel?: ThinkingLevel;
}

// ---- Chat API helpers ----

export function fetchSessionView(
  client: HorsieApiClient,
  sessionId: string,
  options?: {
    limit?: number;
    beforeId?: string;
    textOnly?: boolean;
    signal?: AbortSignal;
  },
): Promise<SessionViewResponse> {
  const params = new URLSearchParams();
  if (options?.limit != null) params.set("limit", String(options.limit));
  if (options?.beforeId) params.set("before_id", options.beforeId);
  if (options?.textOnly) params.set("text_only", "true");
  const qs = params.toString();
  return client.request<SessionViewResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/view${qs ? `?${qs}` : ""}`,
    { signal: options?.signal },
  );
}

export function fetchSubagentView(
  client: HorsieApiClient,
  toolCallId: string,
  options?: {
    limit?: number;
    beforeId?: string;
    signal?: AbortSignal;
  },
): Promise<SessionViewResponse> {
  const params = new URLSearchParams();
  if (options?.limit != null) params.set("limit", String(options.limit));
  if (options?.beforeId) params.set("before_id", options.beforeId);
  const qs = params.toString();
  return client.request<SessionViewResponse>(
    `/api/v1/subagents/${encodeURIComponent(toolCallId)}/view${qs ? `?${qs}` : ""}`,
    { signal: options?.signal },
  );
}

export function sendSessionMessage(
  client: HorsieApiClient,
  sessionId: string,
  req: SendMessageRequest,
  signal?: AbortSignal,
): Promise<SendMessageResponse> {
  return client.request<SendMessageResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/messages`,
    {
      method: "POST",
      body: JSON.stringify(req),
      signal,
    },
  );
}

export function interruptSession(
  client: HorsieApiClient,
  sessionId: string,
): Promise<InterruptSessionResponse> {
  return client.request<InterruptSessionResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/interrupt`,
    { method: "POST" },
  );
}

export function removePendingMessage(
  client: HorsieApiClient,
  sessionId: string,
  messageId: string,
): Promise<OkResponse> {
  return client.request<OkResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/pending/${encodeURIComponent(messageId)}`,
    { method: "DELETE" },
  );
}

export function sanitizeHeaderFilename(filename: string): string {
  // Fetch Headers require ISO-8859-1 (ByteString); restrict to printable ASCII
  // so Unicode filenames (e.g. macOS screenshots, CJK, emoji) never throw TypeError.
  const sanitized = filename.replace(/[^\x20-\x7E]/g, "_").trim();
  return sanitized || "attachment";
}

export function uploadSessionAttachment(
  client: HorsieApiClient,
  sessionId: string,
  file: Blob,
  filename: string,
  signal?: AbortSignal,
): Promise<UploadAttachmentResponse> {
  const contentType = file.type || "application/octet-stream";
  return client.request<UploadAttachmentResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/attachments`,
    {
      method: "POST",
      headers: {
        "Content-Type": contentType,
        "X-Filename": sanitizeHeaderFilename(filename),
      },
      body: file,
      signal,
    },
  );
}

export function forkSession(
  client: HorsieApiClient,
  sessionId: string,
  req: ForkSessionRequest,
): Promise<Session> {
  return client.request<Session>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/fork`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}

export function compactSession(
  client: HorsieApiClient,
  sessionId: string,
  keepRecent = 12,
): Promise<CompactSessionResponse> {
  return client.request<CompactSessionResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/compact`,
    {
      method: "POST",
      body: JSON.stringify({ keepRecent } satisfies CompactSessionRequest),
    },
  );
}

export function submitQuestionAnswer(
  client: HorsieApiClient,
  requestId: string,
  req: SubmitQuestionAnswerRequest,
): Promise<BrokerSubmitResponse> {
  return client.request<BrokerSubmitResponse>(
    `/api/v1/questions/${encodeURIComponent(requestId)}/answer`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}

export function submitApprovalDecision(
  client: HorsieApiClient,
  requestId: string,
  decision: ApprovalDecision,
): Promise<BrokerSubmitResponse> {
  return client.request<BrokerSubmitResponse>(
    `/api/v1/approvals/${encodeURIComponent(requestId)}/decision`,
    {
      method: "POST",
      body: JSON.stringify({ decision } satisfies SubmitApprovalDecisionRequest),
    },
  );
}

export function updatePermissionMode(
  client: HorsieApiClient,
  permissionMode: PermissionMode,
): Promise<unknown> {
  return client.request<unknown>("/api/v1/settings", {
    method: "PATCH",
    body: JSON.stringify({ permissionMode }),
  });
}

export function probeExternalAgents(
  client: HorsieApiClient,
): Promise<ProbeExternalAgentsResponse> {
  return client.request<ProbeExternalAgentsResponse>("/api/v1/external-agents/probe");
}

export function updateBotTarget(
  client: HorsieApiClient,
  botId: string,
  req: UpdateBotTargetRequest,
): Promise<unknown> {
  return client.request<unknown>(`/api/v1/bots/${encodeURIComponent(botId)}`, {
    method: "PATCH",
    body: JSON.stringify(req),
  });
}
