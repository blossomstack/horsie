import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertCircle,
  Archive,
  ArrowLeft,
  Check,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  FileText,
  Loader2,
  MessageSquare,
  PanelLeft,
  RotateCcw,
  Save,
  Send,
  Sparkles,
  X,
} from "lucide-react";
import {
  archivePage,
  getPage,
  reopenPage,
  savePageResponses,
  submitPage,
  type Page,
  type PageBlockResponse,
  type PageStatus,
} from "../../api/pages";
import { ViewHeader, ViewTitle } from "../../components/ViewHeader";
import { useAppStore, useRouter } from "../../state";
import { PageBlockRenderer } from "./PageBlocks";
import { PageImageLightbox, type PageLightboxImage } from "./PageImageLightbox";
import { PageQaDrawer } from "./PageQaDrawer";
import {
  buildInitialDraft,
  countPageChoices,
  formatShortTimestamp,
  mergeLivePageUpdate,
  pageHasChoices,
  sectionChoiceProgress,
  serializeDraftResponses,
  validateRequiredChoices,
  type PageDraftMap,
} from "./pageUtils";

const TOC_COLLAPSED_STORAGE_KEY = "horsie_page_toc_collapsed";

function readInitialTocCollapsed(): boolean {
  try {
    return window.localStorage.getItem(TOC_COLLAPSED_STORAGE_KEY) === "true";
  } catch {
    return false;
  }
}

interface PageViewerProps {
  pageId: string;
  spaceId?: string;
}

