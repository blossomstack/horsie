import type { HorsieApiClient } from "./client";
import type { ContentBlock, OkResponse } from "./types";

export type IssueStatus = "Todo" | "InProgress" | "Review" | "Done";

export type LabelMatchMode = "any" | "all";

export interface IssueLabel {
  id: string;
  spaceId: string;
  name: string;
  color: string;
  description: string;
  createdAt: string;
}

export interface IssueLabelListResponse {
  labels: IssueLabel[];
}

export interface CreateIssueLabelRequest {
  name: string;
  color?: string;
  description?: string;
}

export interface UpdateIssueLabelRequest {
  name?: string;
  color?: string;
  description?: string;
}

export interface Issue {
  id: string;
  spaceId: string;
  number: number;
  title: string;
  description: string;
  status: IssueStatus;
  position: number;
  assignedBotId?: string;
  imagePaths: string[];
  createdAt: string;
  updatedAt: string;
  labels?: IssueLabel[];
}

export interface IssueComment {
  id: string;
  issueId: string;
  authorType: string;
  authorId?: string;
  authorName: string;
  body: string;
  createdAt: string;
}

export interface IssueSessionLink {
  id: string;
  issueId: string;
  sessionId: string;
  isBot: boolean;
  sessionTitle: string;
  sessionArchived: boolean;
  messageId?: string;
  sourceKind: string;
  snippet?: string;
  createdAt: string;
}

export interface IssueDetail {
  issue: Issue;
  comments: IssueComment[];
  links: IssueSessionLink[];
}

export interface BoardIssueItem {
  issue: Issue;
  commentCount: number;
  linkCount: number;
}

export interface SpaceBoardResponse {
  spaceId: string;
  issues: BoardIssueItem[];
  labels?: IssueLabel[];
}

export interface CreateIssueRequest {
  title: string;
  description?: string;
  status?: IssueStatus;
  assignedBotId?: string;
  imagePaths?: string[];
  generateTitle?: boolean;
  labels?: string[];
}

export interface UpdateIssueRequest {
  title?: string;
  description?: string;
  status?: IssueStatus;
  assignedBotId?: string;
  labels?: string[];
}

export interface MoveIssueRequest {
  status: IssueStatus;
  position?: number;
}

export interface ReorderIssueRequest {
  position: number;
}

export interface CreateIssueCommentRequest {
  body: string;
  authorType?: string;
  authorId?: string;
  authorName?: string;
}

export interface CreateIssueLinkRequest {
  sessionId: string;
  messageId?: string;
  sourceKind: string;
  snippet?: string;
}

export interface SendMessageRequest {
  text: string;
  content?: ContentBlock[];
}

export interface SendMessageResponse {
  sessionId: string;
  messageId: string;
  queued: boolean;
  delivery?: string;
}

export interface BoardFilterParams {
  status?: string;
  labels?: string[];
  labelMatch?: LabelMatchMode;
  q?: string;
}

export function getSpaceBoard(
  client: HorsieApiClient,
  spaceId: string,
  filter?: BoardFilterParams,
  options?: { signal?: AbortSignal },
): Promise<SpaceBoardResponse> {
  const params = new URLSearchParams();
  if (filter?.status) params.set("status", filter.status);
  if (filter?.labels && filter.labels.length > 0) {
    params.set("labels", filter.labels.join(","));
  }
  if (filter?.labelMatch) params.set("label_match", filter.labelMatch);
  if (filter?.q?.trim()) params.set("q", filter.q.trim());
  const qs = params.toString();
  return client.request<SpaceBoardResponse>(
    `/api/v1/spaces/${encodeURIComponent(spaceId)}/board${qs ? `?${qs}` : ""}`,
    { signal: options?.signal },
  );
}

export function createSpaceIssue(
  client: HorsieApiClient,
  spaceId: string,
  req: CreateIssueRequest,
): Promise<Issue> {
  return client.request<Issue>(`/api/v1/spaces/${encodeURIComponent(spaceId)}/issues`, {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export function getIssueDetail(client: HorsieApiClient, issueId: string): Promise<IssueDetail> {
  return client.request<IssueDetail>(`/api/v1/issues/${encodeURIComponent(issueId)}`);
}

export function getIssueByNumber(
  client: HorsieApiClient,
  spaceId: string,
  number: number,
): Promise<IssueDetail> {
  return client.request<IssueDetail>(
    `/api/v1/spaces/${encodeURIComponent(spaceId)}/issues/by-number/${number}`,
  );
}

export function updateIssue(
  client: HorsieApiClient,
  issueId: string,
  req: UpdateIssueRequest,
): Promise<Issue> {
  return client.request<Issue>(`/api/v1/issues/${encodeURIComponent(issueId)}`, {
    method: "PATCH",
    body: JSON.stringify(req),
  });
}

export function moveIssue(
  client: HorsieApiClient,
  issueId: string,
  req: MoveIssueRequest,
): Promise<Issue> {
  return client.request<Issue>(`/api/v1/issues/${encodeURIComponent(issueId)}/move`, {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export function reorderIssue(
  client: HorsieApiClient,
  issueId: string,
  req: ReorderIssueRequest,
): Promise<Issue> {
  return client.request<Issue>(`/api/v1/issues/${encodeURIComponent(issueId)}/reorder`, {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export function deleteIssue(client: HorsieApiClient, issueId: string): Promise<OkResponse> {
  return client.request<OkResponse>(`/api/v1/issues/${encodeURIComponent(issueId)}`, {
    method: "DELETE",
  });
}

export function listSpaceLabels(
  client: HorsieApiClient,
  spaceId: string,
): Promise<IssueLabelListResponse> {
  return client.request<IssueLabelListResponse>(
    `/api/v1/spaces/${encodeURIComponent(spaceId)}/labels`,
  );
}

export function createSpaceLabel(
  client: HorsieApiClient,
  spaceId: string,
  req: CreateIssueLabelRequest,
): Promise<IssueLabel> {
  return client.request<IssueLabel>(`/api/v1/spaces/${encodeURIComponent(spaceId)}/labels`, {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export function setIssueLabels(
  client: HorsieApiClient,
  issueId: string,
  labels: string[],
): Promise<Issue> {
  return client.request<Issue>(`/api/v1/issues/${encodeURIComponent(issueId)}/labels`, {
    method: "PUT",
    body: JSON.stringify({ labels }),
  });
}

export function addIssueComment(
  client: HorsieApiClient,
  issueId: string,
  req: CreateIssueCommentRequest,
): Promise<IssueComment> {
  return client.request<IssueComment>(`/api/v1/issues/${encodeURIComponent(issueId)}/comments`, {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export function addIssueLink(
  client: HorsieApiClient,
  issueId: string,
  req: CreateIssueLinkRequest,
): Promise<OkResponse> {
  return client.request<OkResponse>(`/api/v1/issues/${encodeURIComponent(issueId)}/links`, {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export function sendSessionMessage(
  client: HorsieApiClient,
  sessionId: string,
  req: SendMessageRequest,
): Promise<SendMessageResponse> {
  return client.request<SendMessageResponse>(
    `/api/v1/sessions/${encodeURIComponent(sessionId)}/messages`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}
