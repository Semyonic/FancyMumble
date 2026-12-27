import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { TauriEvent } from "../../constants/tauriEvents";
import type { AudioSettings } from "../../types";
import { saveAudioSettings } from "../../preferencesStorage";

const DEFAULT_AUDIO: AudioSettings = {
  selected_device: null,
  auto_gain: true,
  vad_threshold: 0.3,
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
};

/** Sliders and typed values settle before they restart the audio. */
const APPLY_DELAY_MS = 400;

/** The audio settings in use; changes are applied and saved by themselves. */
export function useAudioSettings() {
  const [settings, setSettings] = useState<AudioSettings>(DEFAULT_AUDIO);
  const [error, setError] = useState<{ of: "input" | "output"; text: string } | null>(null);
  /** What the backend uses; null until loaded. */
  const applied = useRef<AudioSettings | null>(null);
  const pendingApply = useRef<(() => void) | null>(null);

  useEffect(() => {
    // The backend loads the saved settings at startup.  Laying the saved ones
    // over it here would undo what was toggled since, like TCP or push to talk.
    invoke<AudioSettings>("get_audio_settings")
      .then((current) => {
        applied.current = current;
        setSettings(current);
      })
      .catch((e) => setError({ of: "input", text: String(e) }));
  }, []);

  useEffect(() => {
    const previous = applied.current;
    if (!previous || previous === settings) return;

    const outputChanged = previous.selected_output_device !== settings.selected_output_device;
    const inputChanged = previous.selected_device !== settings.selected_device;
    const apply = () => {
      pendingApply.current = null;
      applied.current = settings;
      invoke("set_audio_settings", { settings }).then(
        // Only another device of the same kind makes up for a broken one.
        () => setError((shown) => {
          const replaced = shown?.of === "output" ? outputChanged : inputChanged;
          return replaced ? null : shown;
        }),
        (e) => setError({ of: outputChanged ? "output" : "input", text: String(e) }),
      );
      saveAudioSettings(settings).catch((e) =>
        console.error("Save audio settings error:", e),
      );
    };
    pendingApply.current = apply;

    const timer = setTimeout(apply, outputChanged || inputChanged ? 0 : APPLY_DELAY_MS);
    return () => clearTimeout(timer);
  }, [settings]);

  // The backend keeps trying a device that did not open.
  useEffect(() => {
    const unlisten = listen(TauriEvent.AudioOutputOpened, () =>
      setError((shown) => (shown?.of === "output" ? null : shown)),
    );
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, []);

  // Closing the page must not drop a change that is still waiting.
  useEffect(() => () => pendingApply.current?.(), []);

  const patch = useCallback((change: Partial<AudioSettings>) => {
    setSettings((prev) => ({ ...prev, ...change }));
  }, []);

  return { settings, patch, error: error?.text ?? null };
}