function StatusBadge({ status }: { status: PageStatus }) {
  const styles = {
    Open: "border-[var(--accent)]/25 bg-[var(--accent-soft)] text-[var(--accent-text)]",
    Submitted: "border-emerald-500/30 bg-emerald-500/12 text-emerald-700 dark:text-emerald-300",
    Archived: "border-[var(--border-strong)] bg-[var(--bg-kbd)] text-[var(--text-muted)]",
  }[status];

  return (
    <span
      className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[0.6875rem] font-semibold tracking-wide ${styles}`}
    >
      <span
        aria-hidden="true"
        className={`h-1.5 w-1.5 rounded-full ${
          status === "Open"
            ? "bg-[var(--accent)]"
            : status === "Submitted"
              ? "bg-emerald-500"
              : "bg-[var(--text-muted)]"
        }`}
      />
      {status}
    </span>
  );
}

export function PageViewer({ pageId, spaceId }: PageViewerProps) {
  const { api, spaces, subscribeToEvents } = useAppStore();
  const { navigate } = useRouter();

  const [page, setPage] = useState<Page | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [deletedNotice, setDeletedNotice] = useState(false);

  const [activeSectionIndex, setActiveSectionIndex] = useState(0);
  const [draft, setDraft] = useState<PageDraftMap>({});
  const [dirty, setDirty] = useState(false);
  const [validationErrors, setValidationErrors] = useState<Record<string, string>>({});

  const [tocCollapsed, setTocCollapsed] = useState<boolean>(readInitialTocCollapsed);
  const [qaOpen, setQaOpen] = useState(false);
  const [qaContextChip, setQaContextChip] = useState<string | null>(null);
  const [lightboxImage, setLightboxImage] = useState<PageLightboxImage | null>(null);

  const [savingDraft, setSavingDraft] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [reopening, setReopening] = useState(false);
  const [archiving, setArchiving] = useState(false);
  const [archiveConfirmOpen, setArchiveConfirmOpen] = useState(false);

  const [actionError, setActionError] = useState<string | null>(null);
  const [feedbackToast, setFeedbackToast] = useState<string | null>(null);
  const [updatedBannerVersion, setUpdatedBannerVersion] = useState<number | null>(null);

  const docScrollRef = useRef<HTMLDivElement | null>(null);
  const toastTimerRef = useRef<number | null>(null);
  const dirtyRef = useRef(dirty);
  dirtyRef.current = dirty;
  const draftRef = useRef(draft);
  draftRef.current = draft;

  const showToast = useCallback((message: string) => {
    setFeedbackToast(message);
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
    }
    toastTimerRef.current = window.setTimeout(() => {
      setFeedbackToast(null);
      toastTimerRef.current = null;
    }, 3500);
  }, []);

  useEffect(() => {
    return () => {
      if (toastTimerRef.current !== null) {
        window.clearTimeout(toastTimerRef.current);
      }
    };
  }, []);

  const loadPage = useCallback(async () => {
    setLoading(true);
    setLoadError(null);
    setDeletedNotice(false);
    setActionError(null);
    setValidationErrors({});
    setUpdatedBannerVersion(null);
    try {
      const fetched = await getPage(pageId, api);
      setPage(fetched);
      setDraft(buildInitialDraft(fetched));
      setDirty(false);
      setActiveSectionIndex(0);
    } catch (err) {
      setLoadError(err instanceof Error ? err.message : "Failed to load page");
    } finally {
      setLoading(false);
    }
  }, [api, pageId]);

  useEffect(() => {
    void loadPage();
  }, [loadPage]);

  // Live SSE updates for this page
  useEffect(() => {
    return subscribeToEvents((msg) => {
      if (msg.kind !== "event") return;
      const event = msg.event;
      if (event.type === "PagesUpdated") {
        const val = event.value as { entityId?: string };
        if (val.entityId && val.entityId !== pageId) return;
        void getPage(pageId, api)
          .then((updated) => {
            setPage((prev) => {
              if (prev && updated.version > prev.version) {
                setUpdatedBannerVersion(updated.version);
              }
              return updated;
            });
            const merged = mergeLivePageUpdate(updated, draftRef.current, dirtyRef.current);
            setDraft(merged.draft);
            setDirty(merged.dirty);
            setActiveSectionIndex((idx) =>
              updated.sections.length === 0 ? 0 : Math.min(idx, updated.sections.length - 1),
            );
          })
          .catch(() => {
            // Ignore transient SSE refresh errors
          });
      } else if (event.type === "PageDeleted") {
        const val = event.value as { pageId?: string };
        if (val.pageId === pageId) {
          setDeletedNotice(true);
        }
      }
    });
  }, [api, pageId, subscribeToEvents]);

  const toggleToc = useCallback(() => {
    setTocCollapsed((prev) => {
      const next = !prev;
      try {
        window.localStorage.setItem(TOC_COLLAPSED_STORAGE_KEY, String(next));
      } catch {
        // Ignore storage errors
      }
      return next;
    });
  }, []);

  const handleBack = useCallback(() => {
    const targetSpace = page?.spaceId ?? spaceId;
    if (window.history.length > 1) {
      window.history.back();
      return;
    }
    if (targetSpace) {
      navigate({ kind: "maintainer", spaceId: targetSpace });
    } else {
      navigate({ kind: "inbox" });
    }
  }, [navigate, page?.spaceId, spaceId]);

  const selectSection = useCallback((idx: number) => {
    setActiveSectionIndex(idx);
    setUpdatedBannerVersion(null);
    if (docScrollRef.current) {
      docScrollRef.current.scrollTop = 0;
    }
  }, []);

  const handleUpdateResponse = useCallback(
    (blockId: string, nextResponse: PageBlockResponse) => {
      setDraft((prev) => ({
        ...prev,
        [blockId]: nextResponse,
      }));
      setDirty(true);
      setActionError(null);
      setValidationErrors((prev) => {
        if (!(blockId in prev)) return prev;
        const copy = { ...prev };
        delete copy[blockId];
        return copy;
      });
    },
    [],
  );

  const handleAskContext = useCallback((label: string) => {
    setQaContextChip(label);
    setQaOpen(true);
  }, []);

  const handleSaveDraft = async () => {
    if (!page || page.status !== "Open" || savingDraft || submitting) return;
    setSavingDraft(true);
    setActionError(null);
    try {
      const entries = serializeDraftResponses(page, draft);
      const updated = await savePageResponses(page.id, entries, api);
      setPage(updated);
      setDraft(buildInitialDraft(updated));
      setDirty(false);
      showToast("Draft saved");
    } catch (err) {
      // Never wipe user selections on error
      setActionError(err instanceof Error ? err.message : "Failed to save draft");
    } finally {
      setSavingDraft(false);
    }
  };

  const handleSubmit = async () => {
    if (!page || page.status !== "Open" || submitting) return;
    setActionError(null);

    const validation = validateRequiredChoices(page, draft);
    if (!validation.valid) {
      setValidationErrors(validation.missingByBlockId);
      if (
        validation.firstMissingSectionIndex !== null &&
        validation.firstMissingSectionIndex !== activeSectionIndex
      ) {
        setActiveSectionIndex(validation.firstMissingSectionIndex);
      }
      if (validation.firstMissingBlockId) {
        window.requestAnimationFrame(() => {
          const el = document.getElementById(`choice-block-${validation.firstMissingBlockId}`);
          el?.scrollIntoView?.({ behavior: "smooth", block: "center" });
        });
      }
      return;
    }

    setValidationErrors({});
    setSubmitting(true);
    try {
      const entries = serializeDraftResponses(page, draft);
      const res = await submitPage(
        page.id,
        { responses: entries, notifySession: true },
        api,
      );
      setPage(res.page);
      setDraft(buildInitialDraft(res.page));
      setDirty(false);
      showToast(
        res.notifiedSession
          ? "Responses submitted & sent to session"
          : "Responses submitted",
      );
    } catch (err) {
      // Never wipe user selections on error
      setActionError(err instanceof Error ? err.message : "Failed to submit responses");
    } finally {
      setSubmitting(false);
    }
  };

  const handleReopen = async () => {
    if (!page || reopening) return;
    setReopening(true);
    setActionError(null);
    try {
      const updated = await reopenPage(page.id, api);
      setPage(updated);
      setDraft(buildInitialDraft(updated));
      setDirty(false);
      showToast("Page reopened for editing");
    } catch (err) {
      setActionError(err instanceof Error ? err.message : "Failed to reopen page");
    } finally {
      setReopening(false);
    }
  };

  const handleConfirmArchive = async () => {
    if (!page || archiving) return;
    setArchiving(true);
    setActionError(null);
    try {
      const updated = await archivePage(page.id, api);
      setArchiveConfirmOpen(false);
      setPage(updated);
      setDraft(buildInitialDraft(updated));
      setDirty(false);
      setValidationErrors({});
      showToast("Page archived");
    } catch (err) {
      setArchiveConfirmOpen(false);
      setActionError(err instanceof Error ? err.message : "Failed to archive page");
    } finally {
      setArchiving(false);
    }
  };

  const progress = useMemo(
    () => (page ? countPageChoices(page, draft) : null),
    [page, draft],
  );
  const hasChoices = useMemo(() => (page ? pageHasChoices(page) : false), [page]);

  // Loading state
  if (loading) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 px-6 text-[var(--text-muted)]">
        <Loader2 className="h-5 w-5 animate-spin text-[var(--accent)]" />
        <span className="text-[0.8125rem]">Loading page…</span>
      </div>
    );
  }

  // Load error state
  if (loadError || !page) {
    return (
      <div className="flex h-full flex-col items-center justify-center px-6 text-center">
        <div className="max-w-md rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] p-6 shadow-[var(--shadow-sm)]">
          <div className="mx-auto flex h-11 w-11 items-center justify-center rounded-xl bg-[var(--status-danger-bg)] text-[var(--status-danger)]">
            <AlertCircle className="h-5 w-5" />
          </div>
          <h2 className="mt-3.5 text-[1rem] font-semibold text-[var(--text-primary)]">
            Couldn&apos;t open page
          </h2>
          <p className="mt-1.5 text-[0.8125rem] leading-relaxed text-[var(--text-secondary)]">
            {loadError || "This page could not be found."}
          </p>
          <div className="mt-5 flex items-center justify-center gap-2">
            <button
              type="button"
              onClick={handleBack}
              className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-canvas)] px-3.5 py-1.5 text-[0.8125rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
            >
              <ArrowLeft className="h-3.5 w-3.5" />
              Back
            </button>
            <button
              type="button"
              onClick={() => void loadPage()}
              className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.8125rem] font-medium text-white hover:bg-[var(--accent-hover)]"
            >
              Retry
            </button>
          </div>
        </div>
      </div>
    );
  }

  const readOnly = page.status !== "Open";
  const activeSection = page.sections[activeSectionIndex] ?? page.sections[0];
  const hasPrev = activeSectionIndex > 0;
  const hasNext = activeSectionIndex < page.sections.length - 1;
  const isUpdateSubmit = Boolean(page.submittedAt);

  return (
    <div className="flex h-full min-h-0 flex-col bg-[var(--bg-canvas)]">
      <ViewHeader
        title={
          <div className="flex min-w-0 items-center gap-1.5">
            <button
              type="button"
              onClick={handleBack}
              aria-label="Back"
              title="Back"
              className="inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
            >
              <ArrowLeft className="h-3.5 w-3.5" />
            </button>
            <FileText className="hidden h-4 w-4 shrink-0 text-[var(--accent)] @xl:block" aria-hidden="true" />
            <ViewTitle title={page.title}>{page.title}</ViewTitle>
            {page.version > 1 && (
              <span className="hidden shrink-0 rounded-md bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.6875rem] font-medium text-[var(--text-muted)] tabular-nums @xl:inline">
                v{page.version}
              </span>
            )}
            <span className="hidden shrink-0 @lg:inline-flex">
              <StatusBadge status={page.status} />
            </span>
          </div>
        }
        actions={
          <>
            {page.sections.length > 1 && (
              <button
                type="button"
                onClick={toggleToc}
                aria-pressed={!tocCollapsed}
                title={tocCollapsed ? "Show section outline" : "Hide section outline"}
                className={`inline-flex items-center gap-1.5 rounded-lg border px-2 py-1 text-[0.75rem] font-medium transition-colors ${
                  !tocCollapsed
                    ? "border-[var(--border-strong)] bg-[var(--bg-active)] text-[var(--text-primary)]"
                    : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                }`}
              >
                <PanelLeft className="h-3.5 w-3.5" />
                <span className="hidden @2xl:inline">Outline</span>
              </button>
            )}

            <button
              type="button"
              onClick={() => setQaOpen((prev) => !prev)}
              aria-pressed={qaOpen}
              aria-label="Ask Q&A"
              title="Ask Q&A"
              className={`inline-flex items-center gap-1.5 rounded-lg border px-2 py-1 text-[0.75rem] font-medium transition-colors ${
                qaOpen
                  ? "border-[var(--accent)]/40 bg-[var(--accent-soft)] text-[var(--accent-text)]"
                  : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              }`}
            >
              <Sparkles className="h-3.5 w-3.5" />
              <span className="hidden @md:inline">Ask Q&amp;A</span>
            </button>
          </>
        }
        overflowActions={
          <>
            {page.status !== "Open" && (
              <button
                type="button"
                disabled={reopening}
                data-close-overflow
                onClick={() => void handleReopen()}
                className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-canvas)] px-2 py-1 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50"
              >
                {reopening ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <RotateCcw className="h-3.5 w-3.5" />
                )}
                <span>Reopen</span>
              </button>
            )}

            {page.status !== "Archived" && (
              <button
                type="button"
                onClick={() => setArchiveConfirmOpen(true)}
                data-close-overflow
                title="Archive page"
                className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-canvas)] px-2 py-1 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:border-[var(--status-danger-border)] hover:bg-[var(--status-danger-bg)] hover:text-[var(--status-danger-text)]"
              >
                <Archive className="h-3.5 w-3.5" />
                <span>Archive</span>
              </button>
            )}
          </>
        }
      />

      {/* Optional live-update or deleted banners */}
      {deletedNotice && (
        <div
          role="alert"
          className="flex shrink-0 items-center justify-between gap-3 border-b border-[var(--status-warning-border)] bg-[var(--status-warning-bg)] px-4 py-2 text-[0.78125rem] text-[var(--status-warning-text)]"
        >
          <span>This page was archived or removed from the space.</span>
          <button
            type="button"
            onClick={handleBack}
            className="rounded-md border border-[var(--status-warning-border)] px-2.5 py-0.5 text-[0.75rem] font-medium hover:bg-black/5"
          >
            Return
          </button>
        </div>
      )}

      {updatedBannerVersion !== null && !deletedNotice && (
        <div className="flex shrink-0 items-center justify-between gap-3 border-b border-[var(--accent)]/20 bg-[var(--accent-soft)]/70 px-4 py-1.5 text-[0.75rem] text-[var(--accent-text)]">
          <span>Page updated to v{updatedBannerVersion}. Unsaved selections were preserved.</span>
          <button
            type="button"
            onClick={() => setUpdatedBannerVersion(null)}
            aria-label="Dismiss update notice"
            className="rounded p-0.5 hover:bg-[var(--accent)]/15"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {/* Main Split Workbench */}
      <div className="flex min-h-0 flex-1 overflow-hidden">
        {/* Left Collapsible Section TOC */}
        {!tocCollapsed && page.sections.length > 0 && (
          <nav
            aria-label="Page sections"
            className="hidden w-[14.75rem] shrink-0 flex-col border-r border-[var(--border-subtle)] bg-[var(--bg-rail-space)] md:flex"
          >
            <div className="flex items-center justify-between px-3.5 pt-3.5 pb-2">
              <span className="text-[0.6875rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                Sections ({page.sections.length})
              </span>
              {progress && progress.total > 0 && (
                <span className="text-[0.6875rem] font-medium text-[var(--text-muted)] tabular-nums">
                  {progress.answered}/{progress.total}
                </span>
              )}
            </div>

            <div className="min-h-0 flex-1 space-y-0.5 overflow-y-auto px-2 pb-3">
              {page.sections.map((sec, idx) => {
                const isActive = idx === activeSectionIndex;
                const secProg = sectionChoiceProgress(sec, draft);
                const allAnswered = secProg.total > 0 && secProg.answered === secProg.total;
                const hasMissingRequired = secProg.requiredMissing > 0;

                return (
                  <button
                    key={sec.id}
                    type="button"
                    aria-current={isActive ? "step" : undefined}
                    onClick={() => selectSection(idx)}
                    className={`flex w-full items-center gap-2.5 rounded-lg px-2.5 py-2 text-left text-[0.78125rem] transition-colors ${
                      isActive
                        ? "bg-[var(--bg-active)] font-semibold text-[var(--text-primary)]"
                        : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                    }`}
                  >
                    <span className="w-4 shrink-0 text-right text-[0.6875rem] text-[var(--text-muted)] tabular-nums">
                      {idx + 1}.
                    </span>
                    <span className="min-w-0 flex-1 truncate">{sec.title}</span>
                    {secProg.total > 0 && (
                      <span
                        title={
                          allAnswered
                            ? "All choices answered"
                            : hasMissingRequired
                              ? `${secProg.requiredMissing} required remaining`
                              : `${secProg.answered}/${secProg.total} answered`
                        }
                        className="shrink-0"
                      >
                        {allAnswered ? (
                          <CheckCircle2 className="h-3.5 w-3.5 text-emerald-500" />
                        ) : (
                          <span
                            className={`block h-2 w-2 rounded-full ${
                              hasMissingRequired
                                ? "bg-[var(--status-warning)]"
                                : "bg-[var(--border-strong)]"
                            }`}
                          />
                        )}
                      </span>
                    )}
                  </button>
                );
              })}
            </div>

            {page.sections.length > 1 && (
              <div className="flex items-center justify-between gap-1.5 border-t border-[var(--border-subtle)] p-2.5">
                <button
                  type="button"
                  disabled={!hasPrev}
                  onClick={() => selectSection(activeSectionIndex - 1)}
                  className="inline-flex flex-1 items-center justify-center gap-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2 py-1 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:cursor-not-allowed disabled:opacity-40"
                >
                  <ChevronLeft className="h-3.5 w-3.5" />
                  Prev
                </button>
                <button
                  type="button"
                  disabled={!hasNext}
                  onClick={() => selectSection(activeSectionIndex + 1)}
                  className="inline-flex flex-1 items-center justify-center gap-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2 py-1 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:cursor-not-allowed disabled:opacity-40"
                >
                  Next
                  <ChevronRight className="h-3.5 w-3.5" />
                </button>
              </div>
            )}
          </nav>
        )}

        {/* Center Editorial Document + Sticky Action Bar */}
        <div className="flex min-w-0 flex-1 flex-col overflow-hidden">
          <div ref={docScrollRef} className="min-h-0 flex-1 overflow-y-auto">
            <article className="mx-auto max-w-[47.5rem] px-5 py-7 sm:px-8 sm:py-9">
              {/* Document Hero */}
              <div className="border-b border-[var(--border-subtle)] pb-5">
                <div className="flex flex-wrap items-center gap-2 text-[0.71875rem] text-[var(--text-muted)]">
                  <span>
                    Section {Math.min(activeSectionIndex + 1, Math.max(page.sections.length, 1))}{" "}
                    of {Math.max(page.sections.length, 1)}
                  </span>
                  {page.submittedAt && (
                    <>
                      <span aria-hidden="true">·</span>
                      <span>Submitted {formatShortTimestamp(page.submittedAt)}</span>
                    </>
                  )}
                </div>
                <h2 className="mt-1.5 text-[1.375rem] font-semibold tracking-tight text-[var(--text-primary)] sm:text-[1.5625rem]">
                  {page.title}
                </h2>
                {page.summary && (
                  <p className="mt-2 text-[0.90625rem] leading-relaxed text-[var(--text-secondary)]">
                    {page.summary}
                  </p>
                )}

                {/* Mobile section switcher */}
                {page.sections.length > 1 && (
                  <div className="mt-4 flex items-center gap-2 md:hidden">
                    <select
                      aria-label="Select section"
                      value={activeSectionIndex}
                      onChange={(e) => selectSection(Number(e.target.value))}
                      className="flex-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] px-3 py-1.5 text-[0.8125rem] text-[var(--text-primary)]"
                    >
                      {page.sections.map((sec, idx) => (
                        <option key={sec.id} value={idx}>
                          {idx + 1}. {sec.title}
                        </option>
                      ))}
                    </select>
                  </div>
                )}
              </div>

              {/* Active Section */}
              {activeSection ? (
                <div className="mt-7">
                  <div className="mb-5 flex items-center justify-between gap-3">
                    <h3 className="text-[1.125rem] font-semibold tracking-tight text-[var(--text-primary)]">
                      {activeSection.title}
                    </h3>
                    <button
                      type="button"
                      onClick={() => handleAskContext(activeSection.title)}
                      className="inline-flex shrink-0 items-center gap-1.5 rounded-lg px-2.5 py-1 text-[0.75rem] font-medium text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                    >
                      <MessageSquare className="h-3.5 w-3.5" />
                      Ask about section
                    </button>
                  </div>

                  <div className="space-y-5">
                    {activeSection.blocks.map((block) => (
                      <PageBlockRenderer
                        key={block.value.id}
                        block={block}
                        sectionTitle={activeSection.title}
                        response={draft[block.value.id]}
                        readOnly={readOnly}
                        validationError={validationErrors[block.value.id]}
                        spaces={spaces}
                        fallbackSpaceId={page.spaceId}
                        onNavigate={navigate}
                        onUpdateResponse={handleUpdateResponse}
                        onOpenImage={setLightboxImage}
                        onAskContext={handleAskContext}
                      />
                    ))}
                  </div>
                </div>
              ) : (
                <p className="mt-8 text-[0.84375rem] text-[var(--text-muted)]">
                  This page has no sections yet.
                </p>
              )}

              {/* Bottom Prev / Next section navigation */}
              {page.sections.length > 1 && (
                <div className="mt-10 flex items-center justify-between gap-3 border-t border-[var(--border-subtle)] pt-5">
                  {hasPrev ? (
                    <button
                      type="button"
                      onClick={() => selectSection(activeSectionIndex - 1)}
                      className="inline-flex items-center gap-2 rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-3.5 py-2 text-left transition-colors hover:bg-[var(--bg-hover)]"
                    >
                      <ChevronLeft className="h-4 w-4 text-[var(--text-muted)]" />
                      <div>
                        <div className="text-[0.65625rem] uppercase tracking-wider text-[var(--text-muted)]">
                          Previous
                        </div>
                        <div className="text-[0.8125rem] font-medium text-[var(--text-primary)]">
                          {page.sections[activeSectionIndex - 1].title}
                        </div>
                      </div>
                    </button>
                  ) : (
                    <div />
                  )}

                  {hasNext ? (
                    <button
                      type="button"
                      onClick={() => selectSection(activeSectionIndex + 1)}
                      className="inline-flex items-center gap-2 rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-3.5 py-2 text-right transition-colors hover:bg-[var(--bg-hover)]"
                    >
                      <div>
                        <div className="text-[0.65625rem] uppercase tracking-wider text-[var(--text-muted)]">
                          Next
                        </div>
                        <div className="text-[0.8125rem] font-medium text-[var(--text-primary)]">
                          {page.sections[activeSectionIndex + 1].title}
                        </div>
                      </div>
                      <ChevronRight className="h-4 w-4 text-[var(--text-muted)]" />
                    </button>
                  ) : (
                    <div />
                  )}
                </div>
              )}
            </article>
          </div>

          {/* Sticky Bottom Submit / Update Responses Bar */}
          {(hasChoices || page.status === "Submitted" || actionError || feedbackToast) && (
            <div className="shrink-0 border-t border-[var(--border-subtle)] bg-[var(--bg-surface)]/95 px-4 py-3 backdrop-blur-xs sm:px-6">
              {actionError && (
                <div
                  role="alert"
                  className="mb-2.5 flex items-center justify-between gap-2 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-[0.78125rem] text-[var(--status-danger-text)]"
                >
                  <div className="flex items-center gap-2">
                    <AlertCircle className="h-4 w-4 shrink-0" />
                    <span>{actionError}</span>
                  </div>
                  <button
                    type="button"
                    onClick={() => setActionError(null)}
                    aria-label="Dismiss error"
                    className="shrink-0 opacity-75 hover:opacity-100"
                  >
                    <X className="h-3.5 w-3.5" />
                  </button>
                </div>
              )}

              <div className="mx-auto flex max-w-[47.5rem] flex-wrap items-center justify-between gap-3">
                {/* Left: progress + toast */}
                <div className="flex flex-wrap items-center gap-2.5 text-[0.78125rem]">
                  {progress && progress.total > 0 && (
                    <span className="font-medium text-[var(--text-secondary)] tabular-nums">
                      {progress.answered}/{progress.total} answered
                    </span>
                  )}

                  {page.status === "Open" && progress && progress.requiredTotal > 0 && (
                    progress.requiredMissing > 0 ? (
                      <span className="inline-flex items-center gap-1 rounded-full border border-[var(--status-warning-border)] bg-[var(--status-warning-bg)] px-2.5 py-0.5 text-[0.71875rem] font-medium text-[var(--status-warning-text)] tabular-nums">
                        {progress.requiredMissing} required remaining
                      </span>
                    ) : (
                      <span className="inline-flex items-center gap-1 rounded-full border border-emerald-500/30 bg-emerald-500/12 px-2.5 py-0.5 text-[0.71875rem] font-medium text-emerald-700 dark:text-emerald-300">
                        <Check className="h-3 w-3" />
                        All required complete
                      </span>
                    )
                  )}

                  {feedbackToast && (
                    <span
                      role="status"
                      className="inline-flex items-center gap-1.5 rounded-full bg-emerald-500/12 px-2.5 py-0.5 text-[0.75rem] font-medium text-emerald-700 dark:text-emerald-300"
                    >
                      <CheckCircle2 className="h-3.5 w-3.5" />
                      {feedbackToast}
                    </span>
                  )}
                </div>

                {/* Right: Save Draft / Submit / Reopen */}
                <div className="flex items-center gap-2">
                  {page.status === "Open" && hasChoices && (
                    <>
                      <button
                        type="button"
                        disabled={savingDraft || submitting || !dirty}
                        onClick={() => void handleSaveDraft()}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-canvas)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:cursor-not-allowed disabled:opacity-50"
                      >
                        {savingDraft ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <Save className="h-3.5 w-3.5" />
                        )}
                        Save Draft
                      </button>

                      <button
                        type="button"
                        disabled={submitting || savingDraft}
                        onClick={() => void handleSubmit()}
                        className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-1.5 text-[0.78125rem] font-semibold text-white shadow-[var(--shadow-sm)] transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-60"
                      >
                        {submitting ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <Send className="h-3.5 w-3.5" />
                        )}
                        {submitting
                          ? "Submitting…"
                          : isUpdateSubmit
                            ? "Update Responses"
                            : "Submit Responses"}
                      </button>
                    </>
                  )}

                  {page.status === "Submitted" && (
                    <button
                      type="button"
                      disabled={reopening}
                      onClick={() => void handleReopen()}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-canvas)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
                    >
                      {reopening ? (
                        <Loader2 className="h-3.5 w-3.5 animate-spin" />
                      ) : (
                        <RotateCcw className="h-3.5 w-3.5" />
                      )}
                      Reopen to Edit
                    </button>
                  )}
                </div>
              </div>
            </div>
          )}
        </div>

        {/* Right Collapsible Contextual Q&A Drawer */}
        {qaOpen && (
          <PageQaDrawer
            sessionId={page.sessionId}
            spaceId={page.spaceId}
            pageTitle={page.title}
            contextChip={qaContextChip}
            onClearContextChip={() => setQaContextChip(null)}
            onClose={() => setQaOpen(false)}
            spaces={spaces}
            api={api}
            subscribeToEvents={subscribeToEvents}
            onNavigate={navigate}
          />
        )}
      </div>

      {/* Image Lightbox */}
      <PageImageLightbox
        image={lightboxImage}
        onClose={() => setLightboxImage(null)}
      />

      {/* Archive Confirmation Modal */}
      {archiveConfirmOpen && (
        <div
          role="dialog"
          aria-modal="true"
          aria-labelledby="archive-page-title"
          onClick={() => !archiving && setArchiveConfirmOpen(false)}
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-xs"
        >
          <div
            onClick={(e) => e.stopPropagation()}
            className="w-full max-w-sm rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] p-5 shadow-[var(--shadow-lg)]"
          >
            <h2
              id="archive-page-title"
              className="text-[0.96875rem] font-semibold text-[var(--text-primary)]"
            >
              Archive this page?
            </h2>
            <p className="mt-1.5 text-[0.8125rem] leading-relaxed text-[var(--text-secondary)]">
              &ldquo;{page.title}&rdquo; will be marked as archived and become read-only. Its
              responses are kept, and you can reopen it later.
            </p>
            <div className="mt-5 flex items-center justify-end gap-2">
              <button
                type="button"
                disabled={archiving}
                onClick={() => setArchiveConfirmOpen(false)}
                className="rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-canvas)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              >
                Cancel
              </button>
              <button
                type="button"
                disabled={archiving}
                onClick={() => void handleConfirmArchive()}
                className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-white hover:opacity-90 disabled:opacity-50"
              >
                {archiving && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
                Archive Page
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
