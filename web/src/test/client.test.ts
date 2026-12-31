import { describe, expect, it, vi } from "vitest";
import { ApiError, HorsieApiClient } from "../api/client";

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("HorsieApiClient", () => {
  it("sends credentials: same-origin and parses camelCase responses", async () => {
    const fetchMock = vi.fn<typeof fetch>().mockResolvedValueOnce(
      jsonResponse({ authRequired: true, authenticated: false }),
    );
    const client = new HorsieApiClient({ fetchImpl: fetchMock });

    const status = await client.getAuthStatus();
    expect(status).toEqual({ authRequired: true, authenticated: false });
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/auth/status",
      expect.objectContaining({ credentials: "same-origin" }),
    );
  });

  it("invokes onUnauthorized on 401 from protected endpoints", async () => {
    const onUnauthorized = vi.fn();
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(
        jsonResponse({ code: "unauthorized", message: "missing token" }, 401),
      );
    const client = new HorsieApiClient({ fetchImpl: fetchMock, onUnauthorized });

    await expect(client.listSpaces()).rejects.toThrow(ApiError);
    expect(onUnauthorized).toHaveBeenCalledTimes(1);
  });

  it("does not invoke onUnauthorized on 401 from login", async () => {
    const onUnauthorized = vi.fn();
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(
        jsonResponse({ code: "unauthorized", message: "invalid server token" }, 401),
      );
    const client = new HorsieApiClient({ fetchImpl: fetchMock, onUnauthorized });

    await expect(client.login("bad-token")).rejects.toMatchObject({
      status: 401,
      code: "unauthorized",
    });
    expect(onUnauthorized).not.toHaveBeenCalled();
  });
});
