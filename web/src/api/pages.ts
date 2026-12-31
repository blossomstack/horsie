import { apiClient, type HorsieApiClient } from "./client";
import type { ContentBlock, OkResponse, SessionViewResponse, ThinkingLevel } from "./types";

export type PageStatus = "Open" | "Submitted" | "Archived";
export type CalloutTone = "Info" | "Tip" | "Warning";
export type ChoiceKind = "Single" | "Multi" | "Confirm" | "Text";

export interface MetricItem {
  label: string;
  value: string;
  caption?: string;
}

export interface ChoiceOption {
  id: string;
  label: string;
  description?: string;
  default: boolean;
}

export interface MarkdownBlock {
  id: string;
  content: string;
}

export interface CalloutBlock {
  id: string;
  tone: CalloutTone;
  title?: string;
  content: string;
}

export interface MetricsBlock {
  id: string;
  items: MetricItem[];
}

export interface ChoiceBlock {
  id: string;
  title: string;
  description?: string;
  kind: ChoiceKind;
  options: ChoiceOption[];
  allowNote: boolean;
  required: boolean;
}

export interface ImageBlock {
  id: string;
  assetUrl: string;
  mimeType?: string;
  caption?: string;
  alt?: string;
}

export type PageBlock =
  | { type: "Markdown"; value: MarkdownBlock }
  | { type: "Callout"; value: CalloutBlock }
  | { type: "Metrics"; value: MetricsBlock }
  | { type: "Choice"; value: ChoiceBlock }
  | { type: "Image"; value: ImageBlock };

export interface PageSection {
  id: string;
  title: string;
  blocks: PageBlock[];
}

export interface PageBlockResponse {
  selected?: string[];
  confirmed?: boolean;
  text?: string;
  note?: string;
  updatedAt?: string;
}

export interface PageResponseEntry {
  blockId: string;
  response: PageBlockResponse;
}

export interface Page {
  id: string;
  spaceId: string;
  sessionId: string;
  title: string;
  summary: string;
  status: PageStatus;
  version: number;
  sections: PageSection[];
  responses: PageResponseEntry[];
  submittedAt?: string;
  createdAt: string;
  updatedAt: string;
}

export interface PageSummary {
  id: string;
  spaceId: string;
  sessionId: string;
  title: string;
  summary: string;
  status: PageStatus;
  version: number;
  sectionCount: number;
  choiceCount: number;
  answeredCount: number;
  submittedAt?: string;
  createdAt: string;
  updatedAt: string;
}

export interface PageListResponse {
  pages: PageSummary[];
}

export interface SavePageResponsesRequest {
  responses: PageResponseEntry[];
}

export interface SubmitPageRequest {
  responses?: PageResponseEntry[];
  notifySession?: boolean;
}

export interface SubmitPageResponse {
  page: Page;
  notifiedSession: boolean;
  messageId?: string;
  delivery?: string;
}

export interface SendPageQaMessageRequest {
  text: string;
  thinkingLevel?: ThinkingLevel;
  content?: ContentBlock[];
  messageId?: string;
}

export interface SendPageQaMessageResponse {
  sessionId: string;
  messageId: string;
  queued: boolean;
  delivery?: string;
}

export function getPage(
  pageId: string,
  client: HorsieApiClient = apiClient,
): Promise<Page> {
  return client.request<Page>(`/api/v1/pages/${encodeURIComponent(pageId)}`);
}

export function listSpacePages(
  spaceId: string,
  params?: { sessionId?: string; status?: "open" | "submitted" | "archived" },
  client: HorsieApiClient = apiClient,
): Promise<PageListResponse> {
  const search = new URLSearchParams();
  if (params?.sessionId) search.set("session_id", params.sessionId);
  if (params?.status) search.set("status", params.status);
  const qs = search.toString();
  return client.request<PageListResponse>(
    `/api/v1/spaces/${encodeURIComponent(spaceId)}/pages${qs ? `?${qs}` : ""}`,
  );
}

export function savePageResponses(
  pageId: string,
  responses: PageResponseEntry[],
  client: HorsieApiClient = apiClient,
): Promise<Page> {
  const body: SavePageResponsesRequest = { responses };
  return client.request<Page>(`/api/v1/pages/${encodeURIComponent(pageId)}/responses`, {
    method: "PUT",
    body: JSON.stringify(body),
  });
}

export function submitPage(
  pageId: string,
  req: SubmitPageRequest = {},
  client: HorsieApiClient = apiClient,
): Promise<SubmitPageResponse> {
  return client.request<SubmitPageResponse>(
    `/api/v1/pages/${encodeURIComponent(pageId)}/submit`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}

export function reopenPage(
  pageId: string,
  client: HorsieApiClient = apiClient,
): Promise<Page> {
  return client.request<Page>(`/api/v1/pages/${encodeURIComponent(pageId)}/reopen`, {
    method: "POST",
  });
}

// Soft-archives a page (status -> Archived); the page and its responses are kept.
export function archivePage(
  pageId: string,
  client: HorsieApiClient = apiClient,
): Promise<Page> {
  return client.request<Page>(`/api/v1/pages/${encodeURIComponent(pageId)}/archive`, {
    method: "POST",
  });
}

// Permanently deletes a page. Not wired to the Archive action.
export function deletePage(
  pageId: string,
  client: HorsieApiClient = apiClient,
): Promise<OkResponse> {
  return client.request<OkResponse>(`/api/v1/pages/${encodeURIComponent(pageId)}`, {
    method: "DELETE",
  });
}

export function getPageQaSessionView(
  sessionId: string,
  client: HorsieApiClient = apiClient,
): Promise<SessionViewResponse> {
  return client.getSessionView(sessionId);
}

export function sendPageQaMessage(
  sessionId: string,
  text: string,
  client: HorsieApiClient = apiClient,
): Promise<SendPageQaMessageResponse> {
  const body: SendPageQaMessageRequest = { text };
  return client.request<SendPageQaMessageResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/messages`,
    {
      method: "POST",
      body: JSON.stringify(body),
    },
  );
}
