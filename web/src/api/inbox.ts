import { apiClient, type HorsieApiClient } from "./client";
import type { UserInboxAnswerInput, UserInboxItem, UserInboxListResponse } from "./types";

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

export interface ResolveUserInboxItemRequest {
  status: "done" | "dismissed";
  note?: string;
}

export interface ListUserInboxParams {
  status?: "open" | "done" | "dismissed" | "all";
  spaceId?: string;
  urgency?: string;
  limit?: number;
}

export function listUserInboxItems(
  params?: ListUserInboxParams,
  client: HorsieApiClient = apiClient,
): Promise<UserInboxListResponse> {
  return client.listUserInbox(params);
}

export function resolveUserInboxItem(
  itemId: string,
  req: ResolveUserInboxItemRequest,
  client: HorsieApiClient = apiClient,
): Promise<UserInboxItem> {
  return client.request<UserInboxItem>(
    `/api/v1/user-inbox/${encodeURIComponent(itemId)}/resolve`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}

export interface AnswerUserInboxItemRequest {
  answers: UserInboxAnswerInput[];
  note?: string;
}

/**
 * Saves answers for one or more questions. Partial answers are kept; the item
 * becomes `Done` once every question is answered. 409 = no longer pending.
 */
export function answerUserInboxItem(
  itemId: string,
  req: AnswerUserInboxItemRequest,
  client: HorsieApiClient = apiClient,
): Promise<UserInboxItem> {
  return client.request<UserInboxItem>(
    `/api/v1/user-inbox/${encodeURIComponent(itemId)}/answer`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}

/** "Got it" for `Fyi` items. */
export function acknowledgeUserInboxItem(
  itemId: string,
  note?: string,
  client: HorsieApiClient = apiClient,
): Promise<UserInboxItem> {
  return client.request<UserInboxItem>(
    `/api/v1/user-inbox/${encodeURIComponent(itemId)}/acknowledge`,
    {
      method: "POST",
      body: JSON.stringify(note ? { note } : {}),
    },
  );
}

export function reopenUserInboxItem(
  itemId: string,
  client: HorsieApiClient = apiClient,
): Promise<UserInboxItem> {
  return client.request<UserInboxItem>(
    `/api/v1/user-inbox/${encodeURIComponent(itemId)}/reopen`,
    {
      method: "POST",
    },
  );
}

export function submitApprovalDecision(
  requestId: string,
  decision: ApprovalDecision,
  client: HorsieApiClient = apiClient,
): Promise<BrokerSubmitResponse> {
  const payload: SubmitApprovalDecisionRequest = { decision };
  return client.request<BrokerSubmitResponse>(
    `/api/v1/approvals/${encodeURIComponent(requestId)}/decision`,
    {
      method: "POST",
      body: JSON.stringify(payload),
    },
  );
}

export function submitQuestionAnswer(
  requestId: string,
  req: SubmitQuestionAnswerRequest,
  client: HorsieApiClient = apiClient,
): Promise<BrokerSubmitResponse> {
  return client.request<BrokerSubmitResponse>(
    `/api/v1/questions/${encodeURIComponent(requestId)}/answer`,
    {
      method: "POST",
      body: JSON.stringify(req),
    },
  );
}
