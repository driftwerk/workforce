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

const { useAuthStore, TOKEN_KEY } = await import("./auth-store");

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
const opaqueRedirect = { type: "opaqueredirect", status: 0, ok: false, headers: new Headers() };
const settled = (p: Promise<unknown>) =>
  Promise.race([p.then(() => "settled", () => "settled"), new Promise((r) => setTimeout(() => r("pending"), 20))]);

beforeEach(() => {
  store.clear();
  reload.mockClear();
  fetchMock.mockReset();
  useAuthStore.setState({ token: "tok", identity: null, isAuthenticated: true });
});

describe("login", () => {
  it("reloads instead of reporting an error when Access redirects", async () => {
    fetchMock.mockResolvedValue(opaqueRedirect);
    expect(await settled(useAuthStore.getState().login("a@b.c", "pw"))).toBe("pending");
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("reports a generic failure when a reload already happened recently", async () => {
    fetchMock.mockResolvedValue(opaqueRedirect);
    store.set("workforce-access-reload-at", String(Date.now()));
    expect(await useAuthStore.getState().login("a@b.c", "pw")).toEqual({ ok: false, status: 0 });
    expect(reload).not.toHaveBeenCalled();
  });

  it("surfaces the hub's rejection of a credential", async () => {
    fetchMock.mockResolvedValue(json(401, { error: "bad credentials" }));
    expect(await useAuthStore.getState().login("a@b.c", "pw")).toEqual({
      ok: false,
      status: 401,
      message: "bad credentials",
    });
    expect(reload).not.toHaveBeenCalled();
  });

  it("stores the token on success", async () => {
    fetchMock.mockResolvedValue(json(200, { token: "t", identity_id: "i", display_name: "D", role: "member" }));
    expect(await useAuthStore.getState().login("a@b.c", "pw")).toEqual({ ok: true });
    expect(store.get(TOKEN_KEY)).toBe("t");
  });
});

describe("refresh on load", () => {
  it("reloads when Access redirects", async () => {
    fetchMock.mockResolvedValue(opaqueRedirect);
    await useAuthStore.getState().refresh();
    expect(reload).toHaveBeenCalledTimes(1);
    expect(useAuthStore.getState().isAuthenticated).toBe(true);
  });

  it("stays quiet when the hub refuses", async () => {
    fetchMock.mockResolvedValue(json(401, { error: "x" }));
    await useAuthStore.getState().refresh();
    expect(reload).not.toHaveBeenCalled();
  });

  it("swaps in the new token", async () => {
    fetchMock.mockResolvedValue(json(200, { token: "fresh" }));
    await useAuthStore.getState().refresh();
    expect(useAuthStore.getState().token).toBe("fresh");
  });
});
