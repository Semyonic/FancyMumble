import { beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke, convertFileSrc: (p: string) => p }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}), emit: vi.fn() }));

import { useAppStore } from "../../store";
import type { FileServerConfig } from "../../types";
import { decodeFileAttachmentPayload, encodeFileAttachmentMarker, FANCY_FILE_MARKER_RE } from "../chat/file/FileAttachmentCard";

const ADVERTISED = "http://100.64.0.9:64739";
const FILE = "/files/abc?ex=1&is=2&hm=3";

/** A client that reaches the server at `host`. */
const connectedTo = (host: string) =>
  useAppStore.setState({
    pendingConnect: { host, port: 64738, username: "me", certLabel: null },
    fileServerConfig: { baseUrl: ADVERTISED, internalBaseUrl: ADVERTISED, sessionId: 1, uploadToken: "t", sessionJwt: "secret" } as FileServerConfig,
  });

const received = (url: string) => {
  const marker = encodeFileAttachmentMarker({ url, filename: "a.txt", mode: "session" });
  return decodeFileAttachmentPayload(FANCY_FILE_MARKER_RE.exec(marker)![1])!.url;
};
const asked = () => invoke.mock.calls.map(([, { request }]) => request.url);

describe("a file shared on the server", () => {
  beforeEach(() => {
    invoke.mockReset();
    connectedTo("nas.example.ts.net");
  });

  it("is linked with the address of the server, not the uploader's", async () => {
    connectedTo("192.168.1.5");
    invoke.mockResolvedValue({ download_url: ADVERTISED + FILE });
    const { download_url } = await useAppStore.getState().uploadFile({ filePath: "/a", channelId: 0, mode: "session" });
    expect(download_url).toBe(ADVERTISED + FILE);
  });

  it("is fetched from where the receiver is connected, whoever shared it", () => {
    for (const sender of [ADVERTISED, "http://192.168.1.5:64739", "http://nas:64739"]) {
      expect(received(sender + FILE)).toBe("http://nas.example.ts.net:64739" + FILE);
    }
  });

  it("never sends the session token to an address from a message", async () => {
    invoke.mockRejectedValue("auth request failed: no route");
    const evil = "https://user:pw@evil.example/files/abc?ex=1&is=2&hm=3";
    await expect(useAppStore.getState().downloadFile({ url: evil, destPath: "/a" })).rejects.toMatch("no route");
    expect(asked()).toEqual(["http://nas.example.ts.net:64739" + FILE, ADVERTISED + FILE]);
  });

  it("is fetched from the advertised address if the first one does not answer", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    invoke.mockRejectedValueOnce("auth request failed: error sending request").mockResolvedValueOnce(7);
    await expect(useAppStore.getState().downloadFile({ url: ADVERTISED + FILE, destPath: "/a" })).resolves.toBe(7);
    expect(asked()).toHaveLength(2);
  });

  it("is not asked for again when the server says no", async () => {
    invoke.mockRejectedValue("pre-auth failed: 403 Forbidden - no access to source channel");
    await expect(useAppStore.getState().downloadFile({ url: ADVERTISED + FILE, destPath: "/a" })).rejects.toMatch("403");
    expect(asked()).toHaveLength(1);
  });
});
