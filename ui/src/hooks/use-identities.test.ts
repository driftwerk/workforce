import { beforeEach, describe, expect, it, vi } from "vitest";

const get = vi.fn();
class ApiError extends Error {
  constructor(public status: number) {
    super();
  }
}
vi.mock("@/lib/api-client", () => ({ gateway: { get }, ApiError }));

const { fetchPeople } = await import("./use-identities");

beforeEach(() => get.mockReset());

describe("fetchPeople", () => {
  it("reads the directory for anyone who isn't an admin, never the full roster", async () => {
    const people = [{ id: "a", display_name: "Alice" }];
    get.mockResolvedValue({ people, total: 1, limit: 500, offset: 0 });
    expect(await fetchPeople(false)).toEqual(people);
    expect(get.mock.calls).toEqual([["/api/identity/directory?limit=500&offset=0"]]);
  });

  it("reads the full roster, emails included, for an admin", async () => {
    const identities = [{ id: "a", display_name: "Alice", email: "alice@example.com" }];
    get.mockResolvedValue({ identities, total: 1, limit: 500, offset: 0 });
    expect(await fetchPeople(true)).toEqual(identities);
    expect(get.mock.calls).toEqual([["/api/identities?limit=500&offset=0"]]);
  });

  it("falls back to the directory when the hub no longer counts the caller as an admin", async () => {
    const people = [{ id: "a", display_name: "Alice" }];
    get
      .mockRejectedValueOnce(new ApiError(403))
      .mockResolvedValueOnce({ people, total: 1, limit: 500, offset: 0 });
    expect(await fetchPeople(true)).toEqual(people);
  });

  it("reports any other failure of the full roster", async () => {
    get.mockRejectedValueOnce(new ApiError(503));
    await expect(fetchPeople(true)).rejects.toThrow(ApiError);
    expect(get).toHaveBeenCalledTimes(1);
  });
});
