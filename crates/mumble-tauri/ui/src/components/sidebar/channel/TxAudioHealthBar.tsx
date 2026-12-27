import { useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useNavigate } from "react-router-dom";
import { useTranslation } from "react-i18next";
import { ActivityIcon, ChevronDownIcon, CloseIcon, RefreshCwIcon, SettingsIcon } from "../../../icons";
import { TauriEvent } from "../../../constants/tauriEvents";
import { linearToVuPercent } from "../../../pages/settings/VuMeter";
import { TID } from "../../../testids";
import type { AudioSettings, TxAudioHealth, TxHealthStatus, VoiceState } from "../../../types";
import styles from "./TxAudioHealthBar.module.css";

type Severity = "ok" | "muted" | "warn" | "error";

function statusSeverity(status: TxHealthStatus): Severity {
  switch (status) {
    case "transmitting":
    case "standby":
      return "ok";
    case "muted":
      return "muted";
    case "mic_silent":
    case "gated_out":
      return "warn";
    case "server_muted":
    case "capture_error":
    case "capture_stalled":
    case "queue_dropped":
    case "server_not_receiving":
      return "error";
  }
}

function dotClass(status: TxHealthStatus): string {
  if (status === "transmitting") return styles.dotTransmitting;
  if (status === "standby") return styles.dotStandby;
  if (status === "muted") return styles.dotMuted;
  if (status === "mic_silent" || status === "gated_out") return styles.dotWarn;
  return styles.dotError;
}

function formatDb(rms: number): string {
  if (rms <= 0) return "-∞ dB";
  const db = 20 * Math.log10(rms);
  return `${Math.max(-60, db).toFixed(1)} dB`;
}

