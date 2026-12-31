import { X } from "lucide-react";
import { normalizeHexColor } from "./boardLogic";

interface LabelPillProps {
  name: string;
  color: string;
  size?: "xs" | "sm";
  onRemove?: () => void;
  onClick?: () => void;
  active?: boolean;
  className?: string;
}

export function LabelPill({
  name,
  color,
  size = "xs",
  onRemove,
  onClick,
  active,
  className = "",
}: LabelPillProps) {
  const hex = normalizeHexColor(color);
  const style: React.CSSProperties = {
    backgroundColor: active ? `color-mix(in srgb, ${hex} 24%, transparent)` : `color-mix(in srgb, ${hex} 13%, transparent)`,
    borderColor: active ? hex : `color-mix(in srgb, ${hex} 34%, transparent)`,
  };

  const sizeClasses =
    size === "xs"
      ? "h-[1.25rem] gap-1.5 px-2 text-[0.6875rem] font-medium"
      : "h-[1.5rem] gap-1.5 px-2.5 text-[0.75rem] font-medium";

  const content = (
    <>
      <span
        className="h-1.5 w-1.5 shrink-0 rounded-full"
        style={{ backgroundColor: hex }}
        aria-hidden="true"
      />
      <span className="truncate text-[var(--text-primary)]">{name}</span>
      {onRemove && (
        <button
          type="button"
          onClick={(e) => {
            e.stopPropagation();
            onRemove();
          }}
          aria-label={`Remove label ${name}`}
          className="-mr-0.5 ml-0.5 inline-flex h-3.5 w-3.5 items-center justify-center rounded-full text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-active)] hover:text-[var(--text-primary)]"
        >
          <X className="h-2.5 w-2.5" />
        </button>
      )}
    </>
  );

  if (onClick) {
    return (
      <button
        type="button"
        onClick={onClick}
        style={style}
        className={`inline-flex max-w-[10rem] items-center rounded-full border transition-all hover:brightness-95 dark:hover:brightness-110 ${sizeClasses} ${className}`}
      >
        {content}
      </button>
    );
  }

  return (
    <span
      style={style}
      className={`inline-flex max-w-[10rem] items-center rounded-full border ${sizeClasses} ${className}`}
    >
      {content}
    </span>
  );
}
