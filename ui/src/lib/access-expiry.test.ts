import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const store = new Map<string, string>();
const reload = vi.fn();
vi.stubGlobal("sessionStorage", {
  getItem: (k: string) => store.get(k) ?? null,
  setItem: (k: string, v: string) => void store.set(k, v),
  removeItem: (k: string) => void store.delete(k),
});
vi.stubGlobal("window", { location: { reload } });

const { fetchPastAccess, reloadForAccess } = await import("./access-expiry");

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
const opaqueRedirect = { type: "opaqueredirect", status: 0, ok: false, headers: new Headers() };

describe("fetchPastAccess", () => {
  const fetchMock = vi.fn();
  beforeEach(() => vi.stubGlobal("fetch", fetchMock));
  afterEach(() => fetchMock.mockReset());

  it("asks fetch not to follow redirects", async () => {
    fetchMock.mockResolvedValue(json(200, {}));
    await fetchPastAccess("/api/auth/refresh", { method: "POST" });
    expect(fetchMock).toHaveBeenCalledWith("/api/auth/refresh", {
      method: "POST",
      redirect: "manual",
    });
  });

  it.each([
    ["an opaque redirect", opaqueRedirect],
    ["a non-JSON 403", new Response("<html>denied</html>", { status: 403, headers: { "content-type": "text/html" } })],
    ["a non-JSON 401", new Response("", { status: 401 })],
    ["a non-JSON 200 sign-in page", new Response("<html/>", { status: 200, headers: { "content-type": "text/html" } })],
  ])("flags %s as blocked", async (_, res) => {
    fetchMock.mockResolvedValue(res);
    expect(await fetchPastAccess("/x", {})).toEqual({ blocked: true });
  });

  it.each([
    ["a JSON 401", json(401, { error: "bad token" })],
    ["a JSON 429", json(429, { error: "slow down" })],
    ["a JSON 200", json(200, { token: "t" })],
    ["a non-JSON 502", new Response("bad gateway", { status: 502 })],
  ])("passes %s through", async (_, res) => {
    fetchMock.mockResolvedValue(res);
    expect(await fetchPastAccess("/x", {})).toEqual({ blocked: false, res });
  });

  it("flags a rejected fetch as blocked while online", async () => {
    vi.stubGlobal("navigator", { onLine: true });
    fetchMock.mockRejectedValue(new TypeError("Failed to fetch"));
    expect(await fetchPastAccess("/x", {})).toEqual({ blocked: true });
  });

  it("rethrows a rejected fetch while offline", async () => {
    vi.stubGlobal("navigator", { onLine: false });
    fetchMock.mockRejectedValue(new TypeError("offline"));
    await expect(fetchPastAccess("/x", {})).rejects.toThrow("offline");
  });
});

describe("reloadForAccess", () => {
  beforeEach(() => {
    store.clear();
    reload.mockClear();
  });

  it("reloads once and records the time", () => {
    expect(reloadForAccess(1_000)).toBe(true);
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("refuses a second reload inside the window", () => {
    reloadForAccess(1_000);
    expect(reloadForAccess(5_000)).toBe(false);
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("reloads again once the window has passed", () => {
    reloadForAccess(1_000);
    expect(reloadForAccess(40_000)).toBe(true);
    expect(reload).toHaveBeenCalledTimes(2);
  });

  it("does not reload when session storage is unavailable", () => {
    vi.stubGlobal("sessionStorage", {
      getItem: () => { throw new Error("blocked"); },
      setItem: () => { throw new Error("blocked"); },
    });
    expect(reloadForAccess(1_000)).toBe(false);
    expect(reload).not.toHaveBeenCalled();
  });
});
