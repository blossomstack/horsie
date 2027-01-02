import type { HorsieApiClient } from "./client";
import type { OkResponse } from "./types";

// MCP credential store (#HorsieDev/262). Values are write-only: no endpoint returns them.

export type McpSecretState = "not_set" | "ok" | "error" | "unknown";
export type McpSecretSourceKind = "none" | "value" | "command";
export type McpSecretValueStore = "keyring" | "db";

export interface McpSecretReference {
  scopeId: string;
  serverName: string;
  /** Server URL for HTTP servers (used to suggest an origin). */
  url?: string;
}

export interface McpSecret {
  spaceId: string;
  name: string;
  description: string;
  /** Canonical bound origin (`https://host:443`); absent until bound. */
  origin?: string;
  allowPlainHttp: boolean;
  allowStdioEnv: boolean;
  sourceKind: McpSecretSourceKind;
  valueStore?: McpSecretValueStore;
  commandArgv?: string[];
  commandEnvKeys?: string[];
  /** Command env key → referenced secret name (names only, never values). */
  commandEnvRefs?: Record<string, string>;
  /** When the current value or command was set. */
  sourceSetAt?: string;
  commandTimeoutSecs?: number;
  commandTtlSecs?: number;
  state: McpSecretState;
  errorCode?: string;
  lastResolvedAt?: string;
  referencedBy: McpSecretReference[];
  createdAt: string;
  updatedAt: string;
  updatedBy: string;
}

export interface McpSecretListResponse {
  secrets: McpSecret[];
  /** Where new values are stored. */
  valueStore: McpSecretValueStore;
}

export interface UpsertMcpSecretRequest {
  description?: string;
  /** Empty string unbinds. */
  origin?: string;
  allowPlainHttp?: boolean;
  allowStdioEnv?: boolean;
}

export interface SetMcpSecretCommandRequest {
  argv: string[];
  /** Values must be `{{secret:<name>}}` references to value secrets in the same space. */
  env: Record<string, string>;
  timeoutSecs?: number;
  ttlSecs?: number;
}

export interface TestMcpSecretResponse {
  ok: boolean;
  errorCode?: string;
}

export interface McpSecretAuditEntry {
  id: number;
  ts: string;
  spaceId: string;
  name: string;
  action: string;
  actorKind: string;
  actorId: string;
  changedFields: string[];
  sourceKind?: string;
}

export interface McpSecretAuditResponse {
  entries: McpSecretAuditEntry[];
}

function secretPath(spaceId: string, name: string, suffix = ""): string {
  return `/api/v1/mcp-secrets/${encodeURIComponent(spaceId)}/${encodeURIComponent(name)}${suffix}`;
}

export function listMcpSecrets(
  api: HorsieApiClient,
  spaceId?: string,
): Promise<McpSecretListResponse> {
  const qs = spaceId ? `?space_id=${encodeURIComponent(spaceId)}` : "";
  return api.request<McpSecretListResponse>(`/api/v1/mcp-secrets${qs}`);
}

export function upsertMcpSecret(
  api: HorsieApiClient,
  spaceId: string,
  name: string,
  req: UpsertMcpSecretRequest,
): Promise<McpSecret> {
  return api.request<McpSecret>(secretPath(spaceId, name), {
    method: "PUT",
    body: JSON.stringify(req),
  });
}

export function setMcpSecretValue(
  api: HorsieApiClient,
  spaceId: string,
  name: string,
  value: string,
): Promise<McpSecret> {
  return api.request<McpSecret>(secretPath(spaceId, name, "/value"), {
    method: "PUT",
    body: JSON.stringify({ value }),
  });
}

export function setMcpSecretCommand(
  api: HorsieApiClient,
  spaceId: string,
  name: string,
  req: SetMcpSecretCommandRequest,
): Promise<McpSecret> {
  return api.request<McpSecret>(secretPath(spaceId, name, "/command"), {
    method: "PUT",
    body: JSON.stringify(req),
  });
}

export function testMcpSecret(
  api: HorsieApiClient,
  spaceId: string,
  name: string,
): Promise<TestMcpSecretResponse> {
  return api.request<TestMcpSecretResponse>(secretPath(spaceId, name, "/test"), {
    method: "POST",
  });
}

export function clearMcpSecret(
  api: HorsieApiClient,
  spaceId: string,
  name: string,
): Promise<McpSecret> {
  return api.request<McpSecret>(secretPath(spaceId, name, "/source"), { method: "DELETE" });
}

export function deleteMcpSecret(
  api: HorsieApiClient,
  spaceId: string,
  name: string,
): Promise<OkResponse> {
  return api.request<OkResponse>(secretPath(spaceId, name), { method: "DELETE" });
}

export function listMcpSecretAudit(
  api: HorsieApiClient,
  params: { spaceId?: string; name?: string; limit?: number } = {},
): Promise<McpSecretAuditResponse> {
  const qs = new URLSearchParams();
  if (params.spaceId) qs.set("space_id", params.spaceId);
  if (params.name) qs.set("name", params.name);
  if (params.limit !== undefined) qs.set("limit", String(params.limit));
  const query = qs.toString();
  return api.request<McpSecretAuditResponse>(
    `/api/v1/mcp-secrets/audit${query ? `?${query}` : ""}`,
  );
}

// ---- Presentation helpers (shared by the Secrets tab and MCP server lists) ----

const SECRET_CODE_HINTS: Record<string, string> = {
  not_set: "is not set",
  host_unset: "has no bound origin yet; confirm it in Settings",
  host_mismatch: "is bound to a different origin than this server",
  plain_http_not_allowed: "can't be sent over plain HTTP to this host",
  stdio_not_allowed: "is not allowed in stdio server env",
  secret_handle_unsupported_field: "handles only work in HTTP headers and stdio env",
  unsupported_runtime: "handles are unsupported in this runtime",
  keyring_unavailable: "the OS keyring is unavailable",
  store_error: "could not be read from the secret store",
  command_not_found: "command not found",
  command_spawn_failed: "command could not be started",
  command_timeout: "command timed out",
  command_killed: "command was killed by a signal",
  command_output_empty: "command printed nothing",
  command_output_too_short: "command output is shorter than 8 characters",
  command_output_too_large: "command output is too large",
  command_output_invalid_utf8: "command output is not valid UTF-8",
  command_env_ref_invalid: "command env references a secret that is missing, unset, or not a value",
  value_invalid_header: "value is not a valid HTTP header value",
};

/** Short human hint for a secret error code (mirrors `SecretErrorCode::describe`). */
export function secretCodeHint(code: string): string {
  const known = SECRET_CODE_HINTS[code];
  if (known) return known;
  const exit = code.match(/^command_exit_(-?\d+)$/);
  if (exit) return `command exited with status ${exit[1]}`;
  const upstream = code.match(/^upstream_(\d+)$/);
  if (upstream) return `was rejected by the server (HTTP ${upstream[1]})`;
  return code;
}

/** `{{secret:<name>}}` reference for command env values. */
export function secretRef(name: string): string {
  return `{{secret:${name}}}`;
}
