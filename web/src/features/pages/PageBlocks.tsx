import { useState } from "react";
import {
  AlertCircle,
  AlertTriangle,
  Check,
  ImageOff,
  Info,
  Lightbulb,
  MessageSquarePlus,
  X,
  ZoomIn,
} from "lucide-react";
import type { Space } from "../../api";
import type {
  CalloutBlock,
  ChoiceBlock,
  ImageBlock,
  MetricsBlock,
  PageBlock,
  PageBlockResponse,
} from "../../api/pages";
import type { AppRoute } from "../../state";
import type { PageLightboxImage } from "./PageImageLightbox";
import { PageMarkdown } from "./PageMarkdown";
import { isSafePageAssetUrl } from "./pageUtils";

interface PageBlockRendererProps {
  block: PageBlock;
  sectionTitle: string;
  response?: PageBlockResponse;
  readOnly: boolean;
  validationError?: string;
  spaces: Space[];
  fallbackSpaceId?: string;
  onNavigate: (route: AppRoute) => void;
  onUpdateResponse: (blockId: string, next: PageBlockResponse) => void;
  onOpenImage: (image: PageLightboxImage) => void;
  onAskContext: (contextLabel: string) => void;
}

export function PageBlockRenderer({
  block,
  sectionTitle,
  response,
  readOnly,
  validationError,
  spaces,
  fallbackSpaceId,
  onNavigate,
  onUpdateResponse,
  onOpenImage,
  onAskContext,
}: PageBlockRendererProps) {
  switch (block.type) {
    case "Markdown":
      return (
        <div className="py-0.5">
          <PageMarkdown
            content={block.value.content}
            spaces={spaces}
            fallbackSpaceId={fallbackSpaceId}
            onNavigate={onNavigate}
          />
        </div>
      );
    case "Callout":
      return (
        <CalloutBlockView
          block={block.value}
          spaces={spaces}
          fallbackSpaceId={fallbackSpaceId}
          onNavigate={onNavigate}
        />
      );
    case "Metrics":
      return <MetricsBlockView block={block.value} />;
    case "Image":
      return <ImageBlockView block={block.value} onOpenImage={onOpenImage} />;
    case "Choice":
      return (
        <ChoiceBlockView
          block={block.value}
          sectionTitle={sectionTitle}
          response={response}
          readOnly={readOnly}
          validationError={validationError}
          onUpdate={(next) => onUpdateResponse(block.value.id, next)}
          onAskContext={onAskContext}
        />
      );
  }
}

function CalloutBlockView({
  block,
  spaces,
  fallbackSpaceId,
  onNavigate,
}: {
  block: CalloutBlock;
  spaces: Space[];
  fallbackSpaceId?: string;
  onNavigate: (route: AppRoute) => void;
}) {
  const toneStyles = {
    Info: {
      container:
        "border-[var(--accent)]/25 bg-[var(--accent-soft)]/70",
      iconWrap: "text-[var(--accent-text)]",
      title: "text-[var(--text-primary)]",
      Icon: Info,
    },
    Tip: {
      container:
        "border-emerald-500/25 bg-emerald-500/10",
      iconWrap: "text-emerald-600 dark:text-emerald-400",
      title: "text-[var(--text-primary)]",
      Icon: Lightbulb,
    },
    Warning: {
      container:
        "border-[var(--status-warning-border)] bg-[var(--status-warning-bg)]",
      iconWrap: "text-[var(--status-warning)]",
      title: "text-[var(--status-warning-text)]",
      Icon: AlertTriangle,
    },
  }[block.tone];

  const Icon = toneStyles.Icon;

  return (
    <aside
      data-callout-tone={block.tone.toLowerCase()}
      className={`rounded-xl border px-4 py-3.5 ${toneStyles.container}`}
    >
      <div className="flex items-start gap-3">
        <span className={`mt-0.5 shrink-0 ${toneStyles.iconWrap}`} aria-hidden="true">
          <Icon className="h-4 w-4" />
        </span>
        <div className="min-w-0 flex-1 space-y-1">
          {block.title && (
            <div className={`text-[0.84375rem] font-semibold tracking-tight ${toneStyles.title}`}>
              {block.title}
            </div>
          )}
          <PageMarkdown
            content={block.content}
            spaces={spaces}
            fallbackSpaceId={fallbackSpaceId}
            onNavigate={onNavigate}
            compact
          />
        </div>
      </div>
    </aside>
  );
}

