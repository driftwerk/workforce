import {
  useQuery,
  useMutation,
  useQueryClient,
  keepPreviousData,
} from "@tanstack/react-query";
import { ApiError } from "@/lib/api-client";
import { identitiesApi, type IdentityListParams, type Person } from "@/lib/api/identities";
import { useAuthStore } from "@/stores/auth-store";

const KEYS = {
  list: ["identities"] as const,
  people: (full: boolean) => ["identities", "people", full] as const,
  detail: (id: string) => ["identities", id] as const,
};

/** Single broad page for non-paginated consumers (pickers, resolvers) that
 * need the whole roster in one request. Bounded by the server's max page so
 * directories beyond this still need a paginated/searched caller. */
const DEFAULT_LIST_PARAMS: IdentityListParams = { limit: 500, offset: 0 };

export function useIdentities(params: IdentityListParams = DEFAULT_LIST_PARAMS) {
  return useQuery({
    queryKey: [...KEYS.list, params],
    queryFn: () => identitiesApi.list(params),
    placeholderData: keepPreviousData,
    staleTime: 30_000,
  });
}

/** Everyone a picker can offer: an admin gets the full roster's emails, anyone
 * else the directory's names, as does an admin the hub no longer counts as one. */
export async function fetchPeople(full: boolean): Promise<Person[]> {
  if (full) {
    try {
      return (await identitiesApi.list(DEFAULT_LIST_PARAMS)).identities;
    } catch (e) {
      if (!(e instanceof ApiError && e.status === 403)) throw e;
    }
  }
  return (await identitiesApi.directory(DEFAULT_LIST_PARAMS)).people;
}

export function usePeople() {
  // A token-only sign-in has no identity and is the hub's own admin token.
  const full = useAuthStore((s) => !s.identity || s.identity.role === "system_admin");
  return useQuery({
    queryKey: KEYS.people(full),
    queryFn: () => fetchPeople(full),
    staleTime: 30_000,
  });
}

export function useIdentity(id: string) {
  return useQuery({
    queryKey: KEYS.detail(id),
    queryFn: () => identitiesApi.get(id),
    enabled: !!id,
  });
}

export function useCreateIdentity() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: identitiesApi.create,
    onSuccess: () => qc.invalidateQueries({ queryKey: KEYS.list }),
  });
}

export function useUpdateIdentity() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({
      id,
      ...data
    }: { id: string } & Parameters<typeof identitiesApi.update>[1]) =>
      identitiesApi.update(id, data),
    onSuccess: () => qc.invalidateQueries({ queryKey: KEYS.list }),
  });
}

export function useElevateIdentity() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({
      id,
      ...data
    }: { id: string } & Parameters<typeof identitiesApi.elevate>[1]) =>
      identitiesApi.elevate(id, data),
    onSuccess: () => qc.invalidateQueries({ queryKey: KEYS.list }),
  });
}

export function useSetPassword() {
  return useMutation({
    mutationFn: ({ id, password }: { id: string; password: string }) =>
      identitiesApi.setPassword(id, password),
  });
}
