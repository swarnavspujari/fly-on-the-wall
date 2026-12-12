import { useEffect, useState } from "react";
import { api } from "../api";
import { SettingsRow, Switch } from "./ui";

/** live.rs ENABLED_KEY: "false" is off, anything else (or nothing) is on. */
const LIVE_CAPTIONS_KEY = "live.enabled";

/** Settings › Recording › "Live captions" (on unless turned off). Saved at
 *  once, like the other Recording rows, and a running recording follows it. */
export default function LiveCaptionsRow() {
  const [on, setOn] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    api
      .getAppSetting(LIVE_CAPTIONS_KEY)
      .then((v) => {
        if (live) setOn(v !== "false");
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, []);

  const change = (next: boolean) => {
    setOn(next);
    setError(null);
    api.setAppSetting(LIVE_CAPTIONS_KEY, String(next)).catch((e) => {
      setOn(!next);
      setError(String(e));
    });
  };

  return (
    <SettingsRow
      title="Live captions"
      helper={error ?? "Rough text while you record. Captions pause when this computer is busy."}
      helperTone={error ? "error" : "default"}
      control={<Switch label="Live captions" checked={on} onChange={change} />}
    />
  );
}
