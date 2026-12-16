import { describe, expect, it, vi } from "vitest";
import { resolveServerPassword } from "../../serverStorage";
import { connectSavedServerById } from "../connectSaved";
import type { SavedServer } from "../../types";

const server = (id: string, over: Partial<SavedServer> = {}): SavedServer => ({
  id,
  label: id,
  host: "h",
  port: 64738,
  username: "u",
  cert_label: null,
  ...over,
});

describe("resolveServerPassword", () => {
  it("prefers the server's own password", async () => {
    const lookup = vi.fn(async (id: string) => (id === "a" ? "own" : "sib"));
    expect(await resolveServerPassword(server("a"), [server("a"), server("b")], lookup)).toBe("own");
  });

  it("falls back to a sibling with the same host, port and username", async () => {
    const lookup = vi.fn(async (id: string) => (id === "b" ? "sib" : null));
    expect(await resolveServerPassword(server("a"), [server("a"), server("b")], lookup)).toBe("sib");
  });

  it("ignores siblings that differ", async () => {
    const lookup = vi.fn(async (id: string) => (id === "b" ? "sib" : null));
    const servers = [server("a"), server("b", { port: 1 })];
    expect(await resolveServerPassword(server("a"), servers, lookup)).toBeNull();
  });
});

describe("connectSavedServerById", () => {
  it("connects with the saved fields and the resolved password", async () => {
    const connect = vi.fn(async () => {});
    const ok = await connectSavedServerById("a", [server("a", { cert_label: "id1" })], connect, async () => "pw");
    expect(ok).toBe(true);
    expect(connect).toHaveBeenCalledWith("h", 64738, "u", "id1", "pw");
  });

  it("returns false and does not connect for an unknown id", async () => {
    const connect = vi.fn(async () => {});
    expect(await connectSavedServerById("zz", [server("a")], connect, async () => null)).toBe(false);
    expect(connect).not.toHaveBeenCalled();
  });
});
