import {
  ButtonItem,
  DropdownItem,
  Field,
  PanelSection,
  PanelSectionRow,
  ToggleField,
  staticClasses,
} from "@decky/ui";
import { addEventListener, callable, definePlugin, removeEventListener, toaster } from "@decky/api";
import { useCallback, useEffect, useRef, useState } from "react";
import { FaCircle, FaHeadset, FaMicrophoneSlash, FaVolumeMute } from "react-icons/fa";

type Channel = { id: number; parent_id: number | null; name: string; position: number };
type User = {
  session: number;
  name: string;
  channel_id: number;
  self_mute: boolean;
  self_deaf: boolean;
  mute: boolean;
  deaf: boolean;
  talking: boolean;
};
type Snapshot = {
  status: "connected" | "connecting" | "disconnected";
  server: { host: string; port: number } | null;
  voice: "active" | "muted" | "inactive";
  own_session: number | null;
  current_channel: number | null;
  channels: Channel[];
  users: User[];
};
type Server = { id: string; label: string; host: string; port: number; username: string };
type Service = { active: string; autostart: boolean; bridge: boolean; appimage: string; error?: string | null };

const EVENT = "fancymumble_event";
const serviceStatus = callable<[], Service>("service_status");
const serviceSet = callable<[on: boolean], Service>("service_set");
const autostart = callable<[], Service>("autostart");
const getSnapshot = callable<[], Snapshot>("snapshot");
const listServers = callable<[], Server[]>("list_servers");
const connectServer = callable<[serverId: string], unknown>("connect");
const disconnect = callable<[], unknown>("disconnect");
const setMute = callable<[muted: boolean], unknown>("set_mute");
const setDeaf = callable<[deafened: boolean], unknown>("set_deaf");
const joinChannel = callable<[channelId: number], unknown>("join_channel");

const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** Channels in tree order with their depth; siblings by position, then name. */
function channelTree(channels: Channel[]): { channel: Channel; depth: number }[] {
  const ids = new Set(channels.map((c) => c.id));
  const byParent = new Map<number | null, Channel[]>();
  for (const c of channels) {
    const parent = c.parent_id !== null && c.parent_id !== c.id && ids.has(c.parent_id) ? c.parent_id : null;
    byParent.set(parent, [...(byParent.get(parent) ?? []), c]);
  }
  for (const list of byParent.values()) {
    list.sort((a, b) => a.position - b.position || a.name.localeCompare(b.name));
  }
  const out: { channel: Channel; depth: number }[] = [];
  const seen = new Set<number>();
  const walk = (parent: number | null, depth: number) => {
    for (const c of byParent.get(parent) ?? []) {
      if (seen.has(c.id)) continue;
      seen.add(c.id);
      out.push({ channel: c, depth });
      walk(c.id, depth + 1);
    }
  };
  walk(null, 0);
  return out;
}

function serviceLabel(s: Service | null): string {
  if (!s) return "Checking…";
  if (s.active === "active") return s.bridge ? "Running" : "Starting…";
  if (s.active === "activating") return "Starting…";
  if (s.active === "failed") return "Failed to start";
  return "Off";
}

function statusLabel(snap: Snapshot): string {
  if (snap.status === "connected") return snap.server ? `Connected to ${snap.server.host}` : "Connected";
  if (snap.status === "connecting") return "Connecting…";
  return "Not connected";
}

function talkingUpdate(data: unknown): [number, boolean] | null {
  if (Array.isArray(data) && typeof data[0] === "number") return [data[0], Boolean(data[1])];
  if (data && typeof data === "object" && "session" in data) {
    const d = data as { session: number; talking?: boolean };
    return [d.session, Boolean(d.talking)];
  }
  return null;
}

function UserRow({ user, depth }: { user: User; depth: number }) {
  return (
    <div style={{ paddingLeft: depth * 12, display: "flex", alignItems: "center", gap: 6, fontSize: 13 }}>
      <FaCircle size={8} color={user.talking ? "#4caf50" : "#555"} />
      <span>{user.name}</span>
      {(user.self_mute || user.mute) && <FaMicrophoneSlash size={12} />}
      {(user.self_deaf || user.deaf) && <FaVolumeMute size={12} />}
    </div>
  );
}

