// Sizes designed in px at the default UI text size (1rem = 16px). Expressing them in rem lets
// them follow the text size setting (state/fontSize.ts), which scales the root font-size.

/** `px` at the default size, as a CSS rem length. */
export function pxToRem(px: number): string {
  return `${px / 16}rem`;
}

/** Ratio of the current root font-size to the default, for sizes computed in JS px. */
export function uiScale(): number {
  const rootPx = parseFloat(getComputedStyle(document.documentElement).fontSize);
  return Number.isFinite(rootPx) && rootPx > 0 ? rootPx / 16 : 1;
}