function MetricsBlockView({ block }: { block: MetricsBlock }) {
  const gridCols =
    block.items.length === 1
      ? "grid-cols-1"
      : block.items.length === 2
        ? "grid-cols-1 sm:grid-cols-2"
        : "grid-cols-1 sm:grid-cols-2 lg:grid-cols-3";

  return (
    <div className={`grid gap-3 ${gridCols}`}>
      {block.items.map((item, idx) => (
        <div
          key={`${block.id}-m-${idx}`}
          className="flex flex-col justify-between rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-4 py-3.5 shadow-[var(--shadow-sm)]"
        >
          <div className="text-[0.71875rem] font-medium uppercase tracking-wider text-[var(--text-muted)]">
            {item.label}
          </div>
          <div className="mt-1.5 text-[1.375rem] font-semibold tracking-tight text-[var(--text-primary)] tabular-nums">
            {item.value}
          </div>
          {item.caption && (
            <div className="mt-1 text-[0.75rem] leading-snug text-[var(--text-secondary)]">
              {item.caption}
            </div>
          )}
        </div>
      ))}
    </div>
  );
}

function ImageBlockView({
  block,
  onOpenImage,
}: {
  block: ImageBlock;
  onOpenImage: (image: PageLightboxImage) => void;
}) {
  const [failed, setFailed] = useState(false);
  const safeUrl = isSafePageAssetUrl(block.assetUrl);
  const altText = block.alt || block.caption || "Page image";

  if (!safeUrl || failed) {
    return (
      <figure className="overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-6 text-center">
        <div className="mx-auto flex h-10 w-10 items-center justify-center rounded-full bg-[var(--bg-active)] text-[var(--text-muted)]">
          <ImageOff className="h-4 w-4" />
        </div>
        <p className="mt-2 text-[0.78125rem] text-[var(--text-secondary)]">
          {!safeUrl ? "Unsupported image URL" : "Image could not be loaded"}
        </p>
        {block.caption && (
          <figcaption className="mt-1 text-[0.75rem] text-[var(--text-muted)]">
            {block.caption}
          </figcaption>
        )}
      </figure>
    );
  }

  return (
    <figure className="overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] shadow-[var(--shadow-sm)]">
      <button
        type="button"
        onClick={() =>
          onOpenImage({
            url: block.assetUrl,
            alt: altText,
            caption: block.caption,
          })
        }
        aria-label={`Zoom image: ${altText}`}
        className="group relative block w-full overflow-hidden bg-[var(--bg-rail-space)] text-left"
      >
        <img
          src={block.assetUrl}
          alt={altText}
          loading="lazy"
          onError={() => setFailed(true)}
          className="mx-auto max-h-[28.75rem] w-full object-contain transition-transform duration-200 group-hover:scale-[1.008]"
        />
        <span className="pointer-events-none absolute right-3 top-3 inline-flex items-center gap-1 rounded-full bg-black/65 px-2.5 py-1 text-[0.71875rem] font-medium text-white opacity-0 backdrop-blur-xs transition-opacity group-hover:opacity-100">
          <ZoomIn className="h-3.5 w-3.5" />
          Zoom
        </span>
      </button>
      {block.caption && (
        <figcaption className="border-t border-[var(--border-subtle)] px-4 py-2.5 text-[0.78125rem] text-[var(--text-secondary)]">
          {block.caption}
        </figcaption>
      )}
    </figure>
  );
}

