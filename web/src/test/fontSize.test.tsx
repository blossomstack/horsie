import { act, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { radioGroupKeyDown } from "../features/settings/shared";
import {
  applyFontSize,
  FONT_SIZE_OPTIONS,
  FONT_SIZE_STORAGE_KEY,
  initFontSize,
  readStoredFontSize,
  useFontSize,
} from "../state";

function TextSizeControl() {
  const [size, setSize] = useFontSize();
  return (
    <div
      role="radiogroup"
      aria-label="Text size"
      onKeyDown={(e) =>
        radioGroupKeyDown(e, FONT_SIZE_OPTIONS.map((o) => o.value), size, setSize)
      }
    >
      {FONT_SIZE_OPTIONS.map((o) => (
        <button
          key={o.value}
          type="button"
          role="radio"
          aria-checked={size === o.value}
          tabIndex={size === o.value ? 0 : -1}
          onClick={() => setSize(o.value)}
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}

describe("UI text size", () => {
  beforeEach(() => {
    window.localStorage.clear();
    delete document.documentElement.dataset.fontSize;
  });
  afterEach(() => {
    delete document.documentElement.dataset.fontSize;
  });

  it("defaults to the default size, ignoring missing or unknown stored values", () => {
    expect(readStoredFontSize()).toBe("default");
    window.localStorage.setItem(FONT_SIZE_STORAGE_KEY, "huge");
    expect(readStoredFontSize()).toBe("default");
    window.localStorage.setItem(FONT_SIZE_STORAGE_KEY, "xlarge");
    expect(readStoredFontSize()).toBe("xlarge");
  });

  it("applies a size as html[data-font-size]; default clears it", () => {
    applyFontSize("large");
    expect(document.documentElement.dataset.fontSize).toBe("large");
    applyFontSize("default");
    expect(document.documentElement.dataset.fontSize).toBeUndefined();
  });

  it("initFontSize applies the stored size before anything renders", () => {
    window.localStorage.setItem(FONT_SIZE_STORAGE_KEY, "small");
    initFontSize();
    expect(document.documentElement.dataset.fontSize).toBe("small");
  });

  it("the setter applies immediately and persists across reloads", () => {
    render(<TextSizeControl />);
    expect(screen.getByRole("radio", { name: "Default" })).toHaveAttribute("aria-checked", "true");

    fireEvent.click(screen.getByRole("radio", { name: "Extra large" }));
    expect(document.documentElement.dataset.fontSize).toBe("xlarge");
    expect(window.localStorage.getItem(FONT_SIZE_STORAGE_KEY)).toBe("xlarge");
    expect(screen.getByRole("radio", { name: "Extra large" })).toHaveAttribute("aria-checked", "true");

    // A fresh mount (page reload) reads the stored value.
    const { result } = renderHook(() => useFontSize());
    expect(result.current[0]).toBe("xlarge");

    fireEvent.click(screen.getByRole("radio", { name: "Default" }));
    expect(document.documentElement.dataset.fontSize).toBeUndefined();
    expect(window.localStorage.getItem(FONT_SIZE_STORAGE_KEY)).toBeNull();
  });

  it("arrow keys move the selection (ARIA radio group)", () => {
    render(<TextSizeControl />);
    const current = screen.getByRole("radio", { name: "Default" });
    current.focus();
    fireEvent.keyDown(current, { key: "ArrowRight" });
    expect(screen.getByRole("radio", { name: "Large" })).toHaveAttribute("aria-checked", "true");
    expect(screen.getByRole("radio", { name: "Large" })).toHaveFocus();
    expect(document.documentElement.dataset.fontSize).toBe("large");
    fireEvent.keyDown(screen.getByRole("radio", { name: "Large" }), { key: "Home" });
    expect(screen.getByRole("radio", { name: "Small" })).toHaveAttribute("aria-checked", "true");
    fireEvent.keyDown(screen.getByRole("radio", { name: "Small" }), { key: "ArrowLeft" });
    expect(screen.getByRole("radio", { name: "Extra large" })).toHaveAttribute("aria-checked", "true");
  });

  it("follows a change made in another tab", () => {
    const { result } = renderHook(() => useFontSize());
    window.localStorage.setItem(FONT_SIZE_STORAGE_KEY, "large");
    act(() => {
      window.dispatchEvent(new StorageEvent("storage", { key: FONT_SIZE_STORAGE_KEY, newValue: "large" }));
    });
    expect(result.current[0]).toBe("large");
  });

  it("offers Small through Extra large, 14–20px at a 16px browser default", () => {
    expect(FONT_SIZE_OPTIONS.map((o) => [o.label, o.rootPx])).toEqual([
      ["Small", 14],
      ["Default", 16],
      ["Large", 18],
      ["Extra large", 20],
    ]);
  });
});
