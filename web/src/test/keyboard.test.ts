import { describe, expect, it } from "vitest";
import { isEditableTarget, yieldsToEditable } from "../utils/keyboard";

function el(html: string): HTMLElement {
  const host = document.createElement("div");
  host.innerHTML = html;
  return host.firstElementChild as HTMLElement;
}

describe("isEditableTarget", () => {
  it("accepts text fields and contenteditable", () => {
    expect(isEditableTarget(el("<textarea></textarea>"))).toBe(true);
    expect(isEditableTarget(el('<input type="text" />'))).toBe(true);
    expect(isEditableTarget(el('<input type="search" />'))).toBe(true);
    expect(isEditableTarget(el('<div contenteditable="true"><span>x</span></div>').firstElementChild)).toBe(true);
  });

  it("rejects non-text controls, read-only fields and plain elements", () => {
    expect(isEditableTarget(el('<input type="checkbox" />'))).toBe(false);
    expect(isEditableTarget(el("<textarea readonly></textarea>"))).toBe(false);
    expect(isEditableTarget(el('<input type="text" disabled />'))).toBe(false);
    expect(isEditableTarget(el('<div contenteditable="false"></div>'))).toBe(false);
    expect(isEditableTarget(el("<button>x</button>"))).toBe(false);
    expect(isEditableTarget(null)).toBe(false);
    expect(isEditableTarget(window)).toBe(false);
  });
});

describe("yieldsToEditable", () => {
  const press = (target: EventTarget, init: KeyboardEventInit, mac: boolean) => {
    let result = false;
    target.addEventListener("keydown", (e) => (result = yieldsToEditable(e as KeyboardEvent, mac)), {
      once: true,
    });
    target.dispatchEvent(new KeyboardEvent("keydown", init));
    return result;
  };

  it("on macOS yields Ctrl combos inside a field but not Cmd combos or outside fields", () => {
    const field = el("<textarea></textarea>");
    expect(press(field, { key: "b", ctrlKey: true }, true)).toBe(true);
    expect(press(field, { key: "k", metaKey: true }, true)).toBe(false);
    expect(press(el("<div></div>"), { key: "b", ctrlKey: true }, true)).toBe(false);
  });

  it("never yields where Ctrl is the app modifier (Windows / Linux)", () => {
    expect(press(el("<textarea></textarea>"), { key: "k", ctrlKey: true }, false)).toBe(false);
  });

  it("treats date pickers as non-text", () => {
    expect(isEditableTarget(el('<input type="date" />'))).toBe(false);
  });
});
