import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, act, waitFor } from "@testing-library/react";
import type { AudioSettings, TxAudioHealth, TxHealthStatus } from "../../types";
import { TID } from "../../testids";

const invokeMock = vi.fn<(cmd: string, args?: unknown) => Promise<unknown>>();
const listenHandlers = new Map<string, (event: { payload: unknown }) => void>();
const navigateMock = vi.fn();

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(args[0] as string, args[1]),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn((event: string, handler: (event: { payload: unknown }) => void) => {
    listenHandlers.set(event, handler);
    return Promise.resolve(() => {
      listenHandlers.delete(event);
    });
  }),
}));

vi.mock("react-router-dom", () => ({
  useNavigate: () => navigateMock,
}));

import TxAudioHealthBar from "../sidebar/channel/TxAudioHealthBar";

function makeHealth(overrides: Partial<TxAudioHealth> = {}): TxAudioHealth {
  return {
    status: "standby",
    voice_state: "active",
    backend: "rodio",
    input_device: "Built-in Mic",
    udp_active: true,
    noise_gate_enabled: true,
    vad_threshold: 0.01,
    raw_rms: 0.002,
    raw_peak: 0.004,
    processed_rms: 0.002,
    gate_open: false,
    server_muted: false,
    server_suppressed: false,
    frames_captured: 100,
    frames_silenced: 90,
    packets_encoded: 10,
    packets_dropped: 0,
    udp_audio_sent: 10,
    tcp_audio_sent: 0,
    udp_send_fallbacks: 0,
    server_resync_requests: 0,
    client_nonce_resyncs_sent: 0,
    server_udp_good: 10,
    server_udp_late: 0,
    server_udp_lost: 0,
    server_udp_resync: 0,
    client_udp_good: 42,
    udp_pongs_received: 2,
    last_frame_age_ms: 15,
    capture_restarts: 0,
    recovery_attempts: 0,
    capture_error: null,
    udp_fallback_active: false,
    udp_fallbacks: 0,
    udp_recoveries: 0,
    rx_decrypt_errors: 0,
    rx_resyncs_requested: 0,
    rx_resyncs_applied: 0,
    playback_restarts: 0,
    recent_events: [],
    ...overrides,
  };
}

function makeAudioSettings(overrides: Partial<AudioSettings> = {}): AudioSettings {
  return {
    selected_device: null,
    auto_gain: true,
    vad_threshold: 0.01,
    max_gain_db: 15,
    noise_gate_close_ratio: 0.8,
    hold_frames: 15,
    push_to_talk: false,
    push_to_talk_key: null,
    bitrate_bps: 72000,
    frame_size_ms: 20,
    noise_suppression: true,
    denoiser_algorithm: "rnnoise",
    denoiser_params: {},
    selected_output_device: null,
    input_volume: 1,
    output_volume: 1,
    auto_input_sensitivity: false,
    force_tcp_audio: false,
    echo_cancellation: false,
    ...overrides,
  };
}

