import { KeyRound } from "lucide-react";
import type { McpSecretIssue } from "../../api/bots";
import { secretCodeHint } from "../../api/secrets";
import { useRouter } from "../../state";

/** "Secret `name` <hint>" plus a link to Settings → Secrets, for MCP server status rows. */
export function SecretIssueNotice({ issue }: { issue: McpSecretIssue }) {
  const { navigate } = useRouter();
  return (
    <div className="mt-1.5 flex flex-wrap items-center gap-x-2 gap-y-1 text-[0.75rem] text-[var(--status-warning-text)]">
      <KeyRound className="h-3.5 w-3.5 shrink-0" aria-hidden />
      <span>
        Secret <code className="font-mono">{issue.name}</code> {secretCodeHint(issue.code)}
      </span>
      <button
        type="button"
        onClick={() =>
          navigate({
            kind: "settings",
            tab: "secrets",
            secretSpaceId: issue.spaceId,
            secretName: issue.name,
          })
        }
        className="cursor-pointer font-medium text-[var(--accent-text)] underline-offset-2 hover:underline"
      >
        Open Secrets settings
      </button>
    </div>
  );
}
