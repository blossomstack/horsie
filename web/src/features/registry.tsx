import type { AppRoute } from "../state";
import { ChatPlaceholder } from "./chat/ChatPlaceholder";
import { CommsPlaceholder } from "./comms/CommsPlaceholder";
import { InboxPlaceholder } from "./inbox/InboxPlaceholder";
import { IssuesPlaceholder } from "./kanban/IssuesPlaceholder";
import { PagePlaceholder } from "./pages/PagePlaceholder";
import { SettingsPlaceholder } from "./settings/SettingsPlaceholder";

/**
 * Central feature slot registry mapping each `AppRoute` to its feature view.
 * Phases 2–6 swap their real feature components in here while keeping all
 * feature implementation isolated under `web/src/features/<feature>/`.
 */
export function FeatureView({ route }: { route: AppRoute }) {
  switch (route.kind) {
    case "horsie":
      return <ChatPlaceholder mode="horsie" />;
    case "maintainer":
      return <ChatPlaceholder mode="maintainer" spaceId={route.spaceId} />;
    case "session":
      return (
        <ChatPlaceholder
          mode="session"
          spaceId={route.spaceId}
          sessionId={route.sessionId}
        />
      );
    case "issues":
      return <IssuesPlaceholder spaceId={route.spaceId} issueId={route.issueId} />;
    case "comms":
      return <CommsPlaceholder />;
    case "inbox":
      return <InboxPlaceholder />;
    case "page":
      return <PagePlaceholder pageId={route.pageId} spaceId={route.spaceId} />;
    case "settings":
      return <SettingsPlaceholder spaceId={route.spaceId} />;
  }
}
