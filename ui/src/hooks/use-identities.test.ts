import { beforeEach, describe, expect, it, vi } from "vitest";

const get = vi.fn();
vi.mock("@/lib/api-client", () => ({ gateway: { get } }));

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
});
