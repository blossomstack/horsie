import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { UserInboxAnswer, UserInboxQuestion } from "../api";
import { QuestionForm } from "../features/inbox/QuestionForm";

const db: UserInboxQuestion = {
  id: "q1",
  prompt: "Database?",
  multi: false,
  allowOther: false,
  defaultOptionIds: ["pg"],
  options: [
    { id: "pg", label: "Postgres" },
    { id: "sqlite", label: "SQLite" },
  ],
};
const why: UserInboxQuestion = { id: "q2", prompt: "Why?", multi: false, allowOther: true, options: [] };
const questions = [db, why];

function form(answers: UserInboxAnswer[] | undefined, onSubmit: ReturnType<typeof vi.fn>) {
  return (
    <QuestionForm formId="it" kind="question" questions={questions} answers={answers} onSubmit={onSubmit} />
  );
}

describe("QuestionForm with answers saved on another device", () => {
  it("never sends an untouched default over an answer saved elsewhere", async () => {
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    const { rerender } = render(form([], onSubmit));
    expect(screen.getByRole("radio", { name: /Postgres/ })).toHaveAttribute("aria-checked", "true");

    // Live update: another client saved q1 = sqlite.
    rerender(form([{ questionId: "q1", optionIds: ["sqlite"], optionLabels: ["SQLite"] }], onSubmit));
    expect(screen.getByTestId("answered-it-q1")).toHaveTextContent("SQLite");

    fireEvent.change(screen.getByLabelText("Answer for Why?"), { target: { value: "fast" } });
    fireEvent.click(screen.getByRole("button", { name: /Submit/ }));
    await vi.waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    expect(onSubmit.mock.calls[0][0]).toEqual([{ questionId: "q2", optionIds: [], otherText: "fast" }]);
  });

  it("keeps a choice the user made before the live update", async () => {
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    const { rerender } = render(form([], onSubmit));
    fireEvent.click(screen.getByRole("radio", { name: /SQLite/ }));
    fireEvent.click(screen.getByRole("radio", { name: /Postgres/ }));

    rerender(form([{ questionId: "q1", optionIds: ["sqlite"], optionLabels: ["SQLite"] }], onSubmit));
    expect(screen.queryByTestId("answered-it-q1")).toBeNull();

    fireEvent.change(screen.getByLabelText("Answer for Why?"), { target: { value: "fast" } });
    fireEvent.click(screen.getByRole("button", { name: /Submit/ }));
    await vi.waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    expect(onSubmit.mock.calls[0][0]).toEqual([
      { questionId: "q1", optionIds: ["pg"] },
      { questionId: "q2", optionIds: [], otherText: "fast" },
    ]);
  });

  it("an untouched default is still sent when nothing is saved", async () => {
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    render(form([], onSubmit));
    fireEvent.change(screen.getByLabelText("Answer for Why?"), { target: { value: "fast" } });
    fireEvent.click(screen.getByRole("button", { name: /Submit/ }));
    await vi.waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    expect(onSubmit.mock.calls[0][0]).toEqual([
      { questionId: "q1", optionIds: ["pg"] },
      { questionId: "q2", optionIds: [], otherText: "fast" },
    ]);
  });
});
