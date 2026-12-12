import { listen } from "@tauri-apps/api/event";
import { useEffect, useState } from "react";
import { api } from "../api";
import type { GpuOff, PipelineProgress } from "../types";

export interface GpuOffNotice {
  /** Why no graphics card was used, until the user dismissed it. */
  off: GpuOff | null;
  dismiss: () => void;
}

/** The "not using the graphics card" notice. The backend keeps the reason and
 *  whether it was dismissed (gpu.rs `off_notice`); it is asked at launch and
 *  each time a transcription has settled what it runs on. */
export function useGpuOffNotice(): GpuOffNotice {
  const [off, setOff] = useState<GpuOff | null>(null);
  useEffect(() => {
    let live = true;
    let unlisten: (() => void) | null = null;
    const ask = () =>
      void api
        .gpuOffNotice()
        .then((o) => {
          if (live) setOff(o);
        })
        .catch(() => {});
    ask();
    listen<PipelineProgress>("pipeline:progress", (e) => {
      // the stage right after the graphics card was chosen
      if (e.payload.stage === "preparing-audio") ask();
    })
      .then((un) => {
        if (live) unlisten = un;
        else un();
      })
      .catch(() => {});
    return () => {
      live = false;
      unlisten?.();
    };
  }, []);
  return {
    off,
    dismiss: () => {
      setOff(null);
      void api.dismissGpuOffNotice().catch(() => {});
    },
  };
}
