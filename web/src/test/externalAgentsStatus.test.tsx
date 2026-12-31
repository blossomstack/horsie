import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import type { RuntimeProbeInfo } from "../api/settings";
import { runtimeProbeStatus } from "../features/settings/settingsLogic";
import { InlineBanner } from "../features/settings/shared";

function probe(overrides: Partial<RuntimeProbeInfo>): RuntimeProbeInfo {
  return { runtimeId: "claude_code", available: false, discoveredModels: [], ...overrides };
}

function bannerIcon(tone: "error" | "warning" | "success" | "info"): string | null {
  const { container } = render(<InlineBanner tone={tone} message="msg" />);
  return container.querySelector("[data-icon]")?.getAttribute("data-icon") ?? null;
}

describe("runtimeProbeStatus", () => {
  it("is neutral while loading and when the probe result is unknown", () => {
    expect(runtimeProbeStatus(undefined, true)).toMatchObject({
      kind: "loading",
      badgeTone: "neutral",
      bannerTone: null,
    });
    // Re-probing hides the previous result instead of showing a stale badge.
    expect(runtimeProbeStatus(probe({ error: "not found" }), true)).toMatchObject({ kind: "loading" });
    expect(runtimeProbeStatus(undefined, false)).toMatchObject({
      kind: "unknown",
      badgeTone: "neutral",
      bannerTone: null,
    });
  });

  it("is success only when the CLI is available", () => {
    const s = runtimeProbeStatus(probe({ available: true, resolvedBinaryPath: "/bin/claude", version: "2.0" }), false);
    expect(s).toMatchObject({ kind: "detected", label: "Detected", badgeTone: "success", bannerTone: null });
  });

  it("warns about a non-fatal error on an available CLI", () => {
    const s = runtimeProbeStatus(
      probe({ runtimeId: "pi", available: true, resolvedBinaryPath: "/bin/pi", error: "list-models failed" }),
      false,
    );
    expect(s).toMatchObject({ kind: "detectedWithWarning", badgeTone: "success", bannerTone: "warning" });
  });

  it("warns when the CLI is not found", () => {
    const s = runtimeProbeStatus(
      probe({ error: "Claude Code CLI ('claude') not found in PATH or common install locations." }),
      false,
    );
    expect(s).toMatchObject({ kind: "notFound", label: "Not found", badgeTone: "warning", bannerTone: "warning" });
    expect(runtimeProbeStatus(probe({}), false)).toMatchObject({ kind: "notFound", bannerTone: null });
  });

  it("warns when the probe timed out", () => {
    const s = runtimeProbeStatus(probe({ error: "Runtime probe timed out after 10s." }), false);
    expect(s).toMatchObject({ kind: "timedOut", badgeTone: "warning", bannerTone: "warning" });
    const slow = runtimeProbeStatus(
      probe({ resolvedBinaryPath: "/bin/claude", error: "`claude --version` failed: Command timed out after 5s." }),
      false,
    );
    expect(slow).toMatchObject({ kind: "timedOut", badgeTone: "warning" });
  });

  it("reports an error when the resolved CLI fails its version check", () => {
    const s = runtimeProbeStatus(
      probe({ resolvedBinaryPath: "/bin/claude", error: "'claude --version' failed: exit 1" }),
      false,
    );
    expect(s).toMatchObject({ kind: "error", label: "Error", badgeTone: "danger", bannerTone: "error" });
  });

  it("never pairs a failure with the success check icon", () => {
    const failures = [
      probe({ error: "not found" }),
      probe({ error: "Runtime probe timed out after 10s." }),
      probe({ resolvedBinaryPath: "/bin/claude", error: "boom" }),
      probe({ available: true, error: "list-models failed" }),
    ];
    for (const p of failures) {
      const { bannerTone } = runtimeProbeStatus(p, false);
      expect(bannerTone).not.toBeNull();
      expect(bannerIcon(bannerTone!)).not.toBe("check");
    }
  });
});

describe("InlineBanner icons", () => {
  it("maps each tone to its icon", () => {
    expect(bannerIcon("success")).toBe("check");
    expect(bannerIcon("warning")).toBe("alert-triangle");
    expect(bannerIcon("error")).toBe("alert-circle");
    expect(bannerIcon("info")).toBe("info");
  });
});
