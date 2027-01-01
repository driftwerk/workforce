import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { myMediaApi, type NewMediaAccount } from "@/lib/api/my-media";

const LIST = ["my-media"];
const modelsKey = (connector: string, account: string) => ["my-media-models", connector, account];

export function useMyMedia() {
  return useQuery({ queryKey: LIST, queryFn: myMediaApi.list, staleTime: 10_000 });
}

function useAccountsChanged() {
  const qc = useQueryClient();
  return () => {
    qc.invalidateQueries({ queryKey: LIST });
    qc.invalidateQueries({ queryKey: ["my-vault"] });
  };
}

export function useAddMediaAccount(connector: string) {
  const changed = useAccountsChanged();
  return useMutation({
    mutationFn: (account: NewMediaAccount) => myMediaApi.add(connector, account),
    onSuccess: changed,
  });
}

export function useRemoveMediaAccount(connector: string) {
  const qc = useQueryClient();
  const changed = useAccountsChanged();
  return useMutation({
    mutationFn: (account: string) => myMediaApi.remove(connector, account),
    onSuccess: (_, account) => {
      qc.removeQueries({ queryKey: modelsKey(connector, account) });
      changed();
    },
  });
}

export function useMediaModels(connector: string, account: string) {
  return useQuery({
    queryKey: modelsKey(connector, account),
    queryFn: () => myMediaApi.models(connector, account),
    staleTime: 60_000,
    retry: false,
  });
}

export function useRefreshMediaModels(connector: string, account: string) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: () => myMediaApi.models(connector, account, true),
    onSuccess: (listed) => qc.setQueryData(modelsKey(connector, account), listed),
  });
}

export function useChooseMediaModel(connector: string, account: string) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ makes, model }: { makes: string; model: string | null }) =>
      myMediaApi.choose(connector, account, makes, model),
    onSuccess: (listed) => {
      qc.setQueryData(modelsKey(connector, account), listed);
      qc.invalidateQueries({ queryKey: ["my-vault"] });
    },
  });
}
