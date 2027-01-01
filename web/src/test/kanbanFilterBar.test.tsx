import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it } from "vitest";
import type { IssueLabel } from "../api/issues";
import { KanbanFilterBar } from "../features/kanban/KanbanFilterBar";

const LABELS: IssueLabel[] = [
  {
    id: "l-bug",
    spaceId: "sp",
    name: "bug",
    color: "#d73a4a",
    description: "",
    createdAt: "2026-01-01T00:00:00Z",
  },
  {
    id: "l-multi",
    spaceId: "sp",
    name: "needs review",
    color: "#f9a03f",
    description: "",
    createdAt: "2026-01-01T00:00:00Z",
  },
  {
    id: "l-ui",
    spaceId: "sp",
    name: "ui",
    color: "#c25ab8",
    description: "",
    createdAt: "2026-01-01T00:00:00Z",
  },
];

function Harness({ initial = "", labels = LABELS }: { initial?: string; labels?: IssueLabel[] }) {
  const [query, setQuery] = useState(initial);
  return (
    <div>
      <input aria-label="Other input" />
      <KanbanFilterBar query={query} onQueryChange={setQuery} spaceLabels={labels} />
    </div>
  );
}

describe("KanbanFilterBar", () => {
  it("opens qualifier autocomplete on focus, navigates with arrows, and inserts with Enter/Tab", () => {
    render(<Harness />);
    const input = screen.getByLabelText("Search issues") as HTMLInputElement;

    fireEvent.focus(input);
    const popover = screen.getByTestId("kanban-filter-autocomplete");
    const options = within(popover).getAllByRole("option");
    expect(options[0]).toHaveAttribute("aria-selected", "true");
    expect(options[0]).toHaveTextContent("is:open");

    // ArrowDown twice -> `status:` (index 2)
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(within(popover).getAllByRole("option")[2]).toHaveAttribute("aria-selected", "true");

    // Enter inserts `status:` and keeps dropdown open with status options
    fireEvent.keyDown(input, { key: "Enter" });
    expect(input.value).toBe("status:");

    const statusOptions = within(screen.getByTestId("kanban-filter-autocomplete")).getAllByRole(
      "option",
    );
    expect(statusOptions.map((o) => o.textContent)).toEqual([
      "status:todoTodo",
      "status:in_progressIn Progress",
      "status:reviewReview",
      "status:doneDone",
    ]);

    // ArrowDown -> status:in_progress, Tab completes and closes dropdown
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "Tab" });
    expect(input.value).toBe("status:in_progress ");
    expect(screen.queryByTestId("kanban-filter-autocomplete")).not.toBeInTheDocument();
  });

  it("suggests space labels with color dots and auto-quotes multi-word labels", () => {
    render(<Harness />);
    const input = screen.getByLabelText("Search issues") as HTMLInputElement;

    fireEvent.focus(input);
    fireEvent.change(input, { target: { value: "label:", selectionStart: 6 } });

    const popover = screen.getByTestId("kanban-filter-autocomplete");
    const multiOption = within(popover).getByRole("option", { name: /needs review/i });
    expect(multiOption).toBeInTheDocument();

    fireEvent.click(multiOption);
    expect(input.value).toBe('label:"needs review" ');
    expect(screen.queryByTestId("kanban-filter-autocomplete")).not.toBeInTheDocument();
  });

  it("closes dropdown on first Escape and blurs input on second Escape", () => {
    render(<Harness />);
    const input = screen.getByLabelText("Search issues") as HTMLInputElement;

    act(() => {
      input.focus();
    });
    expect(screen.getByTestId("kanban-filter-autocomplete")).toBeInTheDocument();
    expect(document.activeElement).toBe(input);

    // First Escape closes dropdown, keeps focus
    fireEvent.keyDown(input, { key: "Escape" });
    expect(screen.queryByTestId("kanban-filter-autocomplete")).not.toBeInTheDocument();
    expect(document.activeElement).toBe(input);

    // Second Escape blurs input
    fireEvent.keyDown(input, { key: "Escape" });
    expect(document.activeElement).not.toBe(input);
  });

  it("focuses on `/` shortcut when not typing in an editable field, and ignores `/` inside other inputs", () => {
    render(<Harness />);
    const input = screen.getByLabelText("Search issues") as HTMLInputElement;
    const other = screen.getByLabelText("Other input") as HTMLInputElement;

    // While focused in another input, `/` must NOT hijack focus
    other.focus();
    fireEvent.keyDown(other, { key: "/" });
    expect(document.activeElement).toBe(other);

    // Blur other input; `/` now focuses the filter bar
    other.blur();
    fireEvent.keyDown(document.body, { key: "/" });
    expect(document.activeElement).toBe(input);
    expect(screen.getByTestId("kanban-filter-autocomplete")).toBeInTheDocument();
  });

  it("clears the query via inline X button and toggles `is:open` via quick pill", () => {
    render(<Harness initial="label:bug" />);
    const input = screen.getByLabelText("Search issues") as HTMLInputElement;

    const openPill = screen.getByRole("button", { name: "is:open" });
    expect(openPill).toHaveAttribute("aria-pressed", "false");

    fireEvent.click(openPill);
    expect(input.value).toBe("label:bug is:open");
    expect(openPill).toHaveAttribute("aria-pressed", "true");

    fireEvent.click(openPill);
    expect(input.value).toBe("label:bug");
    expect(openPill).toHaveAttribute("aria-pressed", "false");

    fireEvent.click(screen.getByLabelText("Clear search"));
    expect(input.value).toBe("");
    expect(document.activeElement).toBe(input);
  });

  it("toggles the suggestions popover open and closed via the filter button", () => {
    render(<Harness />);
    const input = screen.getByLabelText("Search issues") as HTMLInputElement;
    const toggleBtn = screen.getByRole("button", { name: "Show filter suggestions" });

    // Initially closed and unfocused
    expect(screen.queryByTestId("kanban-filter-autocomplete")).not.toBeInTheDocument();
    expect(document.activeElement).not.toBe(input);

    // First click focuses input and opens suggestions popover
    fireEvent.mouseDown(toggleBtn);
    fireEvent.click(toggleBtn);
    expect(document.activeElement).toBe(input);
    expect(screen.getByTestId("kanban-filter-autocomplete")).toBeInTheDocument();

    // Second click closes suggestions popover
    fireEvent.mouseDown(toggleBtn);
    fireEvent.click(toggleBtn);
    expect(screen.queryByTestId("kanban-filter-autocomplete")).not.toBeInTheDocument();
  });
});
