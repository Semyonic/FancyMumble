/** Choosing audio devices in the settings while they come and go. */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, renderHook, screen } from "@testing-library/react";
import type { AudioDevice, AudioDevices, AudioSettings } from "../../types";

const invokeMock = vi.fn<(cmd: string, args?: unknown) => Promise<unknown>>();
const saveMock = vi.fn<(settings: unknown) => Promise<void>>();

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
}));
let outputOpened: () => void;
vi.mock("@tauri-apps/api/event", () => ({
  listen: (_event: string, handler: () => void) => {
    outputOpened = handler;
    return Promise.resolve(() => {});
  },
}));
vi.mock("../../preferencesStorage", () => ({
  saveAudioSettings: (settings: unknown) => saveMock(settings),
}));

import { DeviceSelect, useAudioDevices } from "../../pages/settings/DeviceSelect";
import { useAudioSettings } from "../../pages/settings/useAudioSettings";

const device = (name: string, short_name = name, is_default = false): AudioDevice => ({
  name,
  short_name,
  is_default,
});
const backend = { force_tcp_audio: true, selected_output_device: null } as AudioSettings;

let connected: AudioDevices;
let applyResult: () => Promise<unknown>;

beforeEach(() => {
  vi.useFakeTimers();
  vi.clearAllMocks();
  connected = { inputs: [], outputs: [device("Speakers", "Speakers", true)] };
  applyResult = () => Promise.resolve();
  saveMock.mockResolvedValue();
  invokeMock.mockImplementation((cmd) => {
    if (cmd === "get_audio_devices") return Promise.resolve(structuredClone(connected));
    if (cmd === "get_audio_settings") return Promise.resolve(backend);
    return applyResult();
  });
});
afterEach(() => vi.useRealTimers());

const pass = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));
const applied = () =>
  invokeMock.mock.calls
    .filter(([cmd]) => cmd === "set_audio_settings")
    .map(([, args]) => (args as { settings: AudioSettings }).settings);

function Picker({ selected, onSelect = vi.fn() }: { selected: string | null; onSelect?: (n: string | null) => void }) {
  const devices = useAudioDevices();
  return <DeviceSelect label="Output" devices={devices?.outputs} selected={selected} onSelect={onSelect} />;
}
const picker = () => screen.getByLabelText<HTMLSelectElement>("Output");
const options = () => [...picker().options].map((o) => o.text);
const shown = () => picker().selectedOptions[0].text;

describe("device list", () => {
  it("shows a device that is plugged in while the settings are open", async () => {
    render(<Picker selected={null} />);
    await pass(0);
    expect(options()).toEqual(["System default", "Speakers (default)"]);
    connected.outputs.push(device("Headset"));
    await pass(2000);
    expect(options()).toEqual(["System default", "Speakers (default)", "Headset"]);
  });

  it("says when the selected device is not connected, and until when", async () => {
    render(<Picker selected="Headset" />);
    expect(shown()).toBe("Headset");
    await pass(0);
    expect(shown()).toBe("Headset (not connected, using system default)");
    connected.outputs.push(device("Headset"));
    await pass(2000);
    expect(shown()).toBe("Headset");
    expect(options()).toHaveLength(3);
  });

  it("recognises a name saved by an earlier version", async () => {
    connected.outputs = [device("Speakers (USB Audio)", "Speakers")];
    render(<Picker selected="Speakers" />);
    await pass(0);
    expect(shown()).toBe("Speakers (USB Audio)");
  });

  it("reports the system default as null", async () => {
    const onSelect = vi.fn();
    render(<Picker selected="Speakers" onSelect={onSelect} />);
    await pass(0);
    fireEvent.change(picker(), { target: { value: "" } });
    expect(onSelect).toHaveBeenCalledWith(null);
  });

  it("stops asking when the settings are closed", async () => {
    const { unmount } = render(<Picker selected={null} />);
    await pass(0);
    unmount();
    const before = invokeMock.mock.calls.length;
    await pass(10_000);
    expect(invokeMock.mock.calls).toHaveLength(before);
  });
});

describe("audio settings", () => {
  async function open() {
    const hook = renderHook(() => useAudioSettings());
    await pass(0);
    return hook;
  }

  it("opening the settings shows what is in use and changes nothing", async () => {
    const { result } = await open();
    await pass(5000);
    expect(result.current.settings).toBe(backend);
    expect(applied()).toEqual([]);
  });

  it("switches the device at once but waits for sliders to settle", async () => {
    const { result } = await open();
    act(() => result.current.patch({ selected_output_device: "Headset" }));
    await pass(0);
    expect(applied()).toEqual([{ ...backend, selected_output_device: "Headset" }]);

    act(() => result.current.patch({ output_volume: 0.4 }));
    await pass(200);
    act(() => result.current.patch({ output_volume: 0.5 }));
    await pass(399);
    expect(applied()).toHaveLength(1);
    await pass(1);
    expect(applied()).toHaveLength(2);
    expect(applied()[1].output_volume).toBe(0.5);
  });

  it("applies and saves a waiting change when the settings are closed", async () => {
    const { result, unmount } = await open();
    act(() => result.current.patch({ output_volume: 0.4 }));
    unmount();
    expect(applied()).toEqual([{ ...backend, output_volume: 0.4 }]);
    expect(saveMock).toHaveBeenCalledTimes(1);
    await pass(5000);
    expect(applied()).toHaveLength(1);
  });

  it("tells why a device could not be used, until one works", async () => {
    const { result } = await open();
    const choose = async (selected_output_device: string | null) => {
      act(() => result.current.patch({ selected_output_device }));
      await pass(0);
    };
    applyResult = () => Promise.reject(new Error("device busy"));
    await choose("Broken");
    expect(result.current.error).toContain("device busy");

    applyResult = () => Promise.resolve();
    act(() => result.current.patch({ output_volume: 0.4 }));
    await pass(400);
    expect(result.current.error).toContain("device busy");
    act(() => result.current.patch({ selected_device: "Other Mic" }));
    await pass(0);
    expect(result.current.error).toContain("device busy");
    await choose(null);
    expect(result.current.error).toBeNull();

    applyResult = () => Promise.reject(new Error("device busy"));
    await choose("Broken");
    act(() => outputOpened());
    expect(result.current.error).toBeNull();
  });
});
