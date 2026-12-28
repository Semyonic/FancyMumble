import { getVersion } from "@tauri-apps/api/app";
import { useEffect, useState } from "react";
import styles from "./AppVersion.module.css";

/** Which build is running, so that people can tell whether an update arrived. */
export default function AppVersion() {
  const [version, setVersion] = useState<string | null>(null);

  useEffect(() => {
    getVersion()
      .then(setVersion)
      .catch((e) => console.error("app version unknown:", e));
  }, []);

  return version && <p className={styles.version}>FancyMumble {version}</p>;
}
