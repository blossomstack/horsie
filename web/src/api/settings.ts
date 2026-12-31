import type { HorsieApiClient } from "./client";
import type {
  AgentTarget,
  OkResponse,
  PermissionMode,
  ProviderInfo,
  ThinkingLevel,
} from "./types";

// ---- Settings Types (mirroring api/settings.fl, camelCase) ----

export interface ClassifierConfig {
  providerId?: string;
  modelId?: string;
  timeoutSecs: number;
}

export interface TitleModelConfig {
  providerId?: string;
  modelId?: string;
}

export interface ExternalAgentConfig {
  enabled: boolean;
  binaryPath: string;
  defaultModel?: string;
  defaultThinkingLevel?: ThinkingLevel;
  models: string[];
  extraArgs: string[];
  backgroundTaskTimeoutSecs?: number;
}

export interface ExternalAgentsConfig {
  claudeCode: ExternalAgentConfig;
  pi: ExternalAgentConfig;
  agy?: ExternalAgentConfig;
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

export interface ClaudeCodeAuthStatus {
  tokenConfigured: boolean;
  savedAt?: string;
  activeSignInId?: string;
}

export interface StartSignInResponse {
  signInId: string;
  url: string;
  expiresAt: string;
}

export interface AgyAuthStatus {
  signedIn: boolean;
  activeSignInId?: string;
}

export interface FullSettings {
  theme: string;
  thinkingLevel: ThinkingLevel;
  permissionMode: PermissionMode;
  classifier: ClassifierConfig;
  titleModel?: TitleModelConfig;
  defaultTarget?: AgentTarget;
  externalAgents?: ExternalAgentsConfig;
  lastSpaceId?: string;
  archiveRetentionDays: number;
  maxSubagentsPerSession: number;
  notifications?: Record<string, unknown>;
  fleetMaintainerInstructionsMd?: string;
  rootBotAutonomy?: "confirm" | "full" | string;
}

export interface UpdateSettingsRequest {
  theme?: string;
  thinkingLevel?: ThinkingLevel;
  permissionMode?: PermissionMode;
  classifier?: ClassifierConfig;
  titleModel?: TitleModelConfig;
  defaultTarget?: AgentTarget;
  clearDefaultTarget?: boolean;
  externalAgents?: ExternalAgentsConfig;
  lastSpaceId?: string;
  archiveRetentionDays?: number;
  maxSubagentsPerSession?: number;
  fleetMaintainerInstructionsMd?: string;
  rootBotAutonomy?: "confirm" | "full";
}

// ---- Provider Configs ----

export type ProviderKind = "Vertex" | "OpenAi" | "Anthropic" | "CustomOpenAi" | "CustomAnthropic";

/** Which API an added provider speaks. */
export type CustomProviderKind = "OpenAi" | "Anthropic";
/** How an Anthropic-compatible provider sends its key: `x-api-key` or `Authorization: Bearer`. */
export type AnthropicAuthStyle = "ApiKey" | "Bearer";
/** Extended-thinking request shape an Anthropic-compatible provider accepts. */
export type AnthropicThinkingMode = "Adaptive" | "Budget" | "Off";

export interface ProviderConfig {
  id: string;
  name: string;
  kind: ProviderKind;
  baseUrl: string;
  apiKeySet: boolean;
  models: string[];
  active: boolean;
  projectId?: string;
  location?: string;
  includeThoughts?: boolean;
  adcStatus?: string;
  /** Anthropic-compatible providers only. */
  authStyle?: AnthropicAuthStyle;
  thinkingMode?: AnthropicThinkingMode;
  promptCaching?: boolean;
}

export interface ProviderConfigListResponse {
  providers: ProviderConfig[];
}

export interface UpdateProviderConfigRequest {
  name?: string;
  baseUrl?: string;
  apiKey?: string;
  projectId?: string;
  location?: string;
  includeThoughts?: boolean;
  models?: string[];
  authStyle?: AnthropicAuthStyle;
  thinkingMode?: AnthropicThinkingMode;
  promptCaching?: boolean;
}

export interface DiscoverModelsResponse {
  models: string[];
}

export interface ProviderAuthTestResponse {
  ok: boolean;
  message: string;
}

// ---- Space Permissions ----

export interface SpacePermissions {
  spaceId: string;
  computerControlEnabled: boolean;
  computerControlAllowedApps: string[];
}

export interface UpdateSpacePermissionsRequest {
  computerControlEnabled?: boolean;
  computerControlAllowedApps?: string[];
}

// ---- Stats ----

export interface ModelUsageBreakdown {
  providerId: string;
  modelId: string;
  turns: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  estimatedCostUsd: number;
}

export interface SpaceUsageBreakdown {
  spaceId: string;
  turns: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  estimatedCostUsd: number;
  sessionsCreated: number;
  issuesCompleted: number;
}

export interface SourceUsageBreakdown {
  isBot: boolean;
  turns: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  estimatedCostUsd: number;
}

export interface StatsSummary {
  totalTurns: number;
  totalInputTokens: number;
  totalOutputTokens: number;
  totalCacheReadTokens: number;
  totalCacheWriteTokens: number;
  totalEstimatedCostUsd: number;
  sessionsCreated: number;
  sessionsCompleted: number;
  issuesCreated: number;
  issuesCompleted: number;
  avgIssueCycleTimeSecs?: number;
  byModel: ModelUsageBreakdown[];
  bySpace: SpaceUsageBreakdown[];
  bySource: SourceUsageBreakdown[];
}

export type StatsRange = "24h" | "7d" | "30d" | "all";

// ---- Secrets (metadata only) ----

export type SecretBackend = "Broker" | "Local";

export interface SecretPolicy {
  alias: string;
  description: string;
  allowedSpaces: string[];
  allowedHosts: string[];
  allowStdioEnv: boolean;
  backend: SecretBackend;
  createdAt: string;
  updatedAt: string;
}

export interface SecretPolicyListResponse {
  policies: SecretPolicy[];
}

// ---- API Helpers ----

export function getSettings(api: HorsieApiClient): Promise<FullSettings> {
  return api.request<FullSettings>("/api/v1/settings");
}

export function updateSettings(
  api: HorsieApiClient,
  req: UpdateSettingsRequest,
): Promise<FullSettings> {
  return api.request<FullSettings>("/api/v1/settings", {
    method: "PATCH",
    body: JSON.stringify(req),
  });
}

export function listProviders(
  api: HorsieApiClient,
): Promise<{ providers: ProviderInfo[] }> {
  return api.request<{ providers: ProviderInfo[] }>("/api/v1/providers");
}

export function listProviderConfigs(
  api: HorsieApiClient,
): Promise<ProviderConfigListResponse> {
  return api.request<ProviderConfigListResponse>("/api/v1/provider-configs");
}

export function updateProviderConfig(
  api: HorsieApiClient,
  providerId: string,
  req: UpdateProviderConfigRequest,
): Promise<ProviderConfig> {
  return api.request<ProviderConfig>(
    `/api/v1/provider-configs/${encodeURIComponent(providerId)}`,
    {
      method: "PATCH",
      body: JSON.stringify(req),
    },
  );
}

export function createCustomProvider(
  api: HorsieApiClient,
  name?: string,
  kind?: CustomProviderKind,
): Promise<ProviderConfig> {
  return api.request<ProviderConfig>("/api/v1/provider-configs", {
    method: "POST",
    body: JSON.stringify({ name, kind }),
  });
}

export function deleteCustomProvider(
  api: HorsieApiClient,
  providerId: string,
): Promise<OkResponse> {
  return api.request<OkResponse>(
    `/api/v1/provider-configs/${encodeURIComponent(providerId)}`,
    { method: "DELETE" },
  );
}

export function addProviderModel(
  api: HorsieApiClient,
  providerId: string,
  modelId: string,
): Promise<ProviderConfig> {
  return api.request<ProviderConfig>(
    `/api/v1/provider-configs/${encodeURIComponent(providerId)}/models`,
    {
      method: "POST",
      body: JSON.stringify({ modelId }),
    },
  );
}

export function removeProviderModel(
  api: HorsieApiClient,
  providerId: string,
  modelId: string,
): Promise<ProviderConfig> {
  return api.request<ProviderConfig>(
    `/api/v1/provider-configs/${encodeURIComponent(providerId)}/models/remove`,
    {
      method: "POST",
      body: JSON.stringify({ modelId }),
    },
  );
}

export function discoverProviderModels(
  api: HorsieApiClient,
  providerId: string,
  req: { baseUrl?: string; apiKey?: string; authStyle?: AnthropicAuthStyle } = {},
): Promise<DiscoverModelsResponse> {
  return api.request<DiscoverModelsResponse>(
    `/api/v1/provider-configs/${encodeURIComponent(providerId)}/discover-models`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}

export function testProviderAuth(
  api: HorsieApiClient,
  providerId: string,
): Promise<ProviderAuthTestResponse> {
  return api.request<ProviderAuthTestResponse>(
    `/api/v1/provider-configs/${encodeURIComponent(providerId)}/test-auth`,
    { method: "POST" },
  );
}

export function probeExternalAgents(
  api: HorsieApiClient,
): Promise<ProbeExternalAgentsResponse> {
  return api.request<ProbeExternalAgentsResponse>("/api/v1/external-agents/probe", {
    method: "POST",
  });
}

export function getClaudeCodeAuth(api: HorsieApiClient): Promise<ClaudeCodeAuthStatus> {
  return api.request<ClaudeCodeAuthStatus>("/api/v1/external-agents/claude-code/auth");
}

export function signOutClaudeCode(api: HorsieApiClient): Promise<ClaudeCodeAuthStatus> {
  return api.request<ClaudeCodeAuthStatus>("/api/v1/external-agents/claude-code/auth", {
    method: "DELETE",
  });
}

export function startClaudeCodeSignIn(api: HorsieApiClient): Promise<StartSignInResponse> {
  return api.request<StartSignInResponse>("/api/v1/external-agents/claude-code/sign-in", {
    method: "POST",
  });
}

export function submitClaudeCodeSignInCode(
  api: HorsieApiClient,
  signInId: string,
  code: string,
): Promise<ClaudeCodeAuthStatus> {
  return api.request<ClaudeCodeAuthStatus>(
    `/api/v1/external-agents/claude-code/sign-in/${encodeURIComponent(signInId)}/code`,
    {
      method: "POST",
      body: JSON.stringify({ code }),
    },
  );
}

export function cancelClaudeCodeSignIn(
  api: HorsieApiClient,
  signInId: string,
): Promise<OkResponse> {
  return api.request<OkResponse>(
    `/api/v1/external-agents/claude-code/sign-in/${encodeURIComponent(signInId)}`,
    { method: "DELETE" },
  );
}

export function getAgyAuth(api: HorsieApiClient): Promise<AgyAuthStatus> {
  return api.request<AgyAuthStatus>("/api/v1/external-agents/agy/auth");
}

export function signOutAgy(api: HorsieApiClient): Promise<AgyAuthStatus> {
  return api.request<AgyAuthStatus>("/api/v1/external-agents/agy/auth", {
    method: "DELETE",
  });
}

export function startAgySignIn(api: HorsieApiClient): Promise<StartSignInResponse> {
  return api.request<StartSignInResponse>("/api/v1/external-agents/agy/sign-in", {
    method: "POST",
  });
}

export function submitAgySignInCode(
  api: HorsieApiClient,
  signInId: string,
  code: string,
): Promise<AgyAuthStatus> {
  return api.request<AgyAuthStatus>(
    `/api/v1/external-agents/agy/sign-in/${encodeURIComponent(signInId)}/code`,
    {
      method: "POST",
      body: JSON.stringify({ code }),
    },
  );
}

export function cancelAgySignIn(
  api: HorsieApiClient,
  signInId: string,
): Promise<OkResponse> {
  return api.request<OkResponse>(
    `/api/v1/external-agents/agy/sign-in/${encodeURIComponent(signInId)}`,
    { method: "DELETE" },
  );
}

export function getSpacePermissions(
  api: HorsieApiClient,
  spaceId: string,
): Promise<SpacePermissions> {
  return api.request<SpacePermissions>(
    `/api/v1/spaces/${encodeURIComponent(spaceId)}/permissions`,
  );
}

export function updateSpacePermissions(
  api: HorsieApiClient,
  spaceId: string,
  req: UpdateSpacePermissionsRequest,
): Promise<SpacePermissions> {
  return api.request<SpacePermissions>(
    `/api/v1/spaces/${encodeURIComponent(spaceId)}/permissions`,
    {
      method: "PUT",
      body: JSON.stringify(req),
    },
  );
}

export function getGlobalStats(
  api: HorsieApiClient,
  params: { range?: StatsRange; spaceId?: string } = {},
): Promise<StatsSummary> {
  const qs = new URLSearchParams();
  if (params.range && params.range !== "all") qs.set("range", params.range);
  if (params.spaceId) qs.set("space_id", params.spaceId);
  const query = qs.toString();
  return api.request<StatsSummary>(`/api/v1/stats${query ? `?${query}` : ""}`);
}

export function listSecretPolicies(
  api: HorsieApiClient,
): Promise<SecretPolicyListResponse> {
  return api.request<SecretPolicyListResponse>("/api/v1/secrets/policies");
}
