import type { HorsieApiClient } from "./client";
import type {
  AgentTarget,
  Bot,
  BotListResponse,
  BotWorkingHours,
  OkResponse,
  ThinkingLevel,
} from "./types";

// ---- Bot Management Types (mirroring api/bots.fl & api/settings.fl, camelCase) ----

export interface CreateBotRequest {
  spaceId: string;
  name: string;
  icon?: string;
  target?: AgentTarget;
  thinkingLevel?: ThinkingLevel;
  agentMd?: string;
}

export interface UpdateBotRequest {
  name?: string;
  icon?: string;
  target?: AgentTarget;
  clearTarget?: boolean;
  thinkingLevel?: ThinkingLevel;
  autoCompactThreshold?: number;
  workingHours?: BotWorkingHours;
  agentMd?: string;
}

export interface AgentMdResponse {
  botId: string;
  content: string;
}

export interface MemoryFilesResponse {
  memoryDir: string;
  indexPath: string;
  files: string[];
}

export interface MemoryFileContentResponse {
  path: string;
  content: string;
  updatedAt: string;
}

export interface PluginInfo {
  id: string;
  isDirect: boolean;
  isCustom: boolean;
  name: string;
  version?: string;
  description?: string;
  author?: string;
  rootDir: string;
  enabled: boolean;
  skillCount: number;
  subagentCount: number;
  hookCount: number;
  mcpServerCount: number;
  skillNames: string[];
  subagentNames: string[];
  hookEvents: string[];
  mcpServerNames: string[];
}

export interface PluginListResponse {
  plugins: PluginInfo[];
}

export interface InstallPluginResponse {
  installedName: string;
  plugins: PluginInfo[];
}

export type McpServerStatus =
  | { type: "Connected" }
  | { type: "Stopped" }
  | { type: "Error"; value: string };

export interface McpServerSnapshot {
  scopeId: string;
  name: string;
  pluginId: string;
  transportKind: string;
  transportDetail: string;
  enabled: boolean;
  status: McpServerStatus;
  toolCount: number;
  toolNames: string[];
  /** Set when the server failed because of a `{{secret:<name>}}` handle (#HorsieDev/262). */
  secretIssue?: McpSecretIssue;
}

export interface McpSecretIssue {
  spaceId: string;
  name: string;
  /** e.g. `not_set`, `host_unset`, `host_mismatch`, `upstream_401`. */
  code: string;
}

export interface McpServerListResponse {
  servers: McpServerSnapshot[];
}

export type InboxSeverity = "Low" | "Info" | "Warning" | "Urgent";

export interface BotInboxSettings {
  botId: string;
  immediateMinSeverity: InboxSeverity;
  digestIntervalSecs: number;
  mutedEventTypes: string[];
  lastDigestAt?: string;
}

export interface UpdateBotInboxSettingsRequest {
  immediateMinSeverity?: InboxSeverity;
  digestIntervalSecs?: number;
  mutedEventTypes?: string[];
}

export type ScheduleKind =
  | { type: "Once" }
  | { type: "Interval"; value: { intervalSecs: number } }
  | { type: "Cron"; value: { expr: string; timezone: string } };

export interface ScheduledTask {
  id: string;
  sessionId: string;
  label?: string;
  prompt: string;
  kind: ScheduleKind;
  nextRunAt?: string;
  lastRunAt?: string;
  runCount: number;
  maxRuns?: number;
  enabled: boolean;
  pausedByBot: boolean;
  severity: InboxSeverity;
  createdAt: string;
}

export interface ScheduleListResponse {
  schedules: ScheduledTask[];
}

export interface CreateScheduleRequest {
  prompt: string;
  label?: string;
  delaySecs?: number;
  runAt?: string;
  intervalSecs?: number;
  cron?: string;
  timezone?: string;
  maxRuns?: number;
  severity?: InboxSeverity;
}

// ---- API Helpers ----

export function listBots(api: HorsieApiClient, spaceId?: string): Promise<BotListResponse> {
  return api.listBots(spaceId);
}

export function getBot(api: HorsieApiClient, botId: string): Promise<Bot> {
  return api.request<Bot>(`/api/v1/bots/${encodeURIComponent(botId)}`);
}

