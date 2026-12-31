import { describe, expect, it } from "vitest";
import { formatRoute, isSpaceRailRoute, parseRoute, type AppRoute } from "../state/router";

describe("router", () => {
  const cases: Array<[string, AppRoute]> = [
    ["/", { kind: "horsie" }],
    ["/hq", { kind: "horsie" }],
    ["/inbox", { kind: "inbox" }],
    ["/comms", { kind: "comms" }],
    ["/settings", { kind: "settings" }],
    ["/spaces/sp-1/maintainer", { kind: "maintainer", spaceId: "sp-1" }],
    ["/spaces/sp-1/sessions/sess-9", { kind: "session", spaceId: "sp-1", sessionId: "sess-9" }],
    ["/spaces/sp-1/issues", { kind: "issues", spaceId: "sp-1", issueId: undefined }],
    ["/spaces/sp-1/issues/iss-2", { kind: "issues", spaceId: "sp-1", issueId: "iss-2" }],
    ["/spaces/sp-1/pages/pg-1", { kind: "page", spaceId: "sp-1", pageId: "pg-1" }],
    ["/pages/pg-2", { kind: "page", pageId: "pg-2" }],
    ["/spaces/sp-1/settings", { kind: "settings", spaceId: "sp-1" }],
  ];

  it.each(cases)("parses %s", (path, expected) => {
    expect(parseRoute(path)).toEqual(expected);
  });

  it("formats routes back to canonical paths", () => {
    expect(formatRoute({ kind: "horsie" })).toBe("/hq");
    expect(formatRoute({ kind: "inbox" })).toBe("/inbox");
    expect(formatRoute({ kind: "maintainer", spaceId: "sp-1" })).toBe("/spaces/sp-1/maintainer");
    expect(formatRoute({ kind: "session", spaceId: "sp-1", sessionId: "s-1" })).toBe(
      "/spaces/sp-1/sessions/s-1",
    );
    expect(formatRoute({ kind: "issues", spaceId: "sp-1" })).toBe("/spaces/sp-1/issues");
    expect(formatRoute({ kind: "settings", spaceId: "sp-1" })).toBe("/spaces/sp-1/settings");
  });

  it("shows Column 2 space rail only on space views", () => {
    expect(isSpaceRailRoute({ kind: "horsie" })).toBe(false);
    expect(isSpaceRailRoute({ kind: "inbox" })).toBe(false);
    expect(isSpaceRailRoute({ kind: "comms" })).toBe(false);
    expect(isSpaceRailRoute({ kind: "settings" })).toBe(false);
    expect(isSpaceRailRoute({ kind: "settings", spaceId: "sp-1" })).toBe(false);
    expect(isSpaceRailRoute({ kind: "maintainer", spaceId: "sp-1" })).toBe(true);
    expect(isSpaceRailRoute({ kind: "session", spaceId: "sp-1", sessionId: "s-1" })).toBe(true);
    expect(isSpaceRailRoute({ kind: "issues", spaceId: "sp-1" })).toBe(true);
    expect(isSpaceRailRoute({ kind: "page", spaceId: "sp-1", pageId: "p-1" })).toBe(true);
    expect(isSpaceRailRoute({ kind: "page", pageId: "p-1" })).toBe(false);
  });
});
