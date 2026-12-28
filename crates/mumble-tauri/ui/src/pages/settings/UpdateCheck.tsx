import { invoke } from "@tauri-apps/api/core";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { isMobile } from "../../utils/platform";
import styles from "./UpdateCheck.module.css";

type Result = { text: "checking" | "current" | "failed" } | { text: "found"; version: string };

/** Looks for a new version now instead of at the next start.  The updater
 *  window opens by itself if there is one, and asks before it installs. */
export function UpdateCheck() {
  const { t } = useTranslation("settings");
  const [result, setResult] = useState<Result | null>(null);

  // The updater is not part of the Android app.
  if (isMobile) return null;

  const check = async () => {
    setResult({ text: "checking" });
    try {
      const version = await invoke<string | null>("updater_check_now");
      setResult(version ? { text: "found", version } : { text: "current" });
    } catch (e) {
      console.error("update check failed:", e);
      setResult({ text: "failed" });
    }
  };

  return (
    <div className={styles.updateCheck}>
      <button type="button" className={styles.button} onClick={check} disabled={result?.text === "checking"}>
        {t("updateCheck.check")}
      </button>
      <p className={styles.result} role="status">
        {result && t(`updateCheck.${result.text}`, result.text === "found" ? { version: result.version } : {})}
      </p>
    </div>
  );
}
