import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import type { McpSecret } from "../api/secrets";
import { parseInboxDeepLink, linkButtonLabel } from "../features/inbox/inboxUtils";
import { parseSafeLinkTarget } from "../features/pages/pageUtils";
import { SecretIssueNotice } from "../features/settings/SecretIssueNotice";
import { buildCommandRequest, formatReferenceScope } from "../features/settings/SecretsTab";
import { SettingsView } from "../features/settings/SettingsView";
import {
  AppStoreProvider,
  formatRoute,
  parseRoute,
  RouterProvider,
  ThemeProvider,
  useRouter,
  type AppRoute,
} from "../state";

// Obvious fake; must never appear in the DOM after it is submitted.
const CANARY = "FAKE-CANARY-NOT-A-SECRET-0001";

function space(id: string, name: string, isRoot = false) {
  return {
    id,
    name,
    createdAt: "2026-01-01T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: `/tmp/${id}`,
    isRoot,
    tags: [],
  };
}

function secret(partial: Partial<McpSecret> & { name: string }): McpSecret {
  return {
    spaceId: "sp-a",
    description: "",
    allowPlainHttp: false,
    allowStdioEnv: false,
    sourceKind: "none",
    state: "not_set",
    referencedBy: [],
    createdAt: "2026-12-01T00:00:00Z",
    updatedAt: "2026-12-01T00:00:00Z",
    updatedBy: "user:ui",
    ...partial,
  };
}

const SECRETS: McpSecret[] = [
  secret({
    name: "github.token",
    description: "GitHub MCP",
    origin: "https://api.github.com:443",
    sourceKind: "value",
    valueStore: "keyring",
    state: "ok",
    lastResolvedAt: "2026-12-31T10:00:00Z",
    referencedBy: [
      { scopeId: "space:sp-a", serverName: "github", url: "https://api.github.com/mcp" },
      { scopeId: "bot:bot-9", serverName: "github-bot" },
    ],
  }),
  secret({
    name: "notes.key",
    referencedBy: [{ scopeId: "space:sp-a", serverName: "notes", url: "https://notes.example.com/mcp" }],
  }),
  secret({
    name: "bootstrap.token",
    sourceKind: "value",
    valueStore: "keyring",
    allowStdioEnv: true,
    state: "unknown",
  }),
  secret({
    name: "vault.cmd",
    sourceKind: "command",
    commandArgv: ["op", "read", "op://vault/item/token"],
    commandEnvKeys: ["OP_TOKEN"],
    commandEnvRefs: { OP_TOKEN: "bootstrap.token" },
    commandTimeoutSecs: 10,
    commandTtlSecs: 300,
    state: "error",
    errorCode: "command_timeout",
  }),
];

interface Req {
  method: string;
  path: string;
  body?: unknown;
}

function makeFetch(requests: Req[]) {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = new URL(String(input), "http://localhost");
    const path = url.pathname;
    const method = init?.method ?? "GET";
    const body = init?.body ? JSON.parse(String(init.body)) : undefined;
    const json = (data: unknown, status = 200) =>
      new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
    if (path.startsWith("/api/v1/mcp-secrets")) requests.push({ method, path, body });

    if (path === "/api/v1/auth/status") return json({ authRequired: false, authenticated: true });
    if (path === "/api/v1/health") return json({ status: "ok", version: "0.1.0" });
    if (path === "/api/v1/spaces") {
      return json({ spaces: [space("__root__", "Horsie", true), space("sp-a", "Alpha")] });
    }
    if (path === "/api/v1/bots") {
      return json({
        bots: [
          {
            id: "bot-9",
            spaceId: "sp-a",
            name: "Alpha Bot",
            sessionId: "sess-bot-9",
            thinkingLevel: "Medium",
            createdAt: "2026-01-01T00:00:00Z",
          },
        ],
      });
    }
    if (path.startsWith("/api/v1/sessions")) return json({ sessions: [] });
    if (path.startsWith("/api/v1/user-inbox")) return json({ openCount: 0, items: [] });
    if (path === "/api/v1/settings") {
      return json({
        theme: "system",
        thinkingLevel: "Medium",
        permissionMode: "Ask",
        classifier: { timeoutSecs: 10 },
        archiveRetentionDays: 30,
        maxSubagentsPerSession: 4,
      });
    }
    if (path === "/api/v1/providers") return json({ providers: [] });
    if (path === "/api/v1/mcp-secrets/audit") {
      return json({
        entries: [
          {
            id: 1,
            ts: "2026-12-31T09:00:00Z",
            spaceId: "sp-a",
            name: url.searchParams.get("name") ?? "github.token",
            action: "set_value",
            actorKind: "user",
            actorId: "ui",
            changedFields: ["source"],
            sourceKind: "value",
          },
        ],
      });
    }
    if (path === "/api/v1/mcp-secrets") return json({ secrets: SECRETS, valueStore: "keyring" });

    const m = path.match(/^\/api\/v1\/mcp-secrets\/([^/]+)\/([^/]+)(?:\/(\w+))?$/);
    if (m) {
      const name = decodeURIComponent(m[2]);
      const current = SECRETS.find((s) => s.name === name) ?? secret({ name });
      const sub = m[3];
      if (sub === "test") return json({ ok: false, errorCode: "command_exit_2" });
      if (sub === "value") return json({ ...current, sourceKind: "value", state: "unknown" });
      if (sub === "command") return json({ ...current, sourceKind: "command", state: "unknown" });
      if (sub === "source") return json({ ...current, sourceKind: "none", state: "not_set" });
      if (method === "DELETE") return json({ ok: true });
      if (method === "PUT") return json({ ...current, ...(body as object) });
    }
    return json({ code: "not_found", message: `unhandled ${path}` }, 404);
  });
}

