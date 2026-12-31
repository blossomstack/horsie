import { apiClient, type HorsieApiClient } from "./client";

export interface CommsAttachment {
  id: string;
  filename: string;
  mimeType: string;
  sizeBytes: number;
  url: string;
  isImage: boolean;
}

export interface UploadCommsAttachmentResponse {
  attachment: CommsAttachment;
}

export interface CommsFeedItem {
  id: string;
  sourceKind: string;
  createdAt: string;
  senderType: string;
  senderName: string;
  senderIcon?: string;
  senderSpaceId?: string;
  senderSpaceName?: string;
  recipientAlias: string;
  recipientSpaceId?: string;
  recipientSpaceName?: string;
  recipientSessionId?: string;
  recipientSessionTitle?: string;
  subject?: string;
  body: string;
  kind?: string;
  threadId?: string;
  hopCount?: number;
  attachments?: CommsAttachment[];
  senderAvatarUrl?: string;
  routedBy?: string;
}

export interface CommsFeedResponse {
  items: CommsFeedItem[];
}

export interface SendCommsMessageRequest {
  targetSpaceId?: string;
  targetSpaceIds?: string[];
  targetAlias?: string;
  broadcastAll?: boolean;
  message: string;
  attachmentIds?: string[];
}

export interface CommsSendDelivery {
  sessionId: string;
  spaceId: string;
  spaceName: string;
  deliveryMode: string;
  item: CommsFeedItem;
}

export interface SendCommsMessageResponse {
  ok: boolean;
  deliveries: CommsSendDelivery[];
  routedBy?: string;
  routedTargets?: string[];
  confidence?: string;
  ambiguous?: boolean;
  suggestedTargets?: string[];
  routingReason?: string;
}

export interface ListCommsFeedParams {
  spaceId?: string;
  threadId?: string;
  limit?: number;
  signal?: AbortSignal;
}

/**
 * Sanitize a filename so it is safe to send in an HTTP header (`X-Filename`).
 * Replaces non-ASCII / control characters with `_` so `fetch` never throws a TypeError.
 */
export function sanitizeHeaderFilename(filename: string): string {
  const cleaned = filename
    .replace(/[\r\n\0]/g, "")
    .replace(/[^\x20-\x7E]/g, "_")
    .trim();
  return cleaned || "attachment";
}

export function listCommsFeed(
  params?: ListCommsFeedParams,
  client: HorsieApiClient = apiClient,
): Promise<CommsFeedResponse> {
  const search = new URLSearchParams();
  if (params?.spaceId) search.set("space_id", params.spaceId);
  if (params?.threadId) search.set("thread_id", params.threadId);
  if (params?.limit != null) search.set("limit", String(params.limit));
  const qs = search.toString();
  return client.request<CommsFeedResponse>(
    `/api/v1/comms/feed${qs ? `?${qs}` : ""}`,
    params?.signal ? { signal: params.signal } : undefined,
  );
}

export function sendCommsMessage(
  req: SendCommsMessageRequest,
  client: HorsieApiClient = apiClient,
): Promise<SendCommsMessageResponse> {
  return client.request<SendCommsMessageResponse>("/api/v1/comms/send", {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export function uploadCommsAttachment(
  file: Blob,
  filename: string,
  client: HorsieApiClient = apiClient,
): Promise<UploadCommsAttachmentResponse> {
  const mimeType = file.type || "application/octet-stream";
  return client.request<UploadCommsAttachmentResponse>("/api/v1/comms/attachments", {
    method: "POST",
    headers: {
      "Content-Type": mimeType,
      "X-Filename": sanitizeHeaderFilename(filename),
    },
    body: file,
  });
}