describe("TxAudioHealthBar", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    listenHandlers.clear();
    navigateMock.mockReset();
  });

  it("loads initial health snapshot and updates live via tx-audio-health event", async () => {
    invokeMock.mockResolvedValueOnce(makeHealth({ status: "standby" }));

    render(<TxAudioHealthBar voiceState="active" />);

    const bar = await screen.findByTestId(TID.txHealthBar);
    expect(bar.getAttribute("data-status")).toBe("standby");
    expect(bar.textContent).toContain("Mic Ready");
    expect(bar.textContent).toContain("UDP");

    act(() => {
      listenHandlers.get("tx-audio-health")?.({
        payload: makeHealth({ status: "transmitting", gate_open: true, raw_rms: 0.08 }),
      });
    });

    expect(bar.getAttribute("data-status")).toBe("transmitting");
    expect(bar.textContent).toContain("Transmitting");
  });

  it("renders status labels for warning and error states", async () => {
    const cases: Array<[TxHealthStatus, string]> = [
      ["server_not_receiving", "Server Not Receiving"],
      ["capture_error", "Mic Error"],
      ["gated_out", "Blocked by Gate"],
      ["mic_silent", "No Mic Signal"],
      ["server_muted", "Server Muted"],
    ];

    invokeMock.mockResolvedValueOnce(makeHealth());
    render(<TxAudioHealthBar voiceState="active" />);
    const bar = await screen.findByTestId(TID.txHealthBar);

    for (const [status, expectedLabel] of cases) {
      act(() => {
        listenHandlers.get("tx-audio-health")?.({
          payload: makeHealth({ status }),
        });
      });
      expect(bar.getAttribute("data-status")).toBe(status);
      expect(bar.textContent).toContain(expectedLabel);
    }
  });

  it("opens 4-stage diagnostics popover with TX vs RX and recent events, closes on Escape", async () => {
    invokeMock.mockResolvedValueOnce(
      makeHealth({
        status: "server_not_receiving",
        udp_audio_sent: 120,
        server_udp_good: 0,
        client_udp_good: 88,
        capture_error: null,
        recent_events: [
          {
            timestamp_ms: 1_700_000_000_000,
            kind: "server_not_receiving",
            detail: "Sent UDP packets were not acknowledged by server",
          },
        ],
      }),
    );

    render(<TxAudioHealthBar voiceState="active" />);
    const bar = await screen.findByTestId(TID.txHealthBar);

    fireEvent.click(bar);

    const popover = screen.getByTestId(TID.txHealthPopover);
    expect(popover.textContent).toContain("1. Microphone");
    expect(popover.textContent).toContain("2. Filter & Gate");
    expect(popover.textContent).toContain("3. Transport & Queue");
    expect(popover.textContent).toContain("4. Server Receipt (TX vs RX)");
    expect(popover.textContent).toContain("88");
    expect(popover.textContent).toContain("Sent UDP packets were not acknowledged by server");

    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => {
      expect(screen.queryByTestId(TID.txHealthPopover)).toBeNull();
    });
  });

  it("invokes restart_outbound_audio, probe_tx_health, and toggles force_tcp_audio", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_tx_audio_health") return Promise.resolve(makeHealth({ udp_active: true }));
      if (cmd === "get_audio_settings") return Promise.resolve(makeAudioSettings({ force_tcp_audio: false }));
      return Promise.resolve(null);
    });

    render(<TxAudioHealthBar voiceState="active" />);
    const bar = await screen.findByTestId(TID.txHealthBar);
    fireEvent.click(bar);

    await act(async () => {
      fireEvent.click(screen.getByTestId(TID.txHealthRestartMic));
    });
    expect(invokeMock).toHaveBeenCalledWith("restart_outbound_audio", undefined);

    await act(async () => {
      fireEvent.click(screen.getByText("Ping Now"));
    });
    expect(invokeMock).toHaveBeenCalledWith("probe_tx_health", undefined);

    await act(async () => {
      fireEvent.click(screen.getByTestId(TID.txHealthToggleTcp));
    });
    expect(invokeMock).toHaveBeenCalledWith("get_audio_settings", undefined);
    expect(invokeMock).toHaveBeenCalledWith("set_audio_settings", {
      settings: expect.objectContaining({ force_tcp_audio: true }),
    });
  });

  it("labels the TCP pill as a fallback only while the automatic fallback is active", async () => {
    invokeMock.mockResolvedValueOnce(makeHealth({ udp_active: false, udp_fallback_active: true }));
    render(<TxAudioHealthBar voiceState="active" />);
    const bar = await screen.findByTestId(TID.txHealthBar);
    expect(bar.textContent).toContain("TCP (Fallback)");

    act(() => {
      listenHandlers.get("tx-audio-health")?.({
        payload: makeHealth({ udp_active: false, udp_fallback_active: false }),
      });
    });
    expect(bar.textContent).toContain("TCP");
    expect(bar.textContent).not.toContain("Fallback");
  });

  it("shows automatic fallback, receive and playback recovery counters", async () => {
    invokeMock.mockResolvedValueOnce(
      makeHealth({
        udp_fallbacks: 3,
        udp_recoveries: 2,
        rx_decrypt_errors: 17,
        rx_resyncs_requested: 5,
        rx_resyncs_applied: 4,
        playback_restarts: 6,
      }),
    );
    render(<TxAudioHealthBar voiceState="active" />);
    fireEvent.click(await screen.findByTestId(TID.txHealthBar));

    const valueOf = (label: string) => screen.getByText(label).nextElementSibling?.textContent;
    expect(valueOf("Auto TCP / Back to UDP")).toBe("3 / 2");
    expect(valueOf("RX Decrypt Errors")).toBe("17");
    expect(valueOf("RX Resync (Req / Applied)")).toBe("5 / 4");
    expect(valueOf("Playback Restarts")).toBe("6");
  });

  it.each([
    { name: "UDP", udp_active: true, udp_fallback_active: false, label: "Switch to TCP", force: true },
    { name: "automatic fallback", udp_active: false, udp_fallback_active: true, label: "Stay on TCP", force: true },
    { name: "forced TCP", udp_active: false, udp_fallback_active: false, label: "Switch to UDP", force: false },
  ])("does what the transport button says in $name mode", async ({ udp_active, udp_fallback_active, label, force }) => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_tx_audio_health") {
        return Promise.resolve(makeHealth({ udp_active, udp_fallback_active }));
      }
      // Same stored value in every mode: the button must set the state it names, not flip this one.
      if (cmd === "get_audio_settings") return Promise.resolve(makeAudioSettings({ force_tcp_audio: false }));
      return Promise.resolve(null);
    });
    render(<TxAudioHealthBar voiceState="active" />);
    fireEvent.click(await screen.findByTestId(TID.txHealthBar));

    const button = screen.getByTestId(TID.txHealthToggleTcp);
    expect(button.textContent).toContain(label);
    await act(async () => {
      fireEvent.click(button);
    });
    expect(invokeMock).toHaveBeenCalledWith("set_audio_settings", {
      settings: expect.objectContaining({ force_tcp_audio: force }),
    });
  });
});
