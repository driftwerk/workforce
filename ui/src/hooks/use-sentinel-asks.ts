import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { sentinelAsksApi } from "@/lib/api/sentinel-asks";
import type { Asks, SentinelAsks } from "@/lib/api/sentinel-asks";

export function useSentinelAsks(agentId: string) {
  return useQuery<SentinelAsks>({
    queryKey: ["sentinel-asks", agentId],
    queryFn: () => sentinelAsksApi.get(agentId),
  });
}

export function useSetSentinelAsks(agentId: string) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (asks: Asks) => sentinelAsksApi.set(agentId, asks),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["sentinel-asks", agentId] });
      qc.invalidateQueries({ queryKey: ["agent-settings", agentId] });
    },
  });
}