function ChoiceBlockView({
  block,
  sectionTitle,
  response,
  readOnly,
  validationError,
  onUpdate,
  onAskContext,
}: {
  block: ChoiceBlock;
  sectionTitle: string;
  response?: PageBlockResponse;
  readOnly: boolean;
  validationError?: string;
  onUpdate: (next: PageBlockResponse) => void;
  onAskContext: (contextLabel: string) => void;
}) {
  const selected = response?.selected ?? [];
  const confirmed = response?.confirmed;
  const textValue = response?.text ?? "";
  const noteValue = response?.note ?? "";

  const selectSingle = (optionId: string) => {
    if (readOnly) return;
    onUpdate({
      ...response,
      selected: [optionId],
    });
  };

  const toggleMulti = (optionId: string) => {
    if (readOnly) return;
    const exists = selected.includes(optionId);
    const nextSelected = exists
      ? selected.filter((id) => id !== optionId)
      : [...selected, optionId];
    onUpdate({
      ...response,
      selected: nextSelected,
    });
  };

  const setConfirm = (val: boolean) => {
    if (readOnly) return;
    onUpdate({
      ...response,
      confirmed: val,
    });
  };

  const setText = (val: string) => {
    if (readOnly) return;
    onUpdate({
      ...response,
      text: val,
    });
  };

  const setNote = (val: string) => {
    if (readOnly) return;
    onUpdate({
      ...response,
      note: val,
    });
  };

  return (
    <section
      id={`choice-block-${block.id}`}
      data-choice-id={block.id}
      aria-invalid={Boolean(validationError) || undefined}
      className={`rounded-2xl border p-4 sm:p-5 transition-colors ${
        validationError
          ? "border-[var(--status-danger-border)] bg-[var(--status-danger-bg)]/40"
          : "border-[var(--border-subtle)] bg-[var(--bg-surface)] shadow-[var(--shadow-sm)]"
      }`}
    >
      {/* Header row */}
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="text-[0.90625rem] font-semibold tracking-tight text-[var(--text-primary)]">
              {block.title}
            </h3>
            {block.required ? (
              <span className="inline-flex items-center rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[0.65625rem] font-semibold uppercase tracking-wide text-[var(--accent-text)]">
                Required
              </span>
            ) : (
              <span className="inline-flex items-center rounded-full bg-[var(--bg-kbd)] px-2 py-0.5 text-[0.65625rem] font-medium text-[var(--text-muted)]">
                Optional
              </span>
            )}
          </div>
          {block.description && (
            <p className="mt-1 text-[0.8125rem] leading-relaxed text-[var(--text-secondary)]">
              {block.description}
            </p>
          )}
        </div>
        <button
          type="button"
          onClick={() => onAskContext(`${sectionTitle} · ${block.title}`)}
          title="Ask a question about this choice"
          className="inline-flex shrink-0 items-center gap-1 rounded-lg px-2 py-1 text-[0.71875rem] font-medium text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
        >
          <MessageSquarePlus className="h-3.5 w-3.5" />
          <span className="hidden sm:inline">Ask</span>
        </button>
      </div>

      {/* Interaction control */}
      <div className="mt-3.5">
        {block.kind === "Single" && (
          <div role="radiogroup" aria-label={block.title} className="space-y-2">
            {block.options.map((opt) => {
              const isSelected = selected[0] === opt.id;
              return (
                <button
                  key={opt.id}
                  type="button"
                  role="radio"
                  aria-checked={isSelected}
                  disabled={readOnly}
                  onClick={() => selectSingle(opt.id)}
                  className={`flex w-full items-start gap-3 rounded-xl border px-3.5 py-3 text-left transition-all ${
                    isSelected
                      ? "border-[var(--accent)] bg-[var(--accent-soft)]/55 shadow-[var(--shadow-sm)]"
                      : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)]"
                  } ${readOnly ? "cursor-default opacity-85" : "cursor-pointer"}`}
                >
                  <span
                    aria-hidden="true"
                    className={`mt-0.5 flex h-4 w-4 shrink-0 items-center justify-center rounded-full border transition-colors ${
                      isSelected
                        ? "border-[var(--accent)] bg-[var(--accent)]"
                        : "border-[var(--border-strong)] bg-[var(--bg-input)]"
                    }`}
                  >
                    {isSelected && <span className="h-1.5 w-1.5 rounded-full bg-white" />}
                  </span>
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-[0.84375rem] font-medium text-[var(--text-primary)]">
                        {opt.label}
                      </span>
                      {opt.default && (
                        <span className="rounded-full bg-[var(--bg-kbd)] px-2 py-0.5 text-[0.65625rem] font-medium text-[var(--text-muted)]">
                          Default
                        </span>
                      )}
                    </div>
                    {opt.description && (
                      <p className="mt-0.5 text-[0.78125rem] leading-relaxed text-[var(--text-secondary)]">
                        {opt.description}
                      </p>
                    )}
                  </div>
                </button>
              );
            })}
          </div>
        )}

        {block.kind === "Multi" && (
          <div role="group" aria-label={block.title} className="space-y-2">
            {block.options.map((opt) => {
              const isSelected = selected.includes(opt.id);
              return (
                <button
                  key={opt.id}
                  type="button"
                  role="checkbox"
                  aria-checked={isSelected}
                  disabled={readOnly}
                  onClick={() => toggleMulti(opt.id)}
                  className={`flex w-full items-start gap-3 rounded-xl border px-3.5 py-3 text-left transition-all ${
                    isSelected
                      ? "border-[var(--accent)] bg-[var(--accent-soft)]/55 shadow-[var(--shadow-sm)]"
                      : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)]"
                  } ${readOnly ? "cursor-default opacity-85" : "cursor-pointer"}`}
                >
                  <span
                    aria-hidden="true"
                    className={`mt-0.5 flex h-4 w-4 shrink-0 items-center justify-center rounded-[5px] border transition-colors ${
                      isSelected
                        ? "border-[var(--accent)] bg-[var(--accent)] text-white"
                        : "border-[var(--border-strong)] bg-[var(--bg-input)]"
                    }`}
                  >
                    {isSelected && <Check className="h-3 w-3 stroke-[2.5]" />}
                  </span>
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-[0.84375rem] font-medium text-[var(--text-primary)]">
                        {opt.label}
                      </span>
                      {opt.default && (
                        <span className="rounded-full bg-[var(--bg-kbd)] px-2 py-0.5 text-[0.65625rem] font-medium text-[var(--text-muted)]">
                          Default
                        </span>
                      )}
                    </div>
                    {opt.description && (
                      <p className="mt-0.5 text-[0.78125rem] leading-relaxed text-[var(--text-secondary)]">
                        {opt.description}
                      </p>
                    )}
                  </div>
                </button>
              );
            })}
          </div>
        )}

        {block.kind === "Confirm" && (
          <div role="radiogroup" aria-label={block.title} className="grid grid-cols-2 gap-2.5 sm:max-w-sm">
            <button
              type="button"
              role="radio"
              aria-checked={confirmed === true}
              disabled={readOnly}
              onClick={() => setConfirm(true)}
              className={`flex items-center justify-center gap-2 rounded-xl border px-4 py-2.5 text-[0.84375rem] font-medium transition-all ${
                confirmed === true
                  ? "border-emerald-500 bg-emerald-500/12 text-emerald-700 dark:text-emerald-300 shadow-[var(--shadow-sm)]"
                  : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              } ${readOnly ? "cursor-default opacity-85" : "cursor-pointer"}`}
            >
              <Check className="h-4 w-4" />
              Yes
            </button>
            <button
              type="button"
              role="radio"
              aria-checked={confirmed === false}
              disabled={readOnly}
              onClick={() => setConfirm(false)}
              className={`flex items-center justify-center gap-2 rounded-xl border px-4 py-2.5 text-[0.84375rem] font-medium transition-all ${
                confirmed === false
                  ? "border-[var(--status-danger)] bg-[var(--status-danger-bg)] text-[var(--status-danger-text)] shadow-[var(--shadow-sm)]"
                  : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              } ${readOnly ? "cursor-default opacity-85" : "cursor-pointer"}`}
            >
              <X className="h-4 w-4" />
              No
            </button>
          </div>
        )}

        {block.kind === "Text" && (
          <textarea
            aria-label={block.title}
            value={textValue}
            disabled={readOnly}
            onChange={(e) => setText(e.target.value)}
            rows={3}
            placeholder={readOnly ? "No response provided" : "Write your response…"}
            className="w-full resize-y rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-input)] px-3.5 py-2.5 text-[0.84375rem] leading-relaxed text-[var(--text-primary)] placeholder:text-[var(--text-muted)] transition-colors focus:border-[var(--accent)] disabled:cursor-default disabled:opacity-80"
          />
        )}
      </div>

      {/* Optional note input */}
      {block.allowNote && (!readOnly || noteValue.trim().length > 0) && (
        <div className="mt-3.5 border-t border-[var(--border-subtle)] pt-3">
          <label className="block text-[0.71875rem] font-medium text-[var(--text-muted)]">
            Additional note (optional)
            <input
              type="text"
              value={noteValue}
              disabled={readOnly}
              onChange={(e) => setNote(e.target.value)}
              placeholder="Add context, caveats, or follow-up instructions…"
              className="mt-1.5 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] px-3 py-1.5 text-[0.8125rem] font-normal text-[var(--text-primary)] placeholder:text-[var(--text-muted)] transition-colors focus:border-[var(--accent)] disabled:cursor-default disabled:opacity-80"
            />
          </label>
        </div>
      )}

      {/* Inline validation error */}
      {validationError && (
        <div
          role="alert"
          className="mt-3 flex items-center gap-2 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-[0.78125rem] font-medium text-[var(--status-danger-text)]"
        >
          <AlertCircle className="h-4 w-4 shrink-0" />
          <span>{validationError}</span>
        </div>
      )}
    </section>
  );
}
