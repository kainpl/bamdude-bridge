import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

type Queue = { name: string; dpi: number; width_px: number; height_px: number; paper_width_px: number; paper_height_px: number };
type Choice = { queue: Queue; sheet: string | null; reason: string | null };
type Selection = { queue: Queue; sheet: string; slot: string };
type Snapshot = { enabled: boolean; selected: Selection[]; outcomes: Record<string,string> };

const messages: Record<string,string> = {
  starting: "Starting…", waiting: "Waiting for work or approval in BamDude",
  ready: "Ready", printing: "Printing…", missing: "Printer missing",
  changed: "Media changed. Select again and approve the new entry in BamDude.",
  refused: "Key refused. Check print permission.", disabled: "Device labels disabled",
  unreachable: "Server unreachable", unknown: "Outcome unknown. Check the queue before reprinting.",
  retrying: "Sending the result again. The label will not print twice.",
  invalid: "Unexpected response", storage: "Cannot save the result", unconfigured: "Save the server and key first"
};
function different(a: Queue, b: Queue) {
  return (Object.keys(a) as (keyof Queue)[]).some(k => a[k] !== b[k]);
}

export function ParcelPrinters() {
  const [items, setItems] = useState<Choice[]>([]);
  const [snapshot, setSnapshot] = useState<Snapshot>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const refresh = useCallback(async () => {
    setSnapshot(await invoke<Snapshot>("parcel_state"));
  }, []);
  const scan = useCallback(async () => {
    setBusy(true);
    try {
      setItems(await invoke<Choice[]>("parcel_inventory"));
      setError("");
    } catch (err) { setError(String(err)); }
    finally { setBusy(false); }
  }, []);
  useEffect(() => {
    void refresh().then(scan).catch(() => {});
    const timer = window.setInterval(() => void refresh().catch(() => {}), 3000);
    return () => window.clearInterval(timer);
  }, [refresh, scan]);
  if (!snapshot) return null;
  const change = async (command: string, args: Record<string, unknown>) => {
    setBusy(true);
    setError("");
    try { await invoke(command, args); await refresh(); }
    catch (err) { setError(String(err)); }
    finally { setBusy(false); }
  };
  const missing = snapshot.selected.filter(x => !items.some(i => i.queue.name === x.queue.name))
    .map(x => ({queue:x.queue, sheet:x.sheet, reason:"Printer missing"}));
  return <section className="panel" aria-label="Windows printers">
    <div className="queue-header">
      <h2>Windows parcel printers</h2>
      <button type="button" disabled={busy} onClick={scan}>Refresh</button>
    </div>
    <small>Choose printers for parcel labels. Approve each new entry in BamDude. Starting enables these queues on future launches too.</small>
    {[...items, ...missing].map(({queue, sheet, reason}) => {
      const saved = snapshot.selected.find(x => x.queue.name === queue.name);
      const changed = saved && different(saved.queue, queue);
      const code = saved && snapshot.outcomes[saved.slot];
      const state = reason || (changed ? messages.changed : saved && (snapshot.enabled ? messages[code || "starting"] || "Waiting" : "Stopped"));
      return <div className="queue-entry" key={queue.name}>
        <div><strong>{queue.name}</strong>
          <small>{[sheet === "101" ? "Label" : sheet, queue.dpi > 0 && queue.dpi + " dpi",
            queue.width_px > 0 && queue.width_px + " × " + queue.height_px + " dots", saved && "ID …" + saved.slot.slice(-6)].filter(Boolean).join(" · ")}</small>
          {state && <small role="status">{state}</small>}
        </div>
        <div>
          {(!saved || changed) && <button type="button" disabled={busy || !!reason}
            onClick={() => change("parcel_select",{name:queue.name, selected:true})}>{saved ? "Pair again" : "Select"}</button>}
          {saved && <button type="button" disabled={busy}
            onClick={() => change("parcel_select",{name:queue.name,selected:false})}>Remove</button>}
        </div>
      </div>;
    })}
    {error && <p className="bad" role="alert">{error}</p>}
    <button type="button" disabled={busy || !snapshot.selected.length}
      onClick={() => change("parcel_enable",{enabled:!snapshot.enabled})}>
      {snapshot.enabled ? "Stop parcel printers" : "Start parcel printers"}
    </button>
  </section>;
}
