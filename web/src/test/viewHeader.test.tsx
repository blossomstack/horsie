import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { useState, type ReactNode } from "react";
import { describe, expect, it } from "vitest";
import {
  revealInViewHeader,
  useViewHeaderSlots,
  ViewHeader,
  ViewHeaderContext,
  ViewTitle,
} from "../components";

/** A minimal stand-in for the AppShell title bar. */
function Shell({ children }: { children: ReactNode }) {
  const { slots, setTitleSlot, setActionsSlot, titleOverridden } = useViewHeaderSlots();
  return (
    <ViewHeaderContext.Provider value={slots}>
      <header data-testid="bar">
        {!titleOverridden && <ViewTitle>Default title</ViewTitle>}
        <div ref={setTitleSlot} />
        <div ref={setActionsSlot} />
      </header>
      <main>{children}</main>
    </ViewHeaderContext.Provider>
  );
}

function View({ custom }: { custom: boolean }) {
  const [count, setCount] = useState(0);
  return (
    <ViewHeader
      title={custom ? <ViewTitle>Custom {count}</ViewTitle> : undefined}
      actions={
        <button type="button" onClick={() => setCount((n) => n + 1)}>
          Bump
        </button>
      }
      overflowActions={<button type="button">Archive</button>}
    />
  );
}

describe("ViewHeader", () => {
  it("portals the view's title and actions into the shell bar, replacing the default title", () => {
    render(
      <Shell>
        <View custom />
      </Shell>,
    );
    const bar = screen.getByTestId("bar");
    expect(within(bar).getAllByRole("heading", { level: 1 })).toHaveLength(1);
    expect(within(bar).getByRole("heading", { name: "Custom 0" })).toBeInTheDocument();

    // Actions keep the view's state and handlers.
    fireEvent.click(within(bar).getByRole("button", { name: "Bump" }));
    expect(within(bar).getByRole("heading", { name: "Custom 1" })).toBeInTheDocument();
    expect(within(bar).getByRole("button", { name: "Archive" })).toBeInTheDocument();
    expect(within(bar).getByRole("button", { name: "More actions" })).toBeInTheDocument();
  });

  it("keeps the shell's default title when the view supplies none, and restores it on unmount", () => {
    const { rerender } = render(
      <Shell>
        <View custom={false} />
      </Shell>,
    );
    expect(screen.getByRole("heading", { name: "Default title" })).toBeInTheDocument();

    rerender(
      <Shell>
        <View custom />
      </Shell>,
    );
    expect(screen.queryByRole("heading", { name: "Default title" })).not.toBeInTheDocument();

    rerender(<Shell>{null}</Shell>);
    expect(screen.getByRole("heading", { name: "Default title" })).toBeInTheDocument();
  });

  it("toggles the overflow menu and closes it with Escape", () => {
    render(
      <Shell>
        <View custom={false} />
      </Shell>,
    );
    const more = screen.getByRole("button", { name: "More actions" });
    expect(more).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(more);
    expect(more).toHaveAttribute("aria-expanded", "true");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(more).toHaveAttribute("aria-expanded", "false");
  });

  it("reveals a collapsed control for keyboard shortcuts and closes after one-shot actions", () => {
    render(
      <Shell>
        <ViewHeader
          overflowActions={
            <>
              <input aria-label="Search" />
              <button type="button" data-close-overflow>
                Refresh
              </button>
            </>
          }
        />
      </Shell>,
    );
    const more = screen.getByRole("button", { name: "More actions" });
    act(() => revealInViewHeader(screen.getByRole("textbox", { name: "Search" })));
    expect(more).toHaveAttribute("aria-expanded", "true");

    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(more).toHaveAttribute("aria-expanded", "false");
  });

  it("renders inline when used outside the shell", () => {
    render(<View custom />);
    expect(screen.getByRole("heading", { name: "Custom 0" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Bump" })).toBeInTheDocument();
  });
});
