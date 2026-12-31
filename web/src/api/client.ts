import type {
  ApiErrorPayload,
  AuthStatusResponse,
  BotListResponse,
  CreateSessionRequest,
  CreateSpaceRequest,
  HealthResponse,
  OkResponse,
  Session,
  SessionListResponse,
  SessionViewResponse,
  Space,
  SpaceListResponse,
  SpaceViewResponse,
  UpdateSessionRequest,
  UpdateSpaceRequest,
  UserInboxListResponse,
} from "./types";

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
  }
}

export interface ApiClientOptions {
  baseUrl?: string;
  onUnauthorized?: () => void;
  fetchImpl?: typeof fetch;
}

export class HorsieApiClient {
  private readonly baseUrl: string;
  private onUnauthorized?: () => void;
  private readonly fetchImpl: typeof fetch;

  constructor(options: ApiClientOptions = {}) {
    this.baseUrl = (options.baseUrl ?? "").replace(/\/+$/, "");
    this.onUnauthorized = options.onUnauthorized;
    this.fetchImpl = options.fetchImpl ?? ((input, init) => globalThis.fetch(input, init));
  }

  setUnauthorizedHandler(handler: (() => void) | undefined): void {
    this.onUnauthorized = handler;
  }

  async request<T>(
    path: string,
    init: RequestInit & { skipUnauthorizedCallback?: boolean } = {},
  ): Promise<T> {
    const { skipUnauthorizedCallback, headers: extraHeaders, ...rest } = init;
    const headers = new Headers(extraHeaders);
    if (rest.body && !(rest.body instanceof FormData) && !headers.has("Content-Type")) {
      headers.set("Content-Type", "application/json");
    }
    if (!headers.has("Accept")) {
      headers.set("Accept", "application/json");
    }

    const res = await this.fetchImpl(`${this.baseUrl}${path}`, {
      ...rest,
      headers,
      credentials: "same-origin",
    });

    if (res.status === 401) {
      if (!skipUnauthorizedCallback) {
        this.onUnauthorized?.();
      }
      const payload = await safeParseJson<ApiErrorPayload>(res);
      throw new ApiError(
        401,
        payload?.code ?? "unauthorized",
        payload?.message ?? "Authentication required",
      );
    }

    if (!res.ok) {
      const payload = await safeParseJson<ApiErrorPayload>(res);
      throw new ApiError(
        res.status,
        payload?.code ?? "http_error",
        payload?.message ?? `Request failed (${res.status})`,
      );
    }

    if (res.status === 204) {
      return undefined as T;
    }

    return (await res.json()) as T;
  }

  // ---- Auth ----

  getAuthStatus(): Promise<AuthStatusResponse> {
    return this.request<AuthStatusResponse>("/api/v1/auth/status", {
      skipUnauthorizedCallback: true,
    });
  }

  login(token: string): Promise<OkResponse> {
    return this.request<OkResponse>("/api/v1/auth/session", {
      method: "POST",
      body: JSON.stringify({ token }),
      skipUnauthorizedCallback: true,
    });
  }

  logout(): Promise<OkResponse> {
    return this.request<OkResponse>("/api/v1/auth/logout", {
      method: "POST",
      skipUnauthorizedCallback: true,
    });
  }

  // ---- Health ----

  getHealth(): Promise<HealthResponse> {
    return this.request<HealthResponse>("/api/v1/health");
  }

  // ---- Spaces ----

  listSpaces(): Promise<SpaceListResponse> {
    return this.request<SpaceListResponse>("/api/v1/spaces");
  }

  getSpace(spaceId: string): Promise<Space> {
    return this.request<Space>(`/api/v1/spaces/${encodeURIComponent(spaceId)}`);
  }

  getSpaceView(spaceId: string, includeArchived = false): Promise<SpaceViewResponse> {
    const qs = includeArchived ? "?include_archived=true" : "";
    return this.request<SpaceViewResponse>(
      `/api/v1/spaces/${encodeURIComponent(spaceId)}/view${qs}`,
    );
  }

  createSpace(req: CreateSpaceRequest): Promise<Space> {
    return this.request<Space>("/api/v1/spaces", {
      method: "POST",
      body: JSON.stringify(req),
    });
  }

  updateSpace(spaceId: string, req: UpdateSpaceRequest): Promise<Space> {
    return this.request<Space>(`/api/v1/spaces/${encodeURIComponent(spaceId)}`, {
      method: "PATCH",
      body: JSON.stringify(req),
    });
  }

  deleteSpace(spaceId: string): Promise<OkResponse> {
    return this.request<OkResponse>(`/api/v1/spaces/${encodeURIComponent(spaceId)}`, {
      method: "DELETE",
    });
  }

  // ---- Sessions ----

  listSessions(spaceId?: string, includeArchived = false): Promise<SessionListResponse> {
    const params = new URLSearchParams();
    if (spaceId) params.set("space_id", spaceId);
    if (includeArchived) params.set("include_archived", "true");
    const qs = params.toString();
    return this.request<SessionListResponse>(`/api/v1/sessions${qs ? `?${qs}` : ""}`);
  }

  getSessionView(sessionId: string): Promise<SessionViewResponse> {
    return this.request<SessionViewResponse>(
      `/api/v1/sessions/${encodeURIComponent(sessionId)}/view`,
    );
  }

  createSession(req: CreateSessionRequest): Promise<Session> {
    return this.request<Session>("/api/v1/sessions", {
      method: "POST",
      body: JSON.stringify(req),
    });
  }

  updateSession(sessionId: string, req: UpdateSessionRequest): Promise<Session> {
    return this.request<Session>(`/api/v1/sessions/${encodeURIComponent(sessionId)}`, {
      method: "PATCH",
      body: JSON.stringify(req),
    });
  }

  archiveSession(sessionId: string): Promise<OkResponse> {
    return this.request<OkResponse>(`/api/v1/sessions/${encodeURIComponent(sessionId)}/archive`, {
      method: "POST",
    });
  }

  deleteSession(sessionId: string): Promise<OkResponse> {
    return this.request<OkResponse>(`/api/v1/sessions/${encodeURIComponent(sessionId)}`, {
      method: "DELETE",
    });
  }

  // ---- Bots ----

  listBots(spaceId?: string): Promise<BotListResponse> {
    const qs = spaceId ? `?space_id=${encodeURIComponent(spaceId)}` : "";
    return this.request<BotListResponse>(`/api/v1/bots${qs}`);
  }

  // ---- User Inbox ----

  listUserInbox(params?: {
    status?: "open" | "done" | "dismissed" | "all";
    spaceId?: string;
    urgency?: string;
    limit?: number;
  }): Promise<UserInboxListResponse> {
    const search = new URLSearchParams();
    if (params?.status) search.set("status", params.status);
    if (params?.spaceId) search.set("space_id", params.spaceId);
    if (params?.urgency) search.set("urgency", params.urgency);
    if (params?.limit != null) search.set("limit", String(params.limit));
    const qs = search.toString();
    return this.request<UserInboxListResponse>(`/api/v1/user-inbox${qs ? `?${qs}` : ""}`);
  }
}

async function safeParseJson<T>(res: Response): Promise<T | null> {
  try {
    return (await res.json()) as T;
  } catch {
    return null;
  }
}

export const apiClient = new HorsieApiClient();
