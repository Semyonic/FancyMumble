import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import type { AudioDevice, AudioDevices } from "../../types";
import styles from "./SettingsPage.module.css";

const DEVICE_POLL_MS = 2000;

/** Connected devices, kept current while mounted; null until first loaded. */
export function useAudioDevices(): AudioDevices | null {
  const [devices, setDevices] = useState<AudioDevices | null>(null);

  useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;

    const load = async (refresh: boolean) => {
      try {
        const next = await invoke<AudioDevices | undefined>("get_audio_devices", { refresh });
        if (active && next) {
          setDevices((prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next));
        }
      } catch (e) {
        console.error("List audio devices error:", e);
      }
      if (active) timer = setTimeout(() => void load(false), DEVICE_POLL_MS);
    };
    void load(true);

    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, []);

  return devices;
}

export function DeviceSelect({
  label,
  devices,
  selected,
  onSelect,
}: Readonly<{
  label: string;
  /** undefined while the list is loading. */
  devices: AudioDevice[] | undefined;
  selected: string | null;
  onSelect: (name: string | null) => void;
}>) {
  const { t } = useTranslation("settings");
  const current =
    devices?.find((d) => d.name === selected) ??
    devices?.find((d) => d.short_name === selected);

  return (
    <select
      className={styles.select}
      aria-label={label}
      value={current?.name ?? selected ?? ""}
      onChange={(e) => onSelect(e.target.value || null)}
    >
      <option value="">{t("audio.systemDefault")}</option>
      {selected && !current && (
        <option value={selected}>
          {devices ? t("audio.deviceMissing", { name: selected }) : selected}
        </option>
      )}
      {devices?.map((d) => (
        <option key={d.name} value={d.name}>
          {d.name}
          {d.is_default ? ` ${t("audio.deviceDefault")}` : ""}
        </option>
      ))}
    </select>
  );
}
