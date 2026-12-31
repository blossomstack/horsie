import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import type { ProviderConfig } from "../api/settings";
import {
  ProvidersTab,
  buildProviderUpdate,
  createProviderDraft,
  keyDroppedByHostChange,
  originOf,
  rebaseProviderDraft,
} from "../features/settings/ProvidersTab";
import { AppStoreProvider, RouterProvider, ThemeProvider } from "../state";

const kimi: ProviderConfig = {
  id: "anthropic-custom-2",
  name: "Anthropic Compatible 2",
  kind: "CustomAnthropic",
  baseUrl: "",
  apiKeySet: false,
  models: [],
  active: false,
  authStyle: "ApiKey",
  thinkingMode: "Off",
  promptCaching: false,
};

describe("Anthropic-compatible provider drafts", () => {
  it("sends only changed auth, thinking and caching options", () => {
    const d = createProviderDraft(kimi);
    expect(d).toMatchObject({ authStyle: "ApiKey", thinkingMode: "Off", promptCaching: false });
    expect(buildProviderUpdate(kimi, d)).toBeNull();
    expect(
      buildProviderUpdate(kimi, {
        ...d,
        name: "Kimi",
        authStyle: "Bearer",
        thinkingMode: "Budget",
        promptCaching: true,
      }),
    ).toEqual({ name: "Kimi", authStyle: "Bearer", thinkingMode: "Budget", promptCaching: true });
  });

  it("never sends Anthropic options for other kinds", () => {
    const openai: ProviderConfig = { ...kimi, id: "openai-custom-2", kind: "CustomOpenAi" };
    const d = { ...createProviderDraft(openai), authStyle: "Bearer" as const, promptCaching: true };
    expect(buildProviderUpdate(openai, d)).toBeNull();
  });

  it("keeps an unsaved option when the server config refreshes", () => {
    const draft = { ...createProviderDraft(kimi), thinkingMode: "Adaptive" as const };
    const next = { ...kimi, models: ["kimi-k2"], promptCaching: true };
    const rebased = rebaseProviderDraft(draft, kimi, next);
    expect(rebased.thinkingMode).toBe("Adaptive");
    expect(rebased.promptCaching).toBe(true);
  });
});

describe("key dropped on a host change", () => {
  const saved: ProviderConfig = {
    ...kimi,
    baseUrl: "https://api.moonshot.ai/anthropic",
    apiKeySet: true,
    active: true,
  };

  it("compares origins like the server", () => {
    expect(originOf(" https://API.moonshot.ai/anthropic/v1 ")).toBe("https://api.moonshot.ai");
    expect(originOf("http://localhost:4000/v1/")).toBe("http://localhost:4000");
  });

  it("only reports a drop for a host move without a new key", () => {
    const cleared = { ...saved, apiKeySet: false };
    expect(keyDroppedByHostChange(saved, cleared, { baseUrl: "https://evil.example" })).toBe(true);
    expect(keyDroppedByHostChange(saved, cleared, { baseUrl: "https://api.moonshot.ai/v2" })).toBe(false);
    expect(
      keyDroppedByHostChange(saved, saved, { baseUrl: "https://x.example", apiKey: "sk" }),
    ).toBe(false);
    expect(keyDroppedByHostChange(saved, cleared, { apiKey: "" })).toBe(false);
    // Setting a first URL is a host change too.
    const fresh = { ...saved, baseUrl: "" };
    expect(keyDroppedByHostChange(fresh, cleared, { baseUrl: "https://api.deepseek.com" })).toBe(true);
  });

  it("tells the user to re-enter the key and blocks Test on unsaved edits", async () => {
    let current = { ...saved };
    const patches: unknown[] = [];
    const fetchImpl = vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      const method = init?.method ?? "GET";
      const json = (data: unknown, status = 200) =>
        new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
      if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
      if (url.endsWith("/api/v1/provider-configs")) return json({ providers: [current] });
      if (url.endsWith(`/api/v1/provider-configs/${kimi.id}`) && method === "PATCH") {
        const body = JSON.parse(String(init?.body));
        patches.push(body);
        // The server drops the key when the host changes without a new key.
        current = { ...current, ...body, apiKeySet: body.apiKey ? true : false };
        return json(current);
      }
      if (url.endsWith(`/api/v1/provider-configs/${kimi.id}/test-auth`)) {
        return json({ ok: false, message: "HTTP 401 Unauthorized: invalid x-api-key" });
      }
      if (url.endsWith("/api/v1/spaces")) return json({ spaces: [] });
      if (url.endsWith("/api/v1/settings")) return json({});
      if (url.endsWith("/api/v1/providers")) return json({ providers: [] });
      return json({ code: "not_found", message: `unhandled ${url}` }, 404);
    });
    render(
      <ThemeProvider>
        <RouterProvider initialRoute={{ kind: "settings", tab: "providers" }}>
          <AppStoreProvider client={new HorsieApiClient({ fetchImpl })} stream={new HorsieEventStream()}>
            <ProvidersTab />
          </AppStoreProvider>
        </RouterProvider>
      </ThemeProvider>,
    );

    const url = await screen.findByLabelText("Base URL");
    const test = screen.getByRole("button", { name: /Test/ }) as HTMLButtonElement;
    expect(test.disabled).toBe(false);
    fireEvent.change(url, { target: { value: "https://open.bigmodel.cn/api/anthropic" } });
    // Test would check the saved endpoint, not the one typed.
    expect(test.disabled).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() =>
      expect(patches).toEqual([{ baseUrl: "https://open.bigmodel.cn/api/anthropic" }]),
    );
    expect(await screen.findByText(/API key required for the new host:/)).toBeTruthy();
    expect(screen.getByText("API key required for the new host")).toBeTruthy();

    await waitFor(() => expect(test.disabled).toBe(false));
    fireEvent.click(test);
    expect(
      await screen.findByText(
        "Re-enter the API key for the new host. (HTTP 401 Unauthorized: invalid x-api-key)",
      ),
    ).toBeTruthy();
  });
});

