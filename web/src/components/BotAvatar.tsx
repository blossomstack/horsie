import { useEffect, useState } from "react";
import type { Bot } from "../api";
import { pxToRem } from "../utils/rem";

interface BotAvatarProps {
  bot?: Bot;
  fallbackLabel?: string;
  size?: number;
  className?: string;
}

export function BotAvatar({ bot, fallbackLabel, size = 20, className = "" }: BotAvatarProps) {
  const [imgFailed, setImgFailed] = useState(false);

  const src =
    bot?.avatarUrl ||
    (bot?.hasAvatar ? `/api/v1/bots/${encodeURIComponent(bot.id)}/avatar` : undefined);

  useEffect(() => {
    setImgFailed(false);
  }, [src]);

  if (src && !imgFailed) {
    return (
      <img
        src={src}
        alt={bot?.name ?? fallbackLabel ?? "Bot avatar"}
        width={size}
        height={size}
        onError={() => setImgFailed(true)}
        style={{ width: pxToRem(size), height: pxToRem(size) }}
        className={`shrink-0 rounded-full object-cover ring-1 ring-[var(--border-subtle)] ${className}`}
      />
    );
  }

  const emoji = bot?.icon?.trim();
  const initial = (fallbackLabel ?? bot?.name ?? "H").trim().charAt(0).toUpperCase() || "H";

  return (
    <span
      aria-hidden="true"
      style={{
        width: pxToRem(size),
        height: pxToRem(size),
        fontSize: pxToRem(Math.max(10, Math.round(size * 0.56))),
      }}
      className={`inline-flex shrink-0 items-center justify-center rounded-full bg-[var(--bg-active)] text-[var(--text-secondary)] font-medium select-none ${className}`}
    >
      {emoji || initial}
    </span>
  );
}
