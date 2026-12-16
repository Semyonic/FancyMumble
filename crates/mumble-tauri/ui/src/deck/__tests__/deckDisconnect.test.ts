import { beforeEach, describe, expect, it, vi } from "vitest";

const h = vi.hoisted(() => ({
  handlers: new Map<string, (event: { payload: unknown }) => void>(),
  disconnect: vi.fn(async () => {}),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async (name: string, handler: (event: { payload: unknown }) => void) => {
    h.handlers.set(name, handler);
    return () => h.handlers.delete(name);
  },
}));

vi.mock("../../store", () => ({
  useAppStore: { getState: () => ({ disconnect: h.disconnect }) },
}));

import { DECK_DISCONNECT_EVENT, registerDeckDisconnectListener } from "../deckConnect";

describe("registerDeckDisconnectListener", () => {
  beforeEach(() => {
    h.handlers.clear();
    h.disconnect.mockClear();
  });

  it("listens for the backend's deck-disconnect event", async () => {
    await registerDeckDisconnectListener();
    expect(DECK_DISCONNECT_EVENT).toBe("deck-disconnect");
    expect(h.handlers.has("deck-disconnect")).toBe(true);
  });

  it("runs the store's disconnect, so auto-reconnect treats it as manual", async () => {
    await registerDeckDisconnectListener();
    h.handlers.get("deck-disconnect")?.({ payload: null });
    expect(h.disconnect).toHaveBeenCalledTimes(1);
  });
});
