import {
  AlertCircle,
  ArrowLeft,
  Bot as BotIcon,
  Check,
  ChevronLeft,
  ChevronRight,
  Eye,
  Image as ImageIcon,
  Loader2,
  Pencil,
  Plus,
  Send,
  Tag,
  Trash2,
  User as UserIcon,
  X,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { Bot } from "../../api/types";
import type {
  Issue,
  IssueComment,
  IssueDetail,
  IssueLabel,
  IssueStatus,
} from "../../api/issues";
import {
  defaultLabelColor,
  extractFilename,
  formatFullTimestamp,
  formatRelativeTime,
  ISSUE_LABEL_PALETTE,
  isRenderableImageUrl,
  KANBAN_COLUMNS,
} from "./boardLogic";
import { LabelPill } from "./LabelPill";
import { MarkdownRenderer } from "./MarkdownRenderer";

interface IssueDetailDrawerProps {
  spaceName: string;
  detail: IssueDetail | null;
  loading: boolean;
  error: string | null;
  spaceLabels: IssueLabel[];
  spaceBot?: Bot;
  onClose: () => void;
  onUpdateIssue: (
    issueId: string,
    patch: { title?: string; description?: string; status?: IssueStatus },
  ) => Promise<Issue>;
  onSetLabels: (issueId: string, labelNames: string[]) => Promise<void>;
  onCreateLabel: (name: string, color: string) => Promise<IssueLabel>;
  onDeleteIssue: (issueId: string) => Promise<void>;
  onAddComment: (issueId: string, body: string) => Promise<IssueComment>;
  onSendToBot: (issue: Issue, bot: Bot) => Promise<void>;
}

export function IssueDetailDrawer({
  spaceName,
  detail,
  loading,
  error,
  spaceLabels,
  spaceBot,
  onClose,
  onUpdateIssue,
  onSetLabels,
  onCreateLabel,
  onDeleteIssue,
  onAddComment,
  onSendToBot,
}: IssueDetailDrawerProps) {
  const issue = detail?.issue ?? null;
  const comments = detail?.comments ?? [];

  // Inline title edit state
  const [editingTitle, setEditingTitle] = useState(false);
  const [titleDraft, setTitleDraft] = useState("");
  const [savingTitle, setSavingTitle] = useState(false);

  // Inline description edit state
  const [editingDesc, setEditingDesc] = useState(false);
  const [descDraft, setDescDraft] = useState("");
  const [descTab, setDescTab] = useState<"edit" | "preview">("edit");
  const [savingDesc, setSavingDesc] = useState(false);

  // Label picker popover state
  const [labelPickerOpen, setLabelPickerOpen] = useState(false);
  const [newLabelName, setNewLabelName] = useState("");
  const [newLabelColor, setNewLabelColor] = useState(ISSUE_LABEL_PALETTE[8]);
  const [colorManuallyPicked, setColorManuallyPicked] = useState(false);
  const [creatingLabel, setCreatingLabel] = useState(false);
  const [labelError, setLabelError] = useState<string | null>(null);
  const labelPickerRef = useRef<HTMLDivElement | null>(null);

  // Delete 2-step confirmation
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [deleting, setDeleting] = useState(false);

  // Comment composer
  const [commentDraft, setCommentDraft] = useState("");
  const [submittingComment, setSubmittingComment] = useState(false);

  // Send to Space Bot
  const [sendingToBot, setSendingToBot] = useState(false);

  // Inline drawer mutation error banner (visible above the z-40 backdrop)
  const [mutationError, setMutationError] = useState<string | null>(null);

  // Lightbox image viewer
  const [lightboxIndex, setLightboxIndex] = useState<number | null>(null);

  // Reset local editor states whenever the active issue ID changes
  useEffect(() => {
    setEditingTitle(false);
    setEditingDesc(false);
    setDescTab("edit");
    setLabelPickerOpen(false);
    setConfirmDelete(false);
    setCommentDraft("");
    setLightboxIndex(null);
    setLabelError(null);
    setMutationError(null);
  }, [issue?.id]);

  // Auto-update new label color based on hash unless user picked a swatch
  useEffect(() => {
    if (!colorManuallyPicked && newLabelName.trim()) {
      setNewLabelColor(defaultLabelColor(newLabelName));
    }
  }, [newLabelName, colorManuallyPicked]);

  // Close label picker on outside click
  useEffect(() => {
    if (!labelPickerOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      if (labelPickerRef.current && !labelPickerRef.current.contains(e.target as Node)) {
        setLabelPickerOpen(false);
      }
    };
    document.addEventListener("mousedown", onPointerDown);
    return () => document.removeEventListener("mousedown", onPointerDown);
  }, [labelPickerOpen]);

  // Keyboard navigation: Esc closes lightbox -> label picker -> inline edit -> drawer
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (lightboxIndex !== null) {
          e.stopPropagation();
          setLightboxIndex(null);
          return;
        }
        if (labelPickerOpen) {
          e.stopPropagation();
          setLabelPickerOpen(false);
          return;
        }
        if (confirmDelete) {
          e.stopPropagation();
          setConfirmDelete(false);
          return;
        }
        if (editingTitle) {
          e.stopPropagation();
          setEditingTitle(false);
          return;
        }
        if (editingDesc) {
          e.stopPropagation();
          setEditingDesc(false);
          return;
        }
        onClose();
      } else if (lightboxIndex !== null && issue && issue.imagePaths.length > 1) {
        if (e.key === "ArrowLeft") {
          setLightboxIndex((prev) =>
            prev === null ? null : (prev - 1 + issue.imagePaths.length) % issue.imagePaths.length,
          );
        } else if (e.key === "ArrowRight") {
          setLightboxIndex((prev) =>
            prev === null ? null : (prev + 1) % issue.imagePaths.length,
          );
        }
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [lightboxIndex, labelPickerOpen, confirmDelete, editingTitle, editingDesc, onClose, issue]);

  const startEditTitle = () => {
    if (!issue) return;
    setTitleDraft(issue.title);
    setEditingTitle(true);
  };

  const commitTitle = async () => {
    if (!issue || savingTitle) return;
    const trimmed = titleDraft.trim();
    if (!trimmed || trimmed === issue.title) {
      setEditingTitle(false);
      return;
    }
    setMutationError(null);
    setSavingTitle(true);
    try {
      await onUpdateIssue(issue.id, { title: trimmed });
      setEditingTitle(false);
    } catch (err) {
      setMutationError(err instanceof Error ? err.message : "Failed to update title");
    } finally {
      setSavingTitle(false);
    }
  };

  const startEditDesc = () => {
    if (!issue) return;
    setDescDraft(issue.description);
    setDescTab("edit");
    setEditingDesc(true);
  };

  const commitDesc = async () => {
    if (!issue || savingDesc) return;
    if (descDraft === issue.description) {
      setEditingDesc(false);
      return;
    }
    setMutationError(null);
    setSavingDesc(true);
    try {
      await onUpdateIssue(issue.id, { description: descDraft });
      setEditingDesc(false);
    } catch (err) {
      setMutationError(err instanceof Error ? err.message : "Failed to update description");
    } finally {
      setSavingDesc(false);
    }
  };

  const handleStatusChange = async (nextStatus: IssueStatus) => {
    if (!issue || nextStatus === issue.status) return;
    setMutationError(null);
    try {
      await onUpdateIssue(issue.id, { status: nextStatus });
    } catch (err) {
      setMutationError(err instanceof Error ? err.message : "Failed to update status");
    }
  };

  const handleToggleIssueLabel = async (labelName: string) => {
    if (!issue) return;
    const current = (issue.labels ?? []).map((l) => l.name);
    const exists = current.some((n) => n.toLowerCase() === labelName.toLowerCase());
    const next = exists
      ? current.filter((n) => n.toLowerCase() !== labelName.toLowerCase())
      : [...current, labelName];
    setMutationError(null);
    try {
      await onSetLabels(issue.id, next);
    } catch (err) {
      setMutationError(err instanceof Error ? err.message : "Failed to update labels");
    }
  };

  const handleCreateAndAttachLabel = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!issue || creatingLabel) return;
    const name = newLabelName.trim();
    if (!name) return;
    if (name.includes(",")) {
      setLabelError("Label names cannot contain commas.");
      return;
    }
    setLabelError(null);
    setCreatingLabel(true);
    try {
      const created = await onCreateLabel(name, newLabelColor);
      const current = (issue.labels ?? []).map((l) => l.name);
      if (!current.some((n) => n.toLowerCase() === created.name.toLowerCase())) {
        await onSetLabels(issue.id, [...current, created.name]);
      }
      setNewLabelName("");
      setColorManuallyPicked(false);
    } catch (err) {
      setLabelError(err instanceof Error ? err.message : "Failed to create label");
    } finally {
      setCreatingLabel(false);
    }
  };

  const handleDeleteConfirm = async () => {
    if (!issue || deleting) return;
    setMutationError(null);
    setDeleting(true);
    try {
      await onDeleteIssue(issue.id);
    } catch (err) {
      setMutationError(err instanceof Error ? err.message : "Failed to delete issue");
    } finally {
      setDeleting(false);
    }
  };

  const handleCommentSubmit = async (e?: React.FormEvent) => {
    e?.preventDefault();
    if (!issue || submittingComment) return;
    const body = commentDraft.trim();
    if (!body) return;
    setMutationError(null);
    setSubmittingComment(true);
    try {
      await onAddComment(issue.id, body);
      setCommentDraft("");
    } catch (err) {
      setMutationError(err instanceof Error ? err.message : "Failed to post comment");
    } finally {
      setSubmittingComment(false);
    }
  };

  const handleSendToBotClick = async () => {
    if (!issue || !spaceBot || sendingToBot) return;
    setMutationError(null);
    setSendingToBot(true);
    try {
      let latestIssue: Issue = issue;
      // Flush any open title/description draft first
      if (editingTitle && titleDraft.trim() && titleDraft.trim() !== latestIssue.title) {
        const trimmedTitle = titleDraft.trim();
        const updated = await onUpdateIssue(latestIssue.id, { title: trimmedTitle });
        latestIssue = updated ?? { ...latestIssue, title: trimmedTitle };
        setEditingTitle(false);
      }
      if (editingDesc && descDraft !== latestIssue.description) {
        const updated = await onUpdateIssue(latestIssue.id, { description: descDraft });
        latestIssue = updated ?? { ...latestIssue, description: descDraft };
        setEditingDesc(false);
      }
      await onSendToBot(latestIssue, spaceBot);
    } catch (err) {
      setMutationError(err instanceof Error ? err.message : "Failed to send issue to Space Bot");
    } finally {
      setSendingToBot(false);
    }
  };

  const issueLabels = issue?.labels ?? [];

  return (
    <div
      className="fixed inset-0 z-40 flex justify-end"
      role="dialog"
      aria-modal="true"
      aria-label={issue ? `Issue #${issue.number}: ${issue.title}` : "Issue details"}
      data-testid="issue-detail-drawer"
    >
      {/* Subtle backdrop */}
      <div
        className="fixed inset-0 bg-black/25 backdrop-blur-[1px] transition-opacity"
        onClick={onClose}
        aria-hidden="true"
      />

      {/* Slide-over panel */}
      <aside className="relative z-10 flex h-full w-full max-w-[37.5rem] flex-col border-l border-[var(--border-subtle)] bg-[var(--bg-surface)] shadow-[var(--shadow-lg)]">
        {/* Header */}
        <header className="flex shrink-0 items-center justify-between gap-2 border-b border-[var(--border-subtle)] px-4 py-3">
          <div className="flex min-w-0 items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              aria-label="Back to board"
              className="inline-flex h-7 items-center gap-1 rounded-lg px-2 text-[0.78125rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
            >
              <ArrowLeft className="h-3.5 w-3.5" />
              <span>Back</span>
            </button>
            {issue && (
              <>
                <span className="text-[var(--border-strong)]">/</span>
                <span className="truncate font-mono text-[0.78125rem] font-medium text-[var(--text-muted)]">
                  #{spaceName}/{issue.number}
                </span>
              </>
            )}
          </div>

          {issue && (
            <div className="flex items-center gap-2">
              {/* Status dropdown */}
              <select
                aria-label="Issue status"
                value={issue.status}
                onChange={(e) => {
                  const nextStatus = e.target.value as IssueStatus;
                  void handleStatusChange(nextStatus);
                }}
                className="h-7 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] px-2 text-[0.75rem] font-medium text-[var(--text-primary)] transition-colors hover:border-[var(--border-strong)] focus:border-[var(--accent)]"
              >
                {KANBAN_COLUMNS.map((col) => (
                  <option key={col.status} value={col.status}>
                    {col.label}
                  </option>
                ))}
              </select>

              {/* Delete with 2-step inline confirmation */}
              {confirmDelete ? (
                <div className="flex items-center gap-1 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-2 py-0.5">
                  <span className="text-[0.71875rem] font-medium text-[var(--status-danger-text)]">
                    Delete?
                  </span>
                  <button
                    type="button"
                    disabled={deleting}
                    onClick={handleDeleteConfirm}
                    className="rounded bg-[var(--status-danger)] px-1.5 py-0.5 text-[0.6875rem] font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-50"
                  >
                    {deleting ? "…" : "Confirm"}
                  </button>
                  <button
                    type="button"
                    onClick={() => setConfirmDelete(false)}
                    className="rounded px-1.5 py-0.5 text-[0.6875rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
                  >
                    Cancel
                  </button>
                </div>
              ) : (
                <button
                  type="button"
                  onClick={() => setConfirmDelete(true)}
                  aria-label="Delete issue"
                  title="Delete issue"
                  className="inline-flex h-7 w-7 items-center justify-center rounded-lg text-[var(--text-muted)] transition-colors hover:bg-[var(--status-danger-bg)] hover:text-[var(--status-danger)]"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </button>
              )}
            </div>
          )}
        </header>

        {/* Inline mutation error banner (always visible inside drawer above backdrop) */}
        {mutationError && (
          <div
            role="alert"
            className="mx-5 mt-3 flex shrink-0 items-center justify-between gap-2 rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3.5 py-2 text-[0.78125rem] text-[var(--status-danger-text)]"
          >
            <span className="flex items-center gap-2">
              <AlertCircle className="h-4 w-4 shrink-0" />
              <span>{mutationError}</span>
            </span>
            <button
              type="button"
              onClick={() => setMutationError(null)}
              aria-label="Dismiss error"
              className="rounded p-0.5 hover:bg-black/10"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        )}

        {/* Scrollable Body */}
        <div className="min-h-0 flex-1 overflow-y-auto px-5 py-4">
          {loading && !issue ? (
            <div className="flex h-48 items-center justify-center gap-2 text-[0.8125rem] text-[var(--text-muted)]">
              <Loader2 className="h-4 w-4 animate-spin" />
              <span>Loading issue…</span>
            </div>
          ) : error && !issue ? (
            <div className="rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] p-4 text-[0.8125rem] text-[var(--status-danger-text)]">
              {error}
            </div>
          ) : issue ? (
            <div className="space-y-5">
              {/* Inline-editable Title */}
              <div>
                {editingTitle ? (
                  <div className="flex items-center gap-2">
                    <input
                      type="text"
                      autoFocus
                      value={titleDraft}
                      onChange={(e) => setTitleDraft(e.target.value)}
                      onBlur={() => void commitTitle()}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") {
                          e.preventDefault();
                          void commitTitle();
                        } else if (e.key === "Escape") {
                          e.stopPropagation();
                          setEditingTitle(false);
                        }
                      }}
                      aria-label="Issue title"
                      className="w-full rounded-lg border border-[var(--accent)] bg-[var(--bg-input)] px-2.5 py-1.5 text-[1.0625rem] font-semibold tracking-tight text-[var(--text-primary)]"
                    />
                  </div>
                ) : (
                  <button
                    type="button"
                    onClick={startEditTitle}
                    title="Click to edit title"
                    className="group flex w-full items-start justify-between gap-2 rounded-lg px-1 py-0.5 text-left transition-colors hover:bg-[var(--bg-hover)]"
                  >
                    <h2 className="text-[1.0625rem] font-semibold leading-snug tracking-tight text-[var(--text-primary)]">
                      {issue.title}
                    </h2>
                    <Pencil className="mt-1 h-3.5 w-3.5 shrink-0 text-[var(--text-muted)] opacity-0 transition-opacity group-hover:opacity-100" />
                  </button>
                )}

                <div
                  className="mt-1 px-1 text-[0.71875rem] text-[var(--text-muted)]"
                  title={formatFullTimestamp(issue.createdAt)}
                >
                  Created {formatRelativeTime(issue.createdAt)}
                  {issue.updatedAt !== issue.createdAt &&
                    ` · Updated ${formatRelativeTime(issue.updatedAt)}`}
                </div>
              </div>

              {/* Labels section */}
              <div className="relative" ref={labelPickerRef}>
                <div className="flex flex-wrap items-center gap-1.5">
                  {issueLabels.map((label) => (
                    <LabelPill
                      key={label.id}
                      name={label.name}
                      color={label.color}
                      size="sm"
                      onRemove={() => void handleToggleIssueLabel(label.name)}
                    />
                  ))}
                  <button
                    type="button"
                    onClick={() => setLabelPickerOpen((open) => !open)}
                    className="inline-flex h-[1.5rem] items-center gap-1 rounded-full border border-dashed border-[var(--border-strong)] px-2.5 text-[0.71875rem] font-medium text-[var(--text-secondary)] transition-colors hover:border-[var(--accent)] hover:text-[var(--accent-text)]"
                  >
                    <Tag className="h-3 w-3" />
                    <span>{issueLabels.length === 0 ? "Add label" : "Edit labels"}</span>
                  </button>
                </div>

                {labelPickerOpen && (
                  <div className="mt-2 w-72 rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] p-3 shadow-[var(--shadow-md)]">
                    <div className="mb-2 text-[0.6875rem] font-semibold uppercase tracking-wide text-[var(--text-muted)]">
                      Toggle labels
                    </div>

                    {spaceLabels.length > 0 ? (
                      <div className="max-h-40 space-y-1 overflow-y-auto">
                        {spaceLabels.map((label) => {
                          const attached = issueLabels.some(
                            (l) => l.name.toLowerCase() === label.name.toLowerCase(),
                          );
                          return (
                            <button
                              key={label.id}
                              type="button"
                              onClick={() => void handleToggleIssueLabel(label.name)}
                              className={`flex w-full items-center justify-between rounded-lg px-2 py-1.5 text-left text-[0.78125rem] transition-colors ${
                                attached
                                  ? "bg-[var(--accent-soft)] text-[var(--text-primary)]"
                                  : "text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                              }`}
                            >
                              <span className="flex min-w-0 items-center gap-2">
                                <span
                                  className="h-2.5 w-2.5 shrink-0 rounded-full"
                                  style={{ backgroundColor: label.color }}
                                />
                                <span className="truncate">{label.name}</span>
                              </span>
                              {attached && (
                                <Check className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
                              )}
                            </button>
                          );
                        })}
                      </div>
                    ) : (
                      <p className="py-1 text-[0.75rem] text-[var(--text-muted)]">
                        No space labels yet — create one below.
                      </p>
                    )}

                    {/* Create new colored label */}
                    <form
                      onSubmit={handleCreateAndAttachLabel}
                      className="mt-2.5 border-t border-[var(--border-subtle)] pt-2.5"
                    >
                      <div className="mb-1.5 text-[0.6875rem] font-semibold uppercase tracking-wide text-[var(--text-muted)]">
                        Create new label
                      </div>
                      <div className="flex items-center gap-1.5">
                        <input
                          type="text"
                          value={newLabelName}
                          onChange={(e) => setNewLabelName(e.target.value)}
                          placeholder="Label name…"
                          aria-label="New label name"
                          className="h-7 min-w-0 flex-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] px-2 text-[0.75rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
                        />
                        <button
                          type="submit"
                          disabled={!newLabelName.trim() || creatingLabel}
                          className="inline-flex h-7 items-center gap-1 rounded-lg bg-[var(--accent)] px-2.5 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-45"
                        >
                          <Plus className="h-3 w-3" />
                          <span>Add</span>
                        </button>
                      </div>

                      <div className="mt-2 flex flex-wrap gap-1.5">
                        {ISSUE_LABEL_PALETTE.map((hex) => (
                          <button
                            key={hex}
                            type="button"
                            aria-label={`Select color ${hex}`}
                            onClick={() => {
                              setNewLabelColor(hex);
                              setColorManuallyPicked(true);
                            }}
                            style={{ backgroundColor: hex }}
                            className={`h-4 w-4 rounded-full transition-transform hover:scale-110 ${
                              newLabelColor.toLowerCase() === hex.toLowerCase()
                                ? "ring-2 ring-[var(--text-primary)] ring-offset-2 ring-offset-[var(--bg-surface-elevated)]"
                                : ""
                            }`}
                          />
                        ))}
                      </div>

                      {labelError && (
                        <p className="mt-1.5 text-[0.71875rem] text-[var(--status-danger-text)]">
                          {labelError}
                        </p>
                      )}
                    </form>
                  </div>
                )}
              </div>

              {/* Description section (Markdown with Edit/Preview toggle) */}
              <section className="border-t border-[var(--border-subtle)] pt-4">
                <div className="mb-2 flex items-center justify-between">
                  <h3 className="text-[0.75rem] font-semibold uppercase tracking-wide text-[var(--text-muted)]">
                    Description
                  </h3>
                  {!editingDesc && issue.description.trim().length > 0 && (
                    <button
                      type="button"
                      onClick={startEditDesc}
                      className="inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                    >
                      <Pencil className="h-3 w-3" />
                      <span>Edit</span>
                    </button>
                  )}
                </div>

                {editingDesc ? (
                  <div className="overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--bg-input)] focus-within:border-[var(--accent)]">
                    <div className="flex items-center justify-between border-b border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-2.5 py-1.5">
                      <div className="inline-flex gap-1">
                        <button
                          type="button"
                          onClick={() => setDescTab("edit")}
                          className={`inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[0.75rem] font-medium transition-colors ${
                            descTab === "edit"
                              ? "bg-[var(--bg-surface)] text-[var(--text-primary)] shadow-[var(--shadow-sm)]"
                              : "text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                          }`}
                        >
                          <Pencil className="h-3 w-3" />
                          <span>Write</span>
                        </button>
                        <button
                          type="button"
                          onClick={() => setDescTab("preview")}
                          className={`inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[0.75rem] font-medium transition-colors ${
                            descTab === "preview"
                              ? "bg-[var(--bg-surface)] text-[var(--text-primary)] shadow-[var(--shadow-sm)]"
                              : "text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                          }`}
                        >
                          <Eye className="h-3 w-3" />
                          <span>Preview</span>
                        </button>
                      </div>
                      <span className="text-[0.6875rem] text-[var(--text-muted)]">
                        Markdown · ⌘↵ to save
                      </span>
                    </div>

                    {descTab === "edit" ? (
                      <textarea
                        autoFocus
                        rows={7}
                        value={descDraft}
                        onChange={(e) => setDescDraft(e.target.value)}
                        onKeyDown={(e) => {
                          if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                            e.preventDefault();
                            void commitDesc();
                          } else if (e.key === "Escape") {
                            e.stopPropagation();
                            setEditingDesc(false);
                          }
                        }}
                        placeholder="Add Markdown description, acceptance criteria, or notes…"
                        aria-label="Issue description"
                        className="w-full resize-y bg-transparent p-3 text-[0.8125rem] leading-relaxed text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none"
                      />
                    ) : (
                      <div className="min-h-[8.75rem] p-3">
                        {descDraft.trim() ? (
                          <MarkdownRenderer content={descDraft} />
                        ) : (
                          <p className="text-[0.78125rem] italic text-[var(--text-muted)]">
                            Nothing to preview.
                          </p>
                        )}
                      </div>
                    )}

                    <div className="flex items-center justify-end gap-2 border-t border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-2">
                      <button
                        type="button"
                        onClick={() => setEditingDesc(false)}
                        className="rounded-lg px-2.5 py-1 text-[0.75rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                      >
                        Cancel
                      </button>
                      <button
                        type="button"
                        disabled={savingDesc}
                        onClick={() => void commitDesc()}
                        className="rounded-lg bg-[var(--accent)] px-3 py-1 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-50"
                      >
                        {savingDesc ? "Saving…" : "Save"}
                      </button>
                    </div>
                  </div>
                ) : issue.description.trim().length > 0 ? (
                  <div
                    onDoubleClick={startEditDesc}
                    className="rounded-xl border border-transparent px-1 py-0.5 transition-colors hover:border-[var(--border-subtle)]"
                  >
                    <MarkdownRenderer content={issue.description} />
                  </div>
                ) : (
                  <div className="flex items-center justify-between rounded-xl border border-dashed border-[var(--border-subtle)] px-3.5 py-3">
                    <span className="text-[0.78125rem] text-[var(--text-muted)]">
                      No description yet.
                    </span>
                    <button
                      type="button"
                      onClick={startEditDesc}
                      className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1 text-[0.75rem] font-medium text-[var(--accent-text)] transition-colors hover:bg-[var(--accent-soft)]"
                    >
                      <Plus className="h-3.5 w-3.5" />
                      <span>Add description</span>
                    </button>
                  </div>
                )}
              </section>

              {/* Attached Images Gallery */}
              {issue.imagePaths.length > 0 && (
                <section className="border-t border-[var(--border-subtle)] pt-4">
                  <h3 className="mb-2 text-[0.75rem] font-semibold uppercase tracking-wide text-[var(--text-muted)]">
                    Attachments ({issue.imagePaths.length})
                  </h3>
                  <div className="flex flex-wrap gap-2.5">
                    {issue.imagePaths.map((path, idx) => {
                      const canRenderImg = isRenderableImageUrl(path);
                      const filename = extractFilename(path);
                      return (
                        <button
                          key={`${path}-${idx}`}
                          type="button"
                          onClick={() => setLightboxIndex(idx)}
                          className="group relative flex h-[5.75rem] w-[7.75rem] flex-col items-center justify-center overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] transition-all hover:border-[var(--accent)]"
                          title={path}
                        >
                          {canRenderImg ? (
                            <img
                              src={path}
                              alt={filename}
                              className="h-full w-full object-cover transition-transform duration-150 group-hover:scale-105"
                            />
                          ) : (
                            <div className="flex flex-col items-center gap-1.5 px-2 text-center">
                              <ImageIcon className="h-5 w-5 text-[var(--text-muted)]" />
                              <span className="line-clamp-2 break-all text-[0.65625rem] text-[var(--text-secondary)]">
                                {filename}
                              </span>
                            </div>
                          )}
                        </button>
                      );
                    })}
                  </div>
                </section>
              )}

              {/* Comments Thread */}
              <section className="border-t border-[var(--border-subtle)] pt-4">
                <h3 className="mb-3 text-[0.75rem] font-semibold uppercase tracking-wide text-[var(--text-muted)]">
                  Comments ({comments.length})
                </h3>

                {comments.length === 0 ? (
                  <p className="mb-3 text-[0.78125rem] text-[var(--text-muted)]">
                    No comments yet.
                  </p>
                ) : (
                  <div className="mb-4 space-y-3">
                    {comments.map((comment) => {
                      const isBotAuthor = comment.authorType.toLowerCase() === "bot";
                      return (
                        <article
                          key={comment.id}
                          className="rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-3"
                        >
                          <div className="mb-1.5 flex items-center justify-between gap-2">
                            <div className="flex items-center gap-1.5">
                              <span
                                className={`inline-flex h-5 w-5 items-center justify-center rounded-full ${
                                  isBotAuthor
                                    ? "bg-[var(--accent-soft)] text-[var(--accent-text)]"
                                    : "bg-[var(--bg-active)] text-[var(--text-secondary)]"
                                }`}
                              >
                                {isBotAuthor ? (
                                  <BotIcon className="h-3 w-3" />
                                ) : (
                                  <UserIcon className="h-3 w-3" />
                                )}
                              </span>
                              <span className="text-[0.78125rem] font-semibold text-[var(--text-primary)]">
                                {comment.authorName}
                              </span>
                            </div>
                            <time
                              dateTime={comment.createdAt}
                              title={formatFullTimestamp(comment.createdAt)}
                              className="text-[0.6875rem] text-[var(--text-muted)]"
                            >
                              {formatRelativeTime(comment.createdAt)}
                            </time>
                          </div>
                          <MarkdownRenderer content={comment.body} />
                        </article>
                      );
                    })}
                  </div>
                )}

                {/* Add comment composer */}
                <form
                  onSubmit={handleCommentSubmit}
                  className="overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-input)] focus-within:border-[var(--accent)]"
                >
                  <textarea
                    rows={3}
                    value={commentDraft}
                    onChange={(e) => setCommentDraft(e.target.value)}
                    onKeyDown={(e) => {
                      if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                        e.preventDefault();
                        void handleCommentSubmit();
                      }
                    }}
                    placeholder="Write a comment… (Markdown supported, ⌘↵ to send)"
                    aria-label="Add a comment"
                    className="w-full resize-none bg-transparent p-3 text-[0.8125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none"
                  />
                  <div className="flex items-center justify-between border-t border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-2">
                    <span className="text-[0.6875rem] text-[var(--text-muted)]">
                      Markdown supported
                    </span>
                    <button
                      type="submit"
                      disabled={!commentDraft.trim() || submittingComment}
                      className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-45"
                    >
                      <Send className="h-3 w-3" />
                      <span>{submittingComment ? "Posting…" : "Comment"}</span>
                    </button>
                  </div>
                </form>
              </section>
            </div>
          ) : null}
        </div>

        {/* Footer: Send to Space Bot (only shown when space has a bot) */}
        {issue && spaceBot && (
          <footer className="flex shrink-0 items-center justify-end border-t border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-5 py-3">
            <button
              type="button"
              disabled={sendingToBot}
              onClick={() => void handleSendToBotClick()}
              className="inline-flex items-center gap-2 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-white shadow-[var(--shadow-sm)] transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-50"
            >
              {sendingToBot ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <BotIcon className="h-3.5 w-3.5" />
              )}
              <span>{sendingToBot ? "Sending…" : "Send to Space Bot"}</span>
            </button>
          </footer>
        )}
      </aside>

      {/* Image Lightbox Modal */}
      {issue && lightboxIndex !== null && issue.imagePaths[lightboxIndex] && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/80 p-6 backdrop-blur-sm"
          onClick={() => setLightboxIndex(null)}
          role="dialog"
          aria-modal="true"
          aria-label="Image attachment preview"
        >
          <button
            type="button"
            onClick={() => setLightboxIndex(null)}
            aria-label="Close image preview"
            className="absolute top-4 right-4 inline-flex h-9 w-9 items-center justify-center rounded-full bg-white/10 text-white transition-colors hover:bg-white/20"
          >
            <X className="h-5 w-5" />
          </button>

          {issue.imagePaths.length > 1 && (
            <>
              <button
                type="button"
                aria-label="Previous image"
                onClick={(e) => {
                  e.stopPropagation();
                  setLightboxIndex(
                    (lightboxIndex - 1 + issue.imagePaths.length) % issue.imagePaths.length,
                  );
                }}
                className="absolute left-4 inline-flex h-10 w-10 items-center justify-center rounded-full bg-white/10 text-white transition-colors hover:bg-white/20"
              >
                <ChevronLeft className="h-5 w-5" />
              </button>
              <button
                type="button"
                aria-label="Next image"
                onClick={(e) => {
                  e.stopPropagation();
                  setLightboxIndex((lightboxIndex + 1) % issue.imagePaths.length);
                }}
                className="absolute right-4 inline-flex h-10 w-10 items-center justify-center rounded-full bg-white/10 text-white transition-colors hover:bg-white/20"
              >
                <ChevronRight className="h-5 w-5" />
              </button>
            </>
          )}

          <div
            className="flex max-h-[85vh] max-w-[90vw] flex-col items-center gap-3"
            onClick={(e) => e.stopPropagation()}
          >
            {isRenderableImageUrl(issue.imagePaths[lightboxIndex]) ? (
              <img
                src={issue.imagePaths[lightboxIndex]}
                alt={extractFilename(issue.imagePaths[lightboxIndex])}
                className="max-h-[78vh] max-w-full rounded-xl object-contain shadow-2xl"
              />
            ) : (
              <div className="flex flex-col items-center gap-3 rounded-2xl border border-white/15 bg-[var(--bg-surface)] px-8 py-6 text-center">
                <ImageIcon className="h-10 w-10 text-[var(--text-muted)]" />
                <div className="text-[0.875rem] font-medium text-[var(--text-primary)]">
                  {extractFilename(issue.imagePaths[lightboxIndex])}
                </div>
                <p className="max-w-md break-all font-mono text-[0.71875rem] text-[var(--text-muted)]">
                  {issue.imagePaths[lightboxIndex]}
                </p>
              </div>
            )}
            <div className="text-[0.75rem] text-white/80">
              {extractFilename(issue.imagePaths[lightboxIndex])}
              {issue.imagePaths.length > 1 &&
                ` (${lightboxIndex + 1} / ${issue.imagePaths.length})`}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
