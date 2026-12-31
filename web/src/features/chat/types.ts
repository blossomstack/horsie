import type {
  ActiveSubagentInfo,
  ApprovalRequest,
  Message,
  QuestionRequest,
  Session,
  SessionUsageSummary,
  ToolCall,
  ToolResult,
} from "../../api";

export type ChatMode = "horsie" | "maintainer" | "session";

export interface PendingAttachment {
  localId: string;
  file: File;
  filename: string;
  mediaType: string;
  sizeBytes: number;
  isImage: boolean;
  previewUrl?: string;
}

export interface LiveToolCall {
  call: ToolCall;
  result?: ToolResult;
  startedAt: number;
  finishedAt?: number;
}

export interface StreamingTurn {
  thinking: string;
  text: string;
  toolCalls: LiveToolCall[];
  startedAt: number;
}

export interface SubagentEntry {
  subagentId: string;
  toolCallId: string;
  sessionId?: string;
  task: string;
  title?: string;
  summary?: string;
  status: "running" | "finished";
  steps?: number;
}

export interface PageCardRef {
  pageId: string;
  title?: string;
  summary?: string;
  action?: string;
}

export interface LightboxImage {
  src: string;
  filename?: string;
  mediaType?: string;
}

export type ComposerAction = "send" | "stop" | "sending" | "disabled";

export interface TranscriptState {
  sessionId: string | null;
  session: Session | null;
  messages: Message[];
  optimisticMessageIds: string[];
  hasMoreMessages: boolean;
  oldestMessageId?: string;
  usage: SessionUsageSummary | null;
  pendingQuestion: QuestionRequest | null;
  pendingApproval: ApprovalRequest | null;
  pendingMessages: Message[];
  subagents: SubagentEntry[];
  activeSubagents: ActiveSubagentInfo[];
  streaming: StreamingTurn | null;
  isRunning: boolean;
  lastError: string | null;
  appliedLoadGeneration: number;
  loadedOnce: boolean;
}
