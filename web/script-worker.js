// The sandbox of Scripts: a dedicated module worker that holds the scripting engine (its own wasm, loaded here and
// nowhere else). It never sees the keys, the document or the network API of the page: it is handed the sheet's
// values and formulas as text plus the script text, and answers with a log and a list of writes (also text).
// The page ends a stuck run with worker.terminate(); a script that runs away in memory traps at the wasm's 512 MB cap.
import init, { runScript, listFunctions } from './script-pkg/evolve_drive_script.js';

let ready = null;
self.onmessage = async (ev) => {
  const m = ev.data;
  try {
    ready ||= init();
    await ready;
    if (m.type === 'run') self.postMessage({ id: m.id, type: 'result', out: runScript(String(m.snapshot), String(m.source), String(m.fn), JSON.stringify(m.options || {})) });
    else if (m.type === 'list') self.postMessage({ id: m.id, type: 'result', out: listFunctions(String(m.source)) });
  } catch (e) {
    self.postMessage({ id: m.id, type: 'crash', message: String((e && e.message) || e) });
  }
};