function Content() {
  const [service, setService] = useState<Service | null>(null);
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [servers, setServers] = useState<Server[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [showEmpty, setShowEmpty] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const debounce = useRef<number | undefined>(undefined);

  const refresh = useCallback(async () => {
    try {
      const s = await serviceStatus();
      setService(s);
      if (!s.bridge) {
        setSnap(null);
        return;
      }
      const [snapshot, list] = await Promise.all([getSnapshot(), listServers()]);
      setSnap(snapshot);
      setServers(list);
      setSelected((cur) => (cur && list.some((x) => x.id === cur) ? cur : list[0]?.id ?? null));
    } catch (e) {
      setError(errorText(e));
    }
  }, []);

  useEffect(() => {
    void refresh();
    const listener = addEventListener<[string, unknown]>(EVENT, (name, data) => {
      const talking = name === "user-talking" ? talkingUpdate(data) : null;
      if (talking) {
        const [session, on] = talking;
        setSnap((cur) => cur && { ...cur, users: cur.users.map((u) => (u.session === session ? { ...u, talking: on } : u)) });
        return;
      }
      window.clearTimeout(debounce.current);
      debounce.current = window.setTimeout(() => void refresh(), 250);
    });
    // Service start and stop have no event; poll while the panel is open.
    const poll = window.setInterval(() => void refresh(), 5000);
    return () => {
      removeEventListener(EVENT, listener);
      window.clearTimeout(debounce.current);
      window.clearInterval(poll);
    };
  }, [refresh]);

  const run = async (action: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await action();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
      void refresh();
    }
  };

  const toggleService = (on: boolean) =>
    run(async () => {
      const s = await serviceSet(on);
      if (s.error) throw new Error(s.error);
    });

  const connected = snap?.status === "connected";
  const own = snap?.users.find((u) => u.session === snap.own_session);
  const muted = own ? own.self_mute : snap?.voice !== "active";
  const deafened = own ? own.self_deaf : snap?.voice === "inactive";
  const usersIn = (channelId: number) => (snap?.users ?? []).filter((u) => u.channel_id === channelId);
  const tree = channelTree(snap?.channels ?? []).filter(
    ({ channel }) => showEmpty || channel.id === snap?.current_channel || usersIn(channel.id).length > 0,
  );

  return (
    <>
      <PanelSection>
        <PanelSectionRow>
          <ToggleField
            label="FancyMumble"
            description={serviceLabel(service)}
            checked={service?.active === "active" || service?.active === "activating"}
            disabled={busy || !service}
            onChange={(on) => void toggleService(on)}
          />
        </PanelSectionRow>
        {error && (
          <PanelSectionRow>
            <Field label="Error" description={error} />
          </PanelSectionRow>
        )}
      </PanelSection>

      {service?.bridge && snap && (
        <PanelSection title="Server">
          {servers.length === 0 ? (
            <PanelSectionRow>
              <Field label="No saved servers" description="Add one in FancyMumble on the desktop first." />
            </PanelSectionRow>
          ) : (
            <PanelSectionRow>
              <DropdownItem
                label="Server"
                rgOptions={servers.map((s) => ({ data: s.id, label: s.label || `${s.host}:${s.port}` }))}
                selectedOption={selected}
                disabled={busy || snap.status !== "disconnected"}
                onChange={(o) => setSelected(o.data)}
              />
            </PanelSectionRow>
          )}
          <PanelSectionRow>
            <Field label="Status" description={statusLabel(snap)} />
          </PanelSectionRow>
          <PanelSectionRow>
            {snap.status === "disconnected" ? (
              <ButtonItem layout="below" disabled={busy || !selected} onClick={() => selected && void run(() => connectServer(selected))}>
                Connect
              </ButtonItem>
            ) : (
              <ButtonItem layout="below" disabled={busy} onClick={() => void run(disconnect)}>
                Disconnect
              </ButtonItem>
            )}
          </PanelSectionRow>
        </PanelSection>
      )}

      {connected && snap && (
        <PanelSection title="Voice">
          <PanelSectionRow>
            <ToggleField label="Mute" checked={muted} disabled={busy} onChange={(v) => void run(() => setMute(v))} />
          </PanelSectionRow>
          <PanelSectionRow>
            <ToggleField label="Deafen" checked={deafened} disabled={busy} onChange={(v) => void run(() => setDeaf(v))} />
          </PanelSectionRow>
        </PanelSection>
      )}

      {connected && snap && (
        <PanelSection title="Channels">
          {tree.map(({ channel, depth }) => (
            <PanelSectionRow key={channel.id}>
              <ButtonItem
                layout="inline"
                label={<span style={{ paddingLeft: depth * 12 }}>{channel.name}</span>}
                disabled={busy || channel.id === snap.current_channel}
                onClick={() => void run(() => joinChannel(channel.id))}
              >
                {channel.id === snap.current_channel ? "Here" : "Join"}
              </ButtonItem>
              {usersIn(channel.id).map((u) => (
                <UserRow key={u.session} user={u} depth={depth + 1} />
              ))}
            </PanelSectionRow>
          ))}
          <PanelSectionRow>
            <ToggleField label="Show empty channels" checked={showEmpty} onChange={setShowEmpty} />
          </PanelSectionRow>
        </PanelSection>
      )}
    </>
  );
}

function reasonOf(data: unknown): string {
  if (data && typeof data === "object" && "reason" in data) return String((data as { reason: unknown }).reason);
  return "unknown reason";
}

export default definePlugin(() => {
  // Game Mode's UI just loaded: start the service unless the user switched it off.
  autostart()
    .then((s) => {
      if (s.error) toaster.toast({ title: "FancyMumble", body: s.error });
    })
    .catch(() => undefined);

  const listener = addEventListener<[string, unknown]>(EVENT, (name, data) => {
    if (name === "server-connected") toaster.toast({ title: "FancyMumble", body: "Connected" });
    else if (name === "server-disconnected") toaster.toast({ title: "FancyMumble", body: "Disconnected" });
    else if (name === "connection-rejected") {
      toaster.toast({ title: "FancyMumble", body: `Connection rejected: ${reasonOf(data)}` });
    }
  });

  return {
    name: "FancyMumble",
    titleView: <div className={staticClasses.Title}>FancyMumble</div>,
    content: <Content />,
    icon: <FaHeadset />,
    onDismount() {
      removeEventListener(EVENT, listener);
    },
  };
});