export function createBot(api: HorsieApiClient, req: CreateBotRequest): Promise<Bot> {
  return api.request<Bot>("/api/v1/bots", {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export function updateBot(
  api: HorsieApiClient,
  botId: string,
  req: UpdateBotRequest,
): Promise<Bot> {
  return api.request<Bot>(`/api/v1/bots/${encodeURIComponent(botId)}`, {
    method: "PATCH",
    body: JSON.stringify(req),
  });
}

export function deleteBot(api: HorsieApiClient, botId: string): Promise<OkResponse> {
  return api.request<OkResponse>(`/api/v1/bots/${encodeURIComponent(botId)}`, {
    method: "DELETE",
  });
}

export function pauseBot(api: HorsieApiClient, botId: string): Promise<Bot> {
  return api.request<Bot>(`/api/v1/bots/${encodeURIComponent(botId)}/pause`, {
    method: "POST",
  });
}

export function resumeBot(api: HorsieApiClient, botId: string): Promise<Bot> {
  return api.request<Bot>(`/api/v1/bots/${encodeURIComponent(botId)}/resume`, {
    method: "POST",
  });
}

export function resetBotWorker(api: HorsieApiClient, sessionId: string): Promise<OkResponse> {
  return api.request<OkResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/interrupt`,
    { method: "POST" },
  );
}

export async function uploadBotAvatar(
  api: HorsieApiClient,
  botId: string,
  file: Blob,
): Promise<Bot> {
  const bytes = await file.arrayBuffer();
  return api.request<Bot>(`/api/v1/bots/${encodeURIComponent(botId)}/avatar`, {
    method: "PUT",
    headers: {
      "Content-Type": file.type || "application/octet-stream",
    },
    body: bytes,
  });
}

export function deleteBotAvatar(api: HorsieApiClient, botId: string): Promise<Bot> {
  return api.request<Bot>(`/api/v1/bots/${encodeURIComponent(botId)}/avatar`, {
    method: "DELETE",
  });
}

export function getBotAgentMd(
  api: HorsieApiClient,
  botId: string,
): Promise<AgentMdResponse> {
  return api.request<AgentMdResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/agent-md`,
  );
}

export function updateBotAgentMd(
  api: HorsieApiClient,
  botId: string,
  content: string,
): Promise<AgentMdResponse> {
  return api.request<AgentMdResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/agent-md`,
    {
      method: "PUT",
      body: JSON.stringify({ content }),
    },
  );
}

export function getBotMemory(
  api: HorsieApiClient,
  botId: string,
): Promise<MemoryFilesResponse> {
  return api.request<MemoryFilesResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/memory`,
  );
}

export function getBotMemoryFile(
  api: HorsieApiClient,
  botId: string,
  path: string,
): Promise<MemoryFileContentResponse> {
  return api.request<MemoryFileContentResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/memory/file?path=${encodeURIComponent(path)}`,
  );
}

export function putBotMemoryFile(
  api: HorsieApiClient,
  botId: string,
  path: string,
  content: string,
): Promise<MemoryFileContentResponse> {
  return api.request<MemoryFileContentResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/memory/file`,
    {
      method: "PUT",
      body: JSON.stringify({ path, content }),
    },
  );
}

export function deleteBotMemoryFile(
  api: HorsieApiClient,
  botId: string,
  path: string,
): Promise<OkResponse> {
  return api.request<OkResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/memory/file?path=${encodeURIComponent(path)}`,
    { method: "DELETE" },
  );
}

export function listBotPlugins(
  api: HorsieApiClient,
  botId: string,
): Promise<PluginListResponse> {
  return api.request<PluginListResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/plugins`,
  );
}

export function setBotPluginEnabled(
  api: HorsieApiClient,
  botId: string,
  pluginId: string,
  enabled: boolean,
): Promise<PluginListResponse> {
  return api.request<PluginListResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/plugins/${encodeURIComponent(pluginId)}`,
    {
      method: "PUT",
      body: JSON.stringify({ enabled }),
    },
  );
}

export function installBotPlugin(
  api: HorsieApiClient,
  botId: string,
  source: string,
): Promise<InstallPluginResponse> {
  return api.request<InstallPluginResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/plugins/install`,
    {
      method: "POST",
      body: JSON.stringify({ source }),
    },
  );
}

export function listBotMcp(
  api: HorsieApiClient,
  botId: string,
): Promise<McpServerListResponse> {
  return api.request<McpServerListResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/mcp`,
  );
}

export function reloadBotMcp(
  api: HorsieApiClient,
  botId: string,
): Promise<McpServerListResponse> {
  return api.request<McpServerListResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/mcp/reload`,
    { method: "POST" },
  );
}

export function getBotInboxSettings(
  api: HorsieApiClient,
  botId: string,
): Promise<BotInboxSettings> {
  return api.request<BotInboxSettings>(
    `/api/v1/bots/${encodeURIComponent(botId)}/inbox/settings`,
  );
}

export function updateBotInboxSettings(
  api: HorsieApiClient,
  botId: string,
  req: UpdateBotInboxSettingsRequest,
): Promise<BotInboxSettings> {
  return api.request<BotInboxSettings>(
    `/api/v1/bots/${encodeURIComponent(botId)}/inbox/settings`,
    {
      method: "PUT",
      body: JSON.stringify(req),
    },
  );
}

export function listBotSchedules(
  api: HorsieApiClient,
  botId: string,
  includeDisabled = true,
): Promise<ScheduleListResponse> {
  const qs = includeDisabled ? "?include_disabled=true" : "";
  return api.request<ScheduleListResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/schedules${qs}`,
  );
}

export function createBotSchedule(
  api: HorsieApiClient,
  botId: string,
  req: CreateScheduleRequest,
): Promise<ScheduledTask> {
  return api.request<ScheduledTask>(
    `/api/v1/bots/${encodeURIComponent(botId)}/schedules`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}

export function pauseBotSchedule(
  api: HorsieApiClient,
  botId: string,
  scheduleId: string,
): Promise<ScheduledTask> {
  return api.request<ScheduledTask>(
    `/api/v1/bots/${encodeURIComponent(botId)}/schedules/${encodeURIComponent(scheduleId)}/pause`,
    { method: "POST" },
  );
}

export function resumeBotSchedule(
  api: HorsieApiClient,
  botId: string,
  scheduleId: string,
): Promise<ScheduledTask> {
  return api.request<ScheduledTask>(
    `/api/v1/bots/${encodeURIComponent(botId)}/schedules/${encodeURIComponent(scheduleId)}/resume`,
    { method: "POST" },
  );
}

export function deleteBotSchedule(
  api: HorsieApiClient,
  botId: string,
  scheduleId: string,
): Promise<OkResponse> {
  return api.request<OkResponse>(
    `/api/v1/bots/${encodeURIComponent(botId)}/schedules/${encodeURIComponent(scheduleId)}`,
    { method: "DELETE" },
  );
}
