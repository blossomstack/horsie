// Canonical camelCase TypeScript types mirroring `api/*.fl` & `crates/server/src/routes/`.

export interface ApiErrorPayload {
  code: string;
  message: string;
}

export interface OkResponse {
  ok: boolean;
}

/** `POST /sessions/{id}/interrupt`: a user Stop also drops the session's queued messages. */
export interface InterruptSessionResponse {
  ok: boolean;
  /** Set only when queued messages were dropped; one short preview each, in queue order. */
  discardedMessages?: { count: number; previews: string[]; messageIds: string[] };
}

export interface AuthStatusResponse {
  authRequired: boolean;
  authenticated: boolean;
}

export interface ServerCapabilities {
  sse: boolean;
  interactiveBrokers: boolean;
  kanbanIssues: boolean;
  bots: boolean;
  mcp: boolean;
  plugins: boolean;
  computerControl: boolean;
  /** Shell tools and hooks can run (`/bin/sh`, or Git Bash on Windows). Absent on older servers. */
  shell?: boolean;
}

export interface HealthResponse {
  status: string;
  version: string;
  uptimeSecs: number;
  dataDir: string;
  capabilities: ServerCapabilities;
  /** Why shell tools can't run (Windows without Git Bash), with how to fix it. */
  shellError?: string | null;
  /** The Git Bash `bash.exe` used for shell tools and hooks (Windows only). */
  shellPath?: string | null;
  /** Set when that Git Bash is a per-user install outside Program Files (weaker gate). */
  shellWarning?: string | null;
}

export type ThinkingLevel = "Off" | "Low" | "Medium" | "High";
export type PermissionMode = "Ask" | "Auto" | "Plan" | "FullAuto";
export type PolicyDecisionSource = "Rule" | "Classifier" | "User" | "CircuitBreaker";
export type PolicyVerdict = "Allow" | "AskUser" | "Deny";
export type Role = "System" | "User" | "Assistant" | "Tool";

export type StopReason =
  | { type: "EndTurn" }
  | { type: "ToolUse" }
  | { type: "MaxTokens" }
  | { type: "Interrupted" }
  | { type: "Error" }
  | { type: "Other"; value: string };

export interface Usage {
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
}

export type AgentTarget =
  | { type: "Native"; value: { providerId: string; modelId: string } }
  | { type: "ClaudeCode"; value: { model?: string } }
  | { type: "Pi"; value: { model?: string } }
  | { type: "Agy"; value: { model?: string } };

// ---- Spaces ----

export interface Space {
  id: string;
  name: string;
  createdAt: string;
  defaultTarget?: AgentTarget;
  defaultThinkingLevel?: ThinkingLevel;
  computerControlEnabled: boolean;
  computerControlAllowedApps: string[];
  workspaceDir: string;
  isRoot?: boolean;
  tags?: string[];
}

export interface SpaceListResponse {
  spaces: Space[];
}

export interface CreateSpaceRequest {
  name: string;
  tags?: string[];
}

export interface UpdateSpaceRequest {
  name?: string;
  defaultTarget?: AgentTarget;
  defaultThinkingLevel?: ThinkingLevel;
  clearDefaultTarget?: boolean;
  clearDefaultThinking?: boolean;
  tags?: string[];
}

export interface SpaceIssueNumbers {
  spaceId: string;
  spaceName: string;
  issueNumbers: number[];
}

// ---- Bots ----

export interface BotWorkingHours {
  enabled: boolean;
  startAt: string;
  endAt: string;
  days: number[];
}

export interface Bot {
  id: string;
  spaceId: string;
  sessionId: string;
  name: string;
  icon: string;
  target?: AgentTarget;
  thinkingLevel: ThinkingLevel;
  botDir: string;
  autoCompactThreshold: number;
  paused: boolean;
  workingHours: BotWorkingHours;
  createdAt: string;
  updatedAt: string;
  isRunning?: boolean;
  state?: string;
  avatarUrl?: string;
  hasAvatar?: boolean;
  avatarVersion?: string;
}

export interface BotListResponse {
  bots: Bot[];
}

export interface BotSummary {
  bot: Bot;
  unreadInboxCount: number;
  isRunning: boolean;
  state?: string;
}

// ---- Sessions ----

export interface Session {
  id: string;
  spaceId: string;
  parentSessionId?: string;
  parentToolCallId?: string;
  title: string;
  createdAt: string;
  updatedAt: string;
  providerId: string;
  modelId: string;
  target: AgentTarget;
  externalSessionId?: string;
  messageCount: number;
  archivedAt?: string;
  isRunning: boolean;
  state?: string;
  currentTurnStartedAt?: string;
  lastActivityAt?: string;
}