function formatEventTime(tsMs: number): string {
  const d = new Date(tsMs);
  const pad = (n: number) => n.toString().padStart(2, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

type TransportMode = "udp" | "fallback" | "tcp";

function transportMode(health: TxAudioHealth): TransportMode {
  if (health.udp_active) return "udp";
  return health.udp_fallback_active ? "fallback" : "tcp";
}

const TRANSPORT_LABELS = {
  udp: { pill: "txHealth.transportUdp", full: "txHealth.transportUdpFull", action: "txHealth.switchToTcp" },
  fallback: { pill: "txHealth.transportTcpFallback", full: "txHealth.transportTcpFallbackFull", action: "txHealth.stayOnTcp" },
  tcp: { pill: "txHealth.transportTcp", full: "txHealth.transportTcpFull", action: "txHealth.switchToUdp" },
} as const;

interface TxAudioHealthBarProps {
  readonly voiceState: VoiceState;
}

export default function TxAudioHealthBar({ voiceState }: Readonly<TxAudioHealthBarProps>) {
  const { t } = useTranslation("sidebar");
  const navigate = useNavigate();
  const [health, setHealth] = useState<TxAudioHealth | null>(null);
  const [open, setOpen] = useState(false);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [popoverPos, setPopoverPos] = useState<{ bottom: number; left: number }>({
    bottom: 64,
    left: 12,
  });
  const barRef = useRef<HTMLButtonElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    let active = true;
    invoke<TxAudioHealth>("get_tx_audio_health")
      .then((snap) => {
        if (active) setHealth(snap);
      })
      .catch(() => {});

    const unlistenPromise = listen<TxAudioHealth>(TauriEvent.TxAudioHealth, (event) => {
      if (active) setHealth(event.payload);
    });

    return () => {
      active = false;
      unlistenPromise.then((unlisten) => unlisten());
    };
  }, [voiceState]);

  const updatePopoverPos = useCallback(() => {
    if (!barRef.current) return;
    const rect = barRef.current.getBoundingClientRect();
    const left = Math.max(8, Math.min(rect.left, window.innerWidth - 348));
    const bottom = Math.max(12, window.innerHeight - rect.top + 8);
    setPopoverPos({ bottom, left });
  }, []);

  const toggleOpen = useCallback(() => {
    setOpen((prev) => {
      const next = !prev;
      if (next) updatePopoverPos();
      return next;
    });
  }, [updatePopoverPos]);

  useEffect(() => {
    if (!open) return;
    const onMouseDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (
        popoverRef.current?.contains(target) ||
        barRef.current?.contains(target)
      ) {
        return;
      }
      setOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    document.addEventListener("mousedown", onMouseDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onMouseDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [open]);

  const handleRestartMic = useCallback(async () => {
    setBusyAction("restart");
    try {
      await invoke("restart_outbound_audio");
    } catch {
      // Backend emits updated status/error if restart fails.
    } finally {
      setBusyAction(null);
    }
  }, []);

  const handleSetForceTcp = useCallback(async (force: boolean) => {
    setBusyAction("tcp");
    try {
      const current = await invoke<AudioSettings>("get_audio_settings");
      await invoke("set_audio_settings", {
        settings: { ...current, force_tcp_audio: force },
      });
    } catch {
      // Ignore transient errors.
    } finally {
      setBusyAction(null);
    }
  }, []);

  const handlePingNow = useCallback(async () => {
    setBusyAction("ping");
    try {
      await invoke("probe_tx_health");
    } catch {
      // Ignore if disconnected.
    } finally {
      setBusyAction(null);
    }
  }, []);

  if (!health) return null;

  const severity = statusSeverity(health.status);
  const transport = transportMode(health);
  const transportLabels = TRANSPORT_LABELS[transport];
  const statusLabel = t(`txHealth.status.${health.status}`);
  const diagnosisText = t(`txHealth.diagnosis.${health.status}`);
  const rawPct = linearToVuPercent(health.raw_rms);
  const thresholdPct = linearToVuPercent(health.vad_threshold);

  const barSeverityClass =
    severity === "error"
      ? styles.barError
      : severity === "warn"
        ? styles.barWarn
        : "";
  const meterFillClass = health.gate_open
    ? styles.meterFillOpen
    : rawPct > thresholdPct && health.noise_gate_enabled
      ? styles.meterFillBlocked
      : "";
  const diagnosisSeverityClass =
    severity === "error"
      ? styles.diagnosisError
      : severity === "warn"
        ? styles.diagnosisWarn
        : "";

  const gateText = !health.noise_gate_enabled
    ? t("txHealth.gateBypassed")
    : health.gate_open
      ? t("txHealth.gateOpen")
      : t("txHealth.gateClosed");

  return (
    <>
      <button
        ref={barRef}
        type="button"
        className={`${styles.bar} ${barSeverityClass}`}
        data-testid={TID.txHealthBar}
        data-status={health.status}
        onClick={toggleOpen}
        aria-expanded={open}
        aria-label={t("txHealth.openDetailsAria", { status: statusLabel })}
        title={diagnosisText}
      >
        <span className={`${styles.dot} ${dotClass(health.status)}`} />
        <span className={styles.statusText}>{statusLabel}</span>
        <div className={styles.meterTrack} aria-hidden="true">
          <div
            className={`${styles.meterFill} ${meterFillClass}`}
            style={{ width: `${rawPct}%` }}
          />
          {health.noise_gate_enabled && (
            <div
              className={styles.meterThreshold}
              style={{ left: `${thresholdPct}%` }}
            />
          )}
        </div>
        <span
          className={`${styles.transportPill} ${transport === "fallback" ? styles.transportPillFallback : ""}`}
        >
          {t(transportLabels.pill)}
        </span>
        <ChevronDownIcon width={12} height={12} />
      </button>

      {open &&
        createPortal(
          <div
            ref={popoverRef}
            className={styles.popover}
            style={{ bottom: popoverPos.bottom, left: popoverPos.left }}
            role="dialog"
            aria-label={t("txHealth.title")}
            data-testid={TID.txHealthPopover}
          >
            <div className={styles.popoverHeader}>
              <div className={styles.popoverTitleWrap}>
                <span className={`${styles.dot} ${dotClass(health.status)}`} />
                <h3 className={styles.popoverTitle}>{t("txHealth.title")}</h3>
              </div>
              <button
                type="button"
                className={styles.closeBtn}
                onClick={() => setOpen(false)}
                aria-label={t("txHealth.closeAria")}
              >
                <CloseIcon width={14} height={14} />
              </button>
            </div>

            <div className={`${styles.diagnosisBanner} ${diagnosisSeverityClass}`}>
              <strong>{statusLabel}:</strong> {diagnosisText}
            </div>

            <div className={styles.stagesGrid}>
              <div
                className={`${styles.stageCard} ${
                  health.status === "capture_error" ||
                  health.status === "capture_stalled" ||
                  health.status === "mic_silent"
                    ? styles.stageCardAlert
                    : ""
                }`}
              >
                <h4 className={styles.stageTitle}>{t("txHealth.stageCapture")}</h4>
                <div className={styles.kvGrid}>
                  <span className={styles.kvLabel}>{t("txHealth.backend")}</span>
                  <span className={styles.kvValue}>{health.backend}</span>
                  <span className={styles.kvLabel}>{t("txHealth.device")}</span>
                  <span className={styles.kvValue}>
                    {health.input_device ?? t("txHealth.systemDefault")}
                  </span>
                  <span className={styles.kvLabel}>{t("txHealth.rawLevel")}</span>
                  <span className={styles.kvValue}>{formatDb(health.raw_rms)}</span>
                  <span className={styles.kvLabel}>{t("txHealth.frames")}</span>
                  <span className={styles.kvValue}>{health.frames_captured}</span>
                  <span className={styles.kvLabel}>{t("txHealth.lastFrame")}</span>
                  <span className={styles.kvValue}>
                    {health.last_frame_age_ms == null ? "-" : `${health.last_frame_age_ms} ms`}
                  </span>
                  <span className={styles.kvLabel}>{t("txHealth.restarts")}</span>
                  <span className={styles.kvValue}>{health.capture_restarts}</span>
                </div>
                {health.capture_error && (
                  <p className={styles.errorNote}>{health.capture_error}</p>
                )}
              </div>

              <div
                className={`${styles.stageCard} ${
                  health.status === "gated_out" ? styles.stageCardAlert : ""
                }`}
              >
                <h4 className={styles.stageTitle}>{t("txHealth.stageFilter")}</h4>
                <div className={styles.kvGrid}>
                  <span className={styles.kvLabel}>{t("txHealth.filteredLevel")}</span>
                  <span className={styles.kvValue}>{formatDb(health.processed_rms)}</span>
                  <span className={styles.kvLabel}>{t("txHealth.threshold")}</span>
                  <span className={styles.kvValue}>
                    {health.noise_gate_enabled ? formatDb(health.vad_threshold) : "-"}
                  </span>
                  <span className={styles.kvLabel}>{t("txHealth.gateState")}</span>
                  <span className={styles.kvValue}>{gateText}</span>
                  <span className={styles.kvLabel}>{t("txHealth.passedSilenced")}</span>
                  <span className={styles.kvValue}>
                    {health.packets_encoded} / {health.frames_silenced}
                  </span>
                </div>
              </div>

              <div
                className={`${styles.stageCard} ${
                  health.status === "queue_dropped" ? styles.stageCardAlert : ""
                }`}
              >
                <h4 className={styles.stageTitle}>{t("txHealth.stageTransport")}</h4>
                <div className={styles.kvGrid}>
                  <span className={styles.kvLabel}>{t("txHealth.mode")}</span>
                  <span className={styles.kvValue}>{t(transportLabels.full)}</span>
                  <span className={styles.kvLabel}>{t("txHealth.autoFallbacks")}</span>
                  <span className={styles.kvValue}>
                    {health.udp_fallbacks} / {health.udp_recoveries}
                  </span>
                  <span className={styles.kvLabel}>{t("txHealth.udpTcpSent")}</span>
                  <span className={styles.kvValue}>
                    {health.udp_audio_sent} / {health.tcp_audio_sent}
                  </span>
                  <span className={styles.kvLabel}>{t("txHealth.fallbacksDropped")}</span>
                  <span className={styles.kvValue}>
                    {health.udp_send_fallbacks} / {health.packets_dropped}
                  </span>
                  <span className={styles.kvLabel}>{t("txHealth.resyncs")}</span>
                  <span className={styles.kvValue}>
                    {health.server_resync_requests} / {health.client_nonce_resyncs_sent}
                  </span>
                </div>
              </div>

              <div
                className={`${styles.stageCard} ${
                  health.status === "server_not_receiving" || health.status === "server_muted"
                    ? styles.stageCardAlert
                    : ""
                }`}
              >
                <h4 className={styles.stageTitle}>{t("txHealth.stageServer")}</h4>
                <div className={styles.kvGrid}>
                  <span className={styles.kvLabel}>{t("txHealth.txServerAck")}</span>
                  <span className={styles.kvValue}>
                    {health.server_udp_good} / {health.server_udp_late} /{" "}
                    {health.server_udp_lost} / {health.server_udp_resync}
                  </span>
                  <span className={styles.kvLabel}>{t("txHealth.rxInbound")}</span>
                  <span className={styles.kvValue}>{health.client_udp_good}</span>
                  <span className={styles.kvLabel}>{t("txHealth.udpPongs")}</span>
                  <span className={styles.kvValue}>{health.udp_pongs_received}</span>
                  <span className={styles.kvLabel}>{t("txHealth.rxDecryptErrors")}</span>
                  <span className={styles.kvValue}>{health.rx_decrypt_errors}</span>
                  <span className={styles.kvLabel}>{t("txHealth.rxResyncs")}</span>
                  <span className={styles.kvValue}>
                    {health.rx_resyncs_requested} / {health.rx_resyncs_applied}
                  </span>
                  <span className={styles.kvLabel}>{t("txHealth.playbackRestarts")}</span>
                  <span className={styles.kvValue}>{health.playback_restarts}</span>
                </div>
              </div>
            </div>

            <div className={styles.actionsRow}>
              <button
                type="button"
                className={styles.actionBtn}
                data-testid={TID.txHealthRestartMic}
                disabled={voiceState !== "active" || busyAction !== null}
                onClick={handleRestartMic}
              >
                <RefreshCwIcon width={12} height={12} />
                {t("txHealth.restartMic")}
              </button>
              <button
                type="button"
                className={styles.actionBtn}
                data-testid={TID.txHealthToggleTcp}
                disabled={busyAction !== null}
                onClick={() => handleSetForceTcp(transport !== "tcp")}
              >
                <ActivityIcon width={12} height={12} />
                {t(transportLabels.action)}
              </button>
              <button
                type="button"
                className={styles.actionBtn}
                disabled={busyAction !== null}
                onClick={handlePingNow}
              >
                {t("txHealth.pingNow")}
              </button>
              <button
                type="button"
                className={styles.actionBtn}
                onClick={() => {
                  setOpen(false);
                  navigate("/settings");
                }}
              >
                <SettingsIcon width={12} height={12} />
                {t("txHealth.audioSettings")}
              </button>
            </div>

            {health.recent_events.length > 0 && (
              <div className={styles.eventsSection}>
                <h4 className={styles.stageTitle}>{t("txHealth.recentEvents")}</h4>
                <ul className={styles.eventsList}>
                  {health.recent_events.map((ev, idx) => (
                    <li key={`${ev.timestamp_ms}-${idx}`} className={styles.eventItem}>
                      <span className={styles.eventTime}>
                        {formatEventTime(ev.timestamp_ms)}
                      </span>
                      <span>{ev.detail}</span>
                    </li>
                  ))}
                </ul>
              </div>
            )}
          </div>,
          document.body,
        )}
    </>
  );
}
