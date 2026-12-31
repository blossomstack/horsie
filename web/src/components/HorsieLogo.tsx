export function HorsieLogo({ size = 28 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 64 64"
      fill="none"
      aria-hidden="true"
      // rem so the logo follows the UI text size (size is px at the default size).
      style={{ width: `${size / 16}rem`, height: `${size / 16}rem` }}
      className="shrink-0"
    >
      <rect width="64" height="64" rx="16" fill="currentColor" className="text-[var(--text-primary)]" />
      <path
        d="M20 46V27c0-6.5 4.8-12 12-12 3.2 0 6 1.1 8.2 3l4.3-2.5-1.5 6c1.3 2 2 4.3 2 6.8 0 4.6-2.4 7.7-6.5 8.7l-4.5 1.1V46h-4.5V35.2l6.2-1.5c2.2-.5 3.3-1.8 3.3-4 0-3.2-2.2-5.7-5.5-5.7-3.6 0-6 2.5-6 6.2V46H20Z"
        fill="var(--bg-canvas)"
      />
      <circle cx="37.5" cy="25.5" r="2.5" fill="var(--accent)" />
    </svg>
  );
}