describe("ProvidersTab with Anthropic-compatible providers", () => {
  it("adds one by kind and saves its options", async () => {
    const posts: unknown[] = [];
    const patches: unknown[] = [];
    let current = { ...kimi };
    const fetchImpl = vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      const method = init?.method ?? "GET";
      const json = (data: unknown, status = 200) =>
        new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
      if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
      if (url.endsWith("/api/v1/provider-configs") && method === "POST") {
        posts.push(JSON.parse(String(init?.body)));
        return json(current);
      }
      if (url.endsWith("/api/v1/provider-configs")) return json({ providers: [] });
      if (url.endsWith(`/api/v1/provider-configs/${kimi.id}`) && method === "PATCH") {
        const body = JSON.parse(String(init?.body));
        patches.push(body);
        current = { ...current, ...body };
        return json(current);
      }
      if (url.endsWith("/api/v1/spaces")) return json({ spaces: [] });
      if (url.endsWith("/api/v1/settings")) return json({});
      if (url.endsWith("/api/v1/providers")) return json({ providers: [] });
      return json({ code: "not_found", message: `unhandled ${url}` }, 404);
    });
    const client = new HorsieApiClient({ fetchImpl });
    render(
      <ThemeProvider>
        <RouterProvider initialRoute={{ kind: "settings", tab: "providers" }}>
          <AppStoreProvider client={client} stream={new HorsieEventStream()}>
            <ProvidersTab />
          </AppStoreProvider>
        </RouterProvider>
      </ThemeProvider>,
    );

    fireEvent.click(await screen.findByRole("button", { name: /Anthropic-compatible/ }));
    await waitFor(() => expect(posts).toEqual([{ kind: "Anthropic" }]));

    fireEvent.change(await screen.findByLabelText("Auth header"), { target: { value: "Bearer" } });
    fireEvent.change(screen.getByLabelText("Extended thinking"), { target: { value: "Budget" } });
    fireEvent.click(screen.getByRole("switch", { name: /Prompt caching/ }));
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() =>
      expect(patches).toEqual([{ authStyle: "Bearer", thinkingMode: "Budget", promptCaching: true }]),
    );
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: /Prompt caching/ }).getAttribute("aria-checked")).toBe(
        "true",
      ),
    );
  });
});
