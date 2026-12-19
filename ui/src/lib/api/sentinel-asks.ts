import { gateway } from "../api-client";

/** "dangerous": acts on its own; "risky": asks first. */
export type Asks = "dangerous" | "risky";

/** A rule a person set that makes the agent ask before a tool either way. */
export interface StillAsked {
  by: "policy" | "rule";
  name: string;
  tool: string;
}

export interface SentinelAsks {
  asks: Asks;
  /** Whether the viewer may flip it: the agent's owner or an admin. */
  can_change: boolean;
  /** What it asks about even when it acts on its own, each after "it". */
  never: string[];
  still_asked_by: StillAsked[];
}

const path = (agentId: string) => `/api/agents/${encodeURIComponent(agentId)}/sentinel-asks`;

export const sentinelAsksApi = {
  get: (agentId: string) => gateway.get<SentinelAsks>(path(agentId)),
  set: (agentId: string, asks: Asks) => gateway.put<void>(path(agentId), { asks }),
};