export interface SessionListResponse {
  sessions: Session[];
}

export interface CreateSessionRequest {
  spaceId: string;
  title?: string;
  target?: AgentTarget;
}

export interface UpdateSessionRequest {
  title?: string;
  providerId?: string;
  modelId?: string;
  target?: AgentTarget;
  thinkingLevel?: ThinkingLevel;
}

export interface ImageAttachment {
  id: string;
  mediaType: string;
  dataBase64: string;
  filename?: string;
  sourcePath?: string;
}

export interface FileAttachment {
  id: string;
  filename: string;
  mediaType: string;
  sizeBytes: number;
  sourcePath?: string;
  textContent?: string;
  dataBase64?: string;
}

export interface ToolCall {
  id: string;
  name: string;
  arguments: unknown;
}

export interface ToolResult {
  toolCallId: string;
  toolName: string;
  content: ContentBlock[];
  isError: boolean;
}

export interface QuestionOption {
  id: string;
  label: string;
  description?: string;
}

export interface QuestionRequest {
  id: string;
  sessionId: string;
  toolCallId: string;
  prompt: string;
  options: QuestionOption[];
  allowMultiple: boolean;
  allowFreeform: boolean;
}

export interface QuestionAnswer {
  questionId: string;
  selectedOptions: string[];
  freeformText?: string;
  declined: boolean;
}

export interface ApprovalRequest {
  id: string;
  sessionId: string;
  toolCallId: string;
  toolName: string;
  arguments: unknown;
  reason: string;
  source: PolicyDecisionSource;
}

export type ContentBlock =
  | { type: "Text"; value: { text: string } }
  | { type: "Thinking"; value: { text: string; signature?: string } }
  | { type: "Image"; value: ImageAttachment }
  | { type: "File"; value: FileAttachment }
  | { type: "ToolCall"; value: ToolCall }
  | { type: "ToolResult"; value: ToolResult }
  | { type: "Question"; value: QuestionRequest }
  | { type: "QuestionAnswer"; value: QuestionAnswer };

export interface Message {
  id: string;
  role: Role;
  content: ContentBlock[];
  createdAt: string;
  usage?: Usage;
  stopReason?: StopReason;
}

export interface SessionUsageSummary {
  sessionId: string;
  contextUsed: number;
  contextWindow?: number;
  totalInputTokens: number;
  totalOutputTokens: number;
  totalCacheReadTokens: number;
  totalCacheWriteTokens: number;
  turnsWithUsage: number;
  estimatedCostUsd?: number;
}

export interface ActiveSubagentInfo {
  subagentId: string;
  toolCallId: string;
  task: string;
  sessionId: string;
}

export interface SessionViewResponse {
  session: Session;
  messages: Message[];
  hasMoreMessages: boolean;
  oldestMessageId?: string;
  usage: SessionUsageSummary;
  pendingQuestion?: QuestionRequest;
  pendingApproval?: ApprovalRequest;
  activeSubagents: ActiveSubagentInfo[];
  pendingMessages: Message[];
}

// ---- Settings & Providers (lightweight subset for SpaceViewResponse) ----

export interface ProviderInfo {
  id: string;
  name: string;
  models: Array<{ id: string; name: string; contextWindow?: number }>;
}

export interface Settings {
  defaultTarget?: AgentTarget;
  defaultThinkingLevel?: ThinkingLevel;
  permissionMode?: PermissionMode;
  [key: string]: unknown;
}

export interface SpaceViewResponse {
  spaces: Space[];
  activeSpaceId: string;
  sessions: Session[];
  bots: BotSummary[];
  openIssueCount: number;
  settings: Settings;
  providers: ProviderInfo[];
  spaceIssueNumbers: SpaceIssueNumbers[];
  rootBot?: BotSummary;
  spaceMemoryDir: string;
  spacePluginsDir: string;
}

// ---- User Inbox ----

export type UserInboxKind = "Decision" | "Approval" | "Credentials" | "Review" | "Action";
export type UserInboxUrgency = "Low" | "Normal" | "High" | "Urgent";
export type UserInboxStatus = "Open" | "Done" | "Dismissed";

