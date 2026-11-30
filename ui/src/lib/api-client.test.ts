import { beforeEach, describe, expect, it, vi } from "vitest";

const store = new Map<string, string>();
const reload = vi.fn();
vi.stubGlobal("sessionStorage", {
  getItem: (k: string) => store.get(k) ?? null,
  setItem: (k: string, v: string) => void store.set(k, v),
  removeItem: (k: string) => void store.delete(k),
});
vi.stubGlobal("window", { location: { reload, assign: vi.fn() } });
vi.stubGlobal("navigator", { onLine: true });
const fetchMock = vi.fn();
vi.stubGlobal("fetch", fetchMock);

const { gateway } = await import("./api-client");
const { useAuthStore, TOKEN_KEY } = await import("@/stores/auth-store");

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
const opaqueRedirect = { type: "opaqueredirect", status: 0, ok: false, headers: new Headers() };
const settled = (p: Promise<unknown>) =>
  Promise.race([p.then(() => "settled", () => "settled"), new Promise((r) => setTimeout(() => r("pending"), 20))]);

const logout = vi.fn();
const routes = (refresh: () => unknown) =>
  fetchMock.mockImplementation(async (url: string) =>
    url === "/api/auth/refresh" ? refresh() : json(401, { error: "expired" }),
  );

describe("send after a 401", () => {
  beforeEach(() => {
    store.clear();
    logout.mockReset();
    reload.mockClear();
    fetchMock.mockReset();
    useAuthStore.setState({ token: "old", isAuthenticated: true, logout });
  });

  it("reloads without logging out when Access redirects the refresh", async () => {
    routes(() => opaqueRedirect);
    const pending = gateway.get("/api/things");
    expect(await settled(pending)).toBe("pending");
    expect(reload).toHaveBeenCalledTimes(1);
    expect(logout).not.toHaveBeenCalled();
    expect(useAuthStore.getState().token).toBe("old");
  });

  it("reloads when Access answers the refresh with a non-JSON 403", async () => {
    routes(() => new Response("<html/>", { status: 403, headers: { "content-type": "text/html" } }));
    expect(await settled(gateway.get("/api/things"))).toBe("pending");
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("logs out when the hub itself refuses the refresh token", async () => {
    routes(() => json(401, { error: "invalid token" }));
    await expect(gateway.get("/api/things")).rejects.toMatchObject({ status: 401 });
    expect(logout).toHaveBeenCalledTimes(1);
    expect(reload).not.toHaveBeenCalled();
  });

  it.each([
    ["a 502", () => new Response("bad gateway", { status: 502 })],
    ["a JSON 503", () => json(503, { error: "restarting" })],
    ["a 429", () => json(429, { error: "slow" })],
  ])("keeps the session when the refresh gets %s", async (_, answer) => {
    routes(answer);
    await expect(gateway.get("/api/things")).rejects.toMatchObject({ status: 503 });
    expect(logout).not.toHaveBeenCalled();
    expect(reload).not.toHaveBeenCalled();
  });

  it("keeps the session and does not reload when the refresh cannot reach the hub", async () => {
    routes(() => {
      throw new TypeError("Failed to fetch");
    });
    await expect(gateway.get("/api/things")).rejects.toMatchObject({ status: 503 });
    expect(logout).not.toHaveBeenCalled();
    expect(reload).not.toHaveBeenCalled();
  });

  it("logs out instead of looping when it already reloaded recently", async () => {
    routes(() => opaqueRedirect);
    store.set("workforce-access-reload-at", String(Date.now()));
    await expect(gateway.get("/api/things")).rejects.toMatchObject({ status: 401 });
    expect(reload).not.toHaveBeenCalled();
    expect(logout).toHaveBeenCalledTimes(1);
  });

  it("retries the request with the new token when the refresh succeeds", async () => {
    let calls = 0;
    fetchMock.mockImplementation(async (url: string) => {
      if (url === "/api/auth/refresh") return json(200, { token: "new" });
      return calls++ === 0 ? json(401, {}) : json(200, { ok: 1 });
    });
    expect(await gateway.get("/api/things")).toEqual({ ok: 1 });
    expect(store.get(TOKEN_KEY)).toBe("new");
    expect(reload).not.toHaveBeenCalled();
  });
});