function Routed() {
  const { route } = useRouter();
  if (route.kind !== "settings") return null;
  return (
    <SettingsView
      spaceId={route.spaceId}
      tab={route.tab}
      secretSpaceId={route.secretSpaceId}
      secretName={route.secretName}
    />
  );
}

function renderSecrets(requests: Req[], route: AppRoute) {
  const client = new HorsieApiClient({ fetchImpl: makeFetch(requests) });
  return render(
    <ThemeProvider>
      <RouterProvider initialRoute={route}>
        <AppStoreProvider client={client} stream={new HorsieEventStream()}>
          <Routed />
        </AppStoreProvider>
      </RouterProvider>
    </ThemeProvider>,
  );
}

const SECRETS_ROUTE: AppRoute = { kind: "settings", tab: "secrets", secretSpaceId: "sp-a" };

async function openSecret(name: string) {
  fireEvent.click(await screen.findByRole("button", { name: `Secret ${name}` }));
  return screen.getByTestId(`secret-editor-${name}`);
}

describe("Settings → Secrets", () => {
  beforeEach(() => {
    window.localStorage.clear();
    window.history.replaceState(null, "", "/settings/secrets");
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("lists the space's secrets with state, origin, source, and references", async () => {
    const requests: Req[] = [];
    renderSecrets(requests, SECRETS_ROUTE);

    const gh = await screen.findByTestId("secret-row-github.token");
    expect(within(gh).getByText("OK")).toBeInTheDocument();
    expect(within(gh).getByText(/Resolved/)).toBeInTheDocument();
    expect(within(gh).getByText("https://api.github.com:443")).toBeInTheDocument();
    expect(within(gh).getByText("Value (OS keyring)")).toBeInTheDocument();
    expect(within(gh).getByText("github")).toBeInTheDocument();

    const notes = screen.getByTestId("secret-row-notes.key");
    expect(within(notes).getByText("Not set")).toBeInTheDocument();
    expect(within(notes).getByText("not bound")).toBeInTheDocument();

    const cmd = screen.getByTestId("secret-row-vault.cmd");
    expect(within(cmd).getByText("Failing")).toBeInTheDocument();
    expect(within(cmd).getByText("command_timeout")).toBeInTheDocument();
    expect(within(cmd).getByText(/command timed out/)).toBeInTheDocument();

    expect(within(screen.getByTestId("secret-row-bootstrap.token")).getByText("Unknown")).toBeInTheDocument();
    expect(requests.some((r) => r.method === "GET" && r.path === "/api/v1/mcp-secrets")).toBe(true);
    // Recent changes for the space.
    expect(await screen.findByText("set_value")).toBeInTheDocument();
  });

  it("sets a value via PUT …/value and never renders it afterwards", async () => {
    const requests: Req[] = [];
    renderSecrets(requests, SECRETS_ROUTE);
    const editor = await openSecret("notes.key");

    // Unbound: the origin is suggested from the referencing server, not saved automatically.
    fireEvent.click(within(editor).getByRole("button", { name: "Use suggested origin" }));
    expect(within(editor).getByLabelText("Origin")).toHaveValue("https://notes.example.com:443");

    const input = within(editor).getByLabelText("Value");
    expect(input).toHaveAttribute("type", "password");
    expect(input).toHaveValue("");
    fireEvent.change(input, { target: { value: CANARY } });
    fireEvent.click(within(editor).getByRole("button", { name: "Save value" }));

    await waitFor(() =>
      expect(requests).toContainEqual({
        method: "PUT",
        path: "/api/v1/mcp-secrets/sp-a/notes.key/value",
        body: { value: CANARY },
      }),
    );
    expect(await screen.findByText("Value saved.")).toBeInTheDocument();
    expect(input).toHaveValue("");
    expect(screen.queryByDisplayValue(CANARY)).toBeNull();
    expect(document.body.textContent).not.toContain(CANARY);
    // The origin was never PUT: the user has to confirm it with "Save settings".
    expect(requests.some((r) => r.method === "PUT" && r.path === "/api/v1/mcp-secrets/sp-a/notes.key")).toBe(
      false,
    );
  });

  it("builds the command body with {{secret:}} env references", async () => {
    const requests: Req[] = [];
    renderSecrets(requests, SECRETS_ROUTE);
    const editor = await openSecret("vault.cmd");

    const argv = within(editor).getByLabelText("Command");
    expect(argv).toHaveValue("op\nread\nop://vault/item/token");
    // The existing reference is prefilled from commandEnvRefs.
    expect(within(editor).getByLabelText("Env variable 1")).toHaveValue("OP_TOKEN");
    expect(within(editor).getByLabelText("Env secret 1")).toHaveValue("bootstrap.token");

    fireEvent.change(argv, { target: { value: "infisical\nsecrets\nget\nTOKEN\n--plain\n" } });
    fireEvent.click(within(editor).getByRole("button", { name: "Add env variable" }));
    fireEvent.change(within(editor).getByLabelText("Env variable 2"), {
      target: { value: "INFISICAL_TOKEN" },
    });
    const select = within(editor).getByLabelText("Env secret 2");
    // Only value secrets with "Allow in stdio env" are offered.
    expect(within(select).getAllByRole("option").map((o) => o.textContent)).toEqual([
      "Choose secret…",
      "bootstrap.token",
    ]);
    fireEvent.change(select, { target: { value: "bootstrap.token" } });
    fireEvent.change(within(editor).getByLabelText("Timeout (seconds)"), { target: { value: "20" } });
    fireEvent.click(within(editor).getByRole("button", { name: "Save command" }));

    await waitFor(() =>
      expect(requests).toContainEqual({
        method: "PUT",
        path: "/api/v1/mcp-secrets/sp-a/vault.cmd/command",
        body: {
          argv: ["infisical", "secrets", "get", "TOKEN", "--plain"],
          env: {
            OP_TOKEN: "{{secret:bootstrap.token}}",
            INFISICAL_TOKEN: "{{secret:bootstrap.token}}",
          },
          timeoutSecs: 20,
          ttlSecs: 300,
        },
      }),
    );
  });

  it("shows the error code and hint from Test", async () => {
    const requests: Req[] = [];
    renderSecrets(requests, SECRETS_ROUTE);
    const editor = await openSecret("vault.cmd");
    fireEvent.click(within(editor).getByRole("button", { name: "Test" }));
    const result = await within(editor).findByTestId("secret-test-result");
    expect(result).toHaveTextContent("command_exit_2");
    expect(result).toHaveTextContent("command exited with status 2");
    expect(requests).toContainEqual({
      method: "POST",
      path: "/api/v1/mcp-secrets/sp-a/vault.cmd/test",
      body: undefined,
    });
  });

  it("lists referencing servers in the delete confirmation", async () => {
    const requests: Req[] = [];
    renderSecrets(requests, SECRETS_ROUTE);
    const editor = await openSecret("github.token");
    fireEvent.click(within(editor).getByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("dialog");
    const refs = within(dialog).getByTestId("secret-delete-refs");
    expect(refs).toHaveTextContent("github (space)");
    expect(refs).toHaveTextContent("github-bot (bot Alpha Bot)");
    expect(refs).not.toHaveTextContent("space:sp-a");
    expect(refs).not.toHaveTextContent("bot:bot-9");
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete" }));
    await waitFor(() =>
      expect(requests).toContainEqual({
        method: "DELETE",
        path: "/api/v1/mcp-secrets/sp-a/github.token",
        body: undefined,
      }),
    );
  });

  it("opens the deep-linked secret", async () => {
    const route = parseRoute("/settings/secrets", "?space=sp-a&name=github.token");
    expect(route).toEqual({
      kind: "settings",
      tab: "secrets",
      secretSpaceId: "sp-a",
      secretName: "github.token",
    });
    expect(formatRoute(route)).toBe("/settings/secrets?space=sp-a&name=github.token");

    const link = "horsie://settings/secrets?space=sp-a&name=github.token";
    expect(parseInboxDeepLink(link, [])).toEqual({ type: "route", route });
    expect(parseSafeLinkTarget(link, [])).toEqual({ kind: "route", route });
    expect(linkButtonLabel(link)).toBe("Open Secrets");

    renderSecrets([], route);
    expect(await screen.findByTestId("secret-editor-github.token")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Secret github.token" })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    expect(screen.queryByTestId("secret-editor-notes.key")).toBeNull();
  });

  it("treats malformed or unknown settings links as inert and uses the item's space", () => {
    // Malformed percent-escapes must not throw (URIError) during render.
    expect(() => parseRoute("/settings/%E0%A4%A")).not.toThrow();
    expect(parseInboxDeepLink("horsie://settings/%E0%A4%A", [])).toBeNull();
    expect(parseSafeLinkTarget("horsie://settings/%E0%A4%A", [])).toBeNull();
    expect(parseInboxDeepLink("horsie://settings/bogus", [])).toBeNull();

    // No `space=`: fall back to the inbox item's space.
    expect(parseInboxDeepLink("horsie://settings/secrets?name=notes.key", [], "sp-a")).toEqual({
      type: "route",
      route: { kind: "settings", tab: "secrets", secretSpaceId: "sp-a", secretName: "notes.key" },
    });

    // The button label agrees with routing for legacy and mixed-case links.
    expect(linkButtonLabel("ti://settings/secrets?name=x.y")).toBe("Open Secrets");
    expect(linkButtonLabel("HORSIE://Settings/Secrets")).toBe("Open Secrets");
    expect(parseInboxDeepLink("ti://settings/secrets?space=sp-a", [])).toEqual({
      type: "route",
      route: { kind: "settings", tab: "secrets", secretSpaceId: "sp-a" },
    });
  });

  it("refuses to add a secret whose name already exists", async () => {
    const requests: Req[] = [];
    renderSecrets(requests, SECRETS_ROUTE);
    await screen.findByTestId("secret-row-github.token");
    fireEvent.click(screen.getByRole("button", { name: "Add secret" }));
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "github.token" } });
    const addButtons = screen.getAllByRole("button", { name: "Add secret" });
    fireEvent.click(addButtons[addButtons.length - 1]);
    expect(await screen.findByText(/already exists/)).toBeInTheDocument();
    expect(screen.getByTestId("secret-editor-github.token")).toBeInTheDocument();
    expect(requests.some((r) => r.method === "PUT")).toBe(false);
  });

  it("links an MCP server's secret issue to the Secrets settings", () => {
    let current: AppRoute = { kind: "horsie" };
    function Capture() {
      const { route } = useRouter();
      current = route;
      return null;
    }
    render(
      <RouterProvider initialRoute={{ kind: "horsie" }}>
        <SecretIssueNotice issue={{ spaceId: "sp-a", name: "notes.key", code: "not_set" }} />
        <Capture />
      </RouterProvider>,
    );
    expect(screen.getByText(/is not set/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Open Secrets settings" }));
    expect(current).toEqual({
      kind: "settings",
      tab: "secrets",
      secretSpaceId: "sp-a",
      secretName: "notes.key",
    });
  });

  it("enforces the server 86400 max on Cache TTL validation", () => {
    expect(
      buildCommandRequest({
        argv: "/usr/bin/op\nread",
        env: [],
        timeoutSecs: "10",
        ttlSecs: "86400",
      }).ttlSecs,
    ).toBe(86400);
    expect(() =>
      buildCommandRequest({
        argv: "/usr/bin/op\nread",
        env: [],
        timeoutSecs: "10",
        ttlSecs: "86401",
      }),
    ).toThrow(/86400/);
  });

  it("formats friendly reference scope labels", () => {
    expect(formatReferenceScope("space:sp-a")).toBe("space");
    expect(formatReferenceScope("bot:bot-9", { id: "bot-9", name: "Alpha Bot" })).toBe("bot Alpha Bot");
    expect(formatReferenceScope("bot:bot-other", { id: "bot-9", name: "Alpha Bot" })).toBe("bot bot-other");
  });
});
