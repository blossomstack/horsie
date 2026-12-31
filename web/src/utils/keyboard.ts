/** Input types without free-text editing (pickers, buttons, toggles). */
const NON_TEXT_INPUT_TYPES = new Set([
  "button",
  "checkbox",
  "color",
  "date",
  "datetime-local",
  "file",
  "hidden",
  "image",
  "month",
  "radio",
  "range",
  "reset",
  "submit",
  "time",
  "week",
]);

/** `true` when `target` is a text field, textarea or contenteditable that takes typed text. */
export function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (target instanceof HTMLTextAreaElement) return !target.readOnly && !target.disabled;
  if (target instanceof HTMLInputElement) {
    return !NON_TEXT_INPUT_TYPES.has(target.type) && !target.readOnly && !target.disabled;
  }
  if (target.isContentEditable) return true;
  // jsdom doesn't implement `isContentEditable`.
  return target.closest('[contenteditable]:not([contenteditable="false"])') !== null;
}

export function isMacPlatform(): boolean {
  if (typeof navigator === "undefined") return false;
  const nav = navigator as Navigator & { userAgentData?: { platform?: string } };
  const platform = nav.userAgentData?.platform || nav.platform || "";
  return /mac|iphone|ipad|ipod/i.test(platform);
}

/**
 * Whether a Ctrl-based global shortcut should yield to the focused text field. On macOS,
 * Ctrl+B / Ctrl+K are standard (emacs-style) editing keys there, and ⌘ is the app modifier;
 * elsewhere Ctrl *is* the app modifier, so the shortcut fires.
 */
export function yieldsToEditable(e: KeyboardEvent, mac: boolean = isMacPlatform()): boolean {
  return mac && e.ctrlKey && !e.metaKey && isEditableTarget(e.target);
}
