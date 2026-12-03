const RELOAD_AT_KEY = "workforce-access-reload-at";
const RELOAD_WINDOW_MS = 30_000;

export type AccessResult = { blocked: false; res: Response } | { blocked: true };

const isJson = (res: Response): boolean =>
  (res.headers.get("content-type") ?? "").includes("json");

const isProxyAnswer = (res: Response): boolean =>
  res.type === "opaqueredirect" ||
  res.status === 0 ||
  (!isJson(res) && (res.ok || res.status === 401 || res.status === 403));

/**
 * Fetches an auth endpoint that sits behind the reverse-proxy sign-in. A
 * reply the hub did not write (an opaque redirect, status 0 or a non-JSON
 * body) means the proxy session expired. A rejected fetch is a network
 * failure, not an expiry, so it propagates to the caller.
 */
export async function fetchPastAccess(
  input: string,
  init: RequestInit,
): Promise<AccessResult> {
  const res = await fetch(input, { ...init, redirect: "manual" });
  return isProxyAnswer(res) ? { blocked: true } : { blocked: false, res };
}

const recentlyReloaded = (now: number): boolean => {
  try {
    const at = Number(sessionStorage.getItem(RELOAD_AT_KEY));
    return Number.isFinite(at) && at > 0 && now - at < RELOAD_WINDOW_MS;
  } catch {
    return false;
  }
};

/**
 * Reloads the page so the proxy can sign the person in again. Returns false,
 * without reloading, when it already reloaded within the window, so
 * a persistent failure cannot loop.
 */
export function reloadForAccess(now: number = Date.now()): boolean {
  if (recentlyReloaded(now)) return false;
  try {
    sessionStorage.setItem(RELOAD_AT_KEY, String(now));
  } catch {
    return false;
  }
  window.location.reload();
  return true;
}

export const pendingForever = (): Promise<never> => new Promise<never>(() => {});
