import { render, screen } from "@testing-library/react";
import { lazy } from "react";
import { describe, expect, it, vi } from "vitest";
import { LazyView } from "../features/registry";
import { shouldReloadForChunkError } from "../utils/chunkReload";

describe("LazyView", () => {
  it("shows a Reload button instead of a blank app when a chunk fails to load", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    const Broken = lazy(() =>
      Promise.reject(new TypeError("Failed to fetch dynamically imported module")),
    );
    render(
      <LazyView>
        <Broken />
      </LazyView>,
    );
    expect(await screen.findByRole("alert")).toHaveTextContent("couldn't be loaded");
    expect(screen.getByRole("button", { name: /reload/i })).toBeInTheDocument();
    warn.mockRestore();
    error.mockRestore();
  });
});

describe("shouldReloadForChunkError", () => {
  it("reloads once, then not again within the guard window", () => {
    const storage = window.sessionStorage;
    storage.clear();
    expect(shouldReloadForChunkError(1_000_000, storage)).toBe(true);
    expect(shouldReloadForChunkError(1_005_000, storage)).toBe(false);
    // A later redeploy in the same tab may reload again.
    expect(shouldReloadForChunkError(1_100_000, storage)).toBe(true);
    storage.clear();
  });
});
