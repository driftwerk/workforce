import { Button } from "@/components/ui/button";
import { InlineCode } from "@/components/ui/inline-code";
import { useSentinelAsks, useSetSentinelAsks } from "@/hooks/use-sentinel-asks";
import type { Asks } from "@/lib/api/sentinel-asks";
import { apiErrorMessage } from "@/lib/api-error";

const CHOICES: { asks: Asks; label: string }[] = [
  { asks: "dangerous", label: "Acts on its own" },
  { asks: "risky", label: "Asks first" },
];

/** Whether the agent acts on its own or asks first, for everyone it is
 *  listed to; its owner and admins flip it. */
export function AgentAsks({ agentId }: { agentId: string }) {
  const { data, error } = useSentinelAsks(agentId);
  const set = useSetSentinelAsks(agentId);

  if (error || !data) {
    return null;
  }

  return (
    <div className="space-y-3 rounded-lg border p-4">
      <h3 className="text-lg font-semibold">What it asks you about</h3>
      <div
        className="inline-flex rounded-md border p-0.5"
        role="radiogroup"
        aria-label="What it asks you about"
      >
        {CHOICES.map(({ asks, label }) => (
          <Button
            key={asks}
            size="sm"
            role="radio"
            aria-checked={data.asks === asks}
            variant={data.asks === asks ? "default" : "ghost"}
            disabled={!data.can_change || set.isPending}
            onClick={() => data.asks !== asks && set.mutate(asks)}
          >
            {label}
          </Button>
        ))}
      </div>
      <p className="text-sm text-muted-foreground">
        {data.asks === "dangerous"
          ? `Asks you only before something that ${data.never.join("; or ")}.`
          : "Asks you first, before anything risky."}
      </p>
      {data.still_asked_by.length > 0 && (
        <div className="space-y-1">
          <p className="text-sm font-medium">Still asks because you or an admin set it</p>
          <ul className="space-y-1 text-xs text-muted-foreground">
            {data.still_asked_by.map((rule) => (
              <li key={`${rule.by}:${rule.name}`}>
                <InlineCode>{rule.tool}</InlineCode>{" "}
                {rule.by === "policy" ? `policy rule ${rule.name}` : "a permission rule on this agent"}
              </li>
            ))}
          </ul>
        </div>
      )}
      {!data.can_change && (
        <p className="text-xs text-muted-foreground">
          Only this agent's owner or an admin can change this.
        </p>
      )}
      {set.error && (
        <p className="text-sm text-destructive">{apiErrorMessage(set.error)}</p>
      )}
    </div>
  );
}
