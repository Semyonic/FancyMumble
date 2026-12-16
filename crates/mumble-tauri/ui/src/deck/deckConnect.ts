import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getSavedServers } from "../serverStorage";
import { useAppStore } from "../store";
import { connectSavedServerById } from "./connectSaved";

/** Emitted by the backend when the Steam Deck plugin asks to connect. */
export const DECK_CONNECT_EVENT = "deck-connect";

/** Run the normal connect flow for the saved server the plugin picked. */
export function registerDeckConnectListener(): Promise<UnlistenFn> {
  return listen<{ serverId: string }>(DECK_CONNECT_EVENT, async (event) => {
    const servers = await getSavedServers();
    const known = await connectSavedServerById(
      event.payload.serverId,
      servers,
      useAppStore.getState().connect,
    );
    if (!known) console.warn(`deck-connect: unknown server id ${event.payload.serverId}`);
  });
}

/** Emitted by the backend when the Steam Deck plugin asks to disconnect. */
export const DECK_DISCONNECT_EVENT = "deck-disconnect";

/** Run the normal disconnect flow, so auto-reconnect treats it as manual. */
export function registerDeckDisconnectListener(): Promise<UnlistenFn> {
  return listen(DECK_DISCONNECT_EVENT, () => {
    void useAppStore.getState().disconnect();
  });
}
