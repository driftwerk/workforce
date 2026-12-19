import { beforeEach, describe, expect, it, vi } from "vitest";

const get = vi.fn(() => Promise.resolve({}));
const put = vi.fn(() => Promise.resolve(undefined));
vi.mock("../api-client", () => ({ gateway: { get, put } }));

const { sentinelAsksApi } = await import("./sentinel-asks");

describe("sentinelAsksApi", () => {
  beforeEach(() => {
    get.mockClear();
    put.mockClear();
  });

  it("reads an agent's switch with its id encoded", () => {
    sentinelAsksApi.get("data & ops");
    expect(get).toHaveBeenCalledWith("/api/agents/data%20%26%20ops/sentinel-asks");
  });

  it("flips it with what it asks about", () => {
    sentinelAsksApi.set("atlas", "risky");
    expect(put).toHaveBeenCalledWith("/api/agents/atlas/sentinel-asks", { asks: "risky" });
  });
});