export interface UserInboxItem {
  id: string;
  spaceId: string;
  spaceName?: string;
  spaceIcon?: string;
  botId?: string;
  sessionId?: string;
  title: string;
  summary: string;
  kind: UserInboxKind;
  urgency: UserInboxUrgency;
  status: UserInboxStatus;
  link?: string;
  resolutionNote?: string;
  dedupKey?: string;
  createdAt: string;
  updatedAt: string;
  resolvedAt?: string;
  avatarUrl?: string;
  pendingApproval?: ApprovalRequest;
  pendingQuestion?: QuestionRequest;
  expiresAt?: string;
  /** v2: `Question` (incl. legacy, approvals, `ask_user`) or `Fyi`. Absent on pre-v2 servers. */
  itemType?: UserInboxItemType;
  questions?: UserInboxQuestion[];
  /** Saved answers (partial while `Open`). */
  answers?: UserInboxAnswer[];
  /** `true` for pre-v2 items: one computed `status` question (Done / Not now). */
  legacy?: boolean;
}

export type UserInboxItemType = "Fyi" | "Question";

export interface UserInboxQuestionOption {
  id: string;
  label: string;
  description?: string;
}

export interface UserInboxQuestion {
  id: string;
  prompt: string;
  options: UserInboxQuestionOption[];
  multi: boolean;
  allowOther: boolean;
  defaultOptionIds?: string[];
}

export interface UserInboxAnswer {
  questionId: string;
  optionIds: string[];
  optionLabels: string[];
  otherText?: string;
  answeredAt?: string;
}

export interface UserInboxAnswerInput {
  questionId: string;
  optionIds: string[];
  otherText?: string;
}

export interface UserInboxListResponse {
  items: UserInboxItem[];
  openCount: number;
}

// ---- SSE Events ----

export interface StateChangePayload {
  spaceId?: string;
  entityId?: string;
}

export type ServerEvent =
  | { type: "TurnStart"; value: { sessionId: string; spaceId?: string } }
  | { type: "MessageAdded"; value: { sessionId: string; spaceId?: string; message: Message } }
  | { type: "ThinkingDelta"; value: { sessionId: string; spaceId?: string; delta: string } }
  | { type: "TextDelta"; value: { sessionId: string; spaceId?: string; delta: string } }
  | { type: "ToolCallStarted"; value: { sessionId: string; spaceId?: string; call: ToolCall } }
  | {
      type: "ToolCallFinished";
      value: { sessionId: string; spaceId?: string; result: ToolResult };
    }
  | { type: "QuestionAsked"; value: { spaceId?: string; request: QuestionRequest } }
  | {
      type: "QuestionAnswered";
      value: { sessionId: string; spaceId?: string; answer: QuestionAnswer };
    }
  | { type: "ApprovalRequested"; value: { spaceId?: string; request: ApprovalRequest } }
  | {
      type: "ApprovalResolved";
      value: { sessionId: string; spaceId?: string; approvalId: string; decision: unknown };
    }
  | { type: "Interrupted"; value: { sessionId: string; spaceId?: string } }
  | { type: "TurnEnd"; value: { sessionId: string; spaceId?: string; stopReason: StopReason } }
  | { type: "Error"; value: { sessionId: string; spaceId?: string; message: string } }
  | { type: "SpacesUpdated"; value: StateChangePayload }
  | { type: "SessionsUpdated"; value: StateChangePayload }
  | { type: "SessionUpdated"; value: { session: Session } }
  | { type: "SessionDeleted"; value: { spaceId: string; sessionId: string } }
  | { type: "IssuesUpdated"; value: StateChangePayload }
  | { type: "IssueUpdated"; value: { issue: { id: string; spaceId: string } } }
  | { type: "IssueDeleted"; value: { spaceId: string; issueId: string } }
  | { type: "PagesUpdated"; value: StateChangePayload }
  | { type: "PageDeleted"; value: { spaceId: string; pageId: string } }
  | { type: "BotsUpdated"; value: StateChangePayload }
  | {
      type: "BotUpdated";
      value: { bot: Bot; unreadInboxCount: number; isRunning: boolean };
    }
  | { type: "BotDeleted"; value: { spaceId: string; botId: string } }
  | { type: "BotInboxUpdated"; value: { spaceId: string; botId: string; unreadCount: number } }
  | {
      type: "UserInboxUpdated";
      value: { itemId?: string; spaceId?: string; openCount: number; item?: UserInboxItem };
    }
  | { type: "InterSpaceMessageCreated"; value: { message: unknown } }
  | { type: "CommsFeedItemCreated"; value: { item: unknown } }
  | { type: "SettingsUpdated"; value: StateChangePayload }
  | { type: string; value: unknown };
