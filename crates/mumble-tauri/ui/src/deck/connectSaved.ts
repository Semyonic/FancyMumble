import { resolveServerPassword } from "../serverStorage";
import type { SavedServer } from "../types";

type ConnectFn = (
  host: string,
  port: number,
  username: string,
  certLabel?: string | null,
  password?: string | null,
) => Promise<void>;

/**
 * Connect to the saved server `serverId` with its stored password, the same
 * way the server list's Connect button does. Returns false for an unknown id.
 */
export async function connectSavedServerById(
  serverId: string,
  servers: SavedServer[],
  connect: ConnectFn,
  lookup?: (serverId: string) => Promise<string | null>,
): Promise<boolean> {
  const server = servers.find((s) => s.id === serverId);
  if (!server) return false;
  const password = await resolveServerPassword(server, servers, lookup);
  await connect(server.host, server.port, server.username, server.cert_label, password);
  return true;
}
