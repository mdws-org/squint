// Squint in the browser. The module is compiled once when the page loads.
// Starting a batch readies one dedicated Worker per file before the first job
// runs, so nothing is fetched while the engine works; each Worker runs one job
// and is terminated when that job answers or traps.
import { zip } from './zip.js';

const $ = (id) => document.getElementById(id);
const form = $('job');
const input = $('files');
const drop = $('drop');
const queueList = $('queue');
const startButton = $('start');
const statusLine = $('status');
const results = $('results');
const rows = $('rows');
const zipButton = $('zip');

// The most pixels the page lets a Quality search take on. The module holds it
// to its own cap, set from wasm32's 4 GiB address space; Chromium, Firefox and
// WebKit each ran a search at that size, so no browser is asked for less.
const QUALITY_CAP = Infinity;

const wasmUrl = new URL('pkg/squint_web_bg.wasm', import.meta.url);
const workerUrl = new URL('worker.js', import.meta.url);
const modulePromise = (async () => {
  const response = await fetch(wasmUrl);
  if (!response.ok) throw new Error(`the engine did not load (${response.status})`);
  return WebAssembly.compileStreaming(response);
})();

let files = [];
let outputs = [];
let busy = false;
let zipUrl = null;

const sizeFormat = new Intl.NumberFormat('en', { maximumFractionDigits: 1 });
function size(n) {
  if (n < 1000) return `${n} bytes`;
  if (n < 1e6) return `${sizeFormat.format(n / 1e3)} KB`;
  return `${sizeFormat.format(n / 1e6)} MB`;
}

function spawn(module) {
  return new Promise((resolve, reject) => {
    const w = new Worker(workerUrl, { type: 'module' });
    w.onmessage = ({ data }) => {
      if (!data.ready) return;
      w.onmessage = w.onerror = null;
      resolve(w);
    };
    w.onerror = (e) => {
      e.preventDefault();
      w.terminate();
      reject(new Error(e.message || 'a worker did not start'));
    };
    w.postMessage({ module });
  });
}

function run(w, bytes, mode) {
  return new Promise((resolve) => {
    w.onmessage = ({ data }) => resolve(data);
    w.onerror = (e) => {
      e.preventDefault();
      resolve({ ok: false, trapped: true, error: e.message || 'the engine stopped' });
    };
    w.onmessageerror = () => resolve({ ok: false, error: 'the result could not be read' });
    w.postMessage({ bytes, mode, qualityCap: QUALITY_CAP }, [bytes]);
  }).finally(() => w.terminate());
}

async function showLimits() {
  const w = await spawn(await modulePromise);
  const limits = await new Promise((resolve) => {
    w.onmessage = ({ data }) => resolve(data);
    w.postMessage({ limits: true });
  });
  w.terminate();
  const quality = Math.min(limits.qualityCap, QUALITY_CAP);
  document.querySelector('[data-limit="quality"]').textContent = Math.floor(quality / 1e6);
  document.querySelector('[data-limit="png"]').textContent = Math.floor(limits.pngCap / 1e6);
}

function setFiles(list) {
  if (busy) return;
  files = [...list];
  queueList.replaceChildren(...files.map((f) => {
    const li = document.createElement('li');
    li.textContent = `${f.name}, ${size(f.size)}`;
    return li;
  }));
  queueList.hidden = files.length === 0;
  drop.classList.toggle('has-files', files.length > 0);
  startButton.classList.remove('quiet');
  startButton.disabled = files.length === 0;
  statusLine.textContent = files.length === 0 ? 'Choose files to begin.'
    : `${files.length} ${files.length === 1 ? 'file' : 'files'} chosen.`;
}

function outputName(name, convertedFrom, taken) {
  let out = name;
  if (convertedFrom) out = name.replace(/\.[^./\\]*$/, '') + '.jpg';
  const dot = out.lastIndexOf('.');
  const [stem, ext] = dot > 0 ? [out.slice(0, dot), out.slice(dot)] : [out, ''];
  let candidate = out;
  for (let n = 2; taken.has(candidate.toLowerCase()); n++) candidate = `${stem} (${n})${ext}`;
  taken.add(candidate.toLowerCase());
  return candidate;
}

function row(file, r, name) {
  const li = document.createElement('li');
  li.dataset.name = file.name;
  li.dataset.ms = Math.round(r.ms ?? 0);
  if (r.memory) li.dataset.memory = r.memory;
  const detail = document.createElement('span');
  detail.className = 'row-detail';
  if (r.ok) {
    li.dataset.state = 'done';
    const saved = 1 - r.data.byteLength / file.size;
    let text = `${size(file.size)} to ${size(r.data.byteLength)}`;
    if (r.convertedFrom) text = `${file.name}, ${text}, as JPEG`;
    else if (saved > 0) text += `, ${Math.round(saved * 100)}% smaller`;
    if (r.score !== null) text += `, score ${r.score.toFixed(1)}`;
    detail.textContent = `${text}.`;
    const a = document.createElement('a');
    a.className = 'row-name';
    a.href = URL.createObjectURL(new Blob([r.data], { type: 'application/octet-stream' }));
    a.download = name;
    a.textContent = name;
    li.append(a, detail);
  } else {
    li.dataset.state = 'refused';
    const title = document.createElement('span');
    title.className = 'row-name';
    title.textContent = file.name;
    detail.textContent = r.error;
    li.append(title, detail);
  }
  return li;
}

form.addEventListener('submit', async (event) => {
  event.preventDefault();
  if (busy || files.length === 0) return;
  busy = true;
  const mode = new FormData(form).get('mode');
  const batch = files;
  for (const el of form.elements) el.disabled = true;
  for (const a of rows.querySelectorAll('a[href^="blob:"]')) URL.revokeObjectURL(a.href);
  if (zipUrl) URL.revokeObjectURL(zipUrl);
  zipUrl = null;
  rows.replaceChildren();
  outputs = [];
  zipButton.hidden = true;
  queueList.hidden = true;
  results.hidden = false;
  const taken = new Set();
  let done = 0;
  try {
    statusLine.textContent = `Getting ready for ${batch.length} ${batch.length === 1 ? 'file' : 'files'}.`;
    const module = await modulePromise;
    const workers = await Promise.all(batch.map(() => spawn(module)));
    for (let i = 0; i < batch.length; i++) {
      const file = batch[i];
      statusLine.textContent = `Working on ${i + 1} of ${batch.length}: ${file.name}`;
      const r = await run(workers[i], await file.arrayBuffer(), mode);
      let name = null;
      if (r.ok) {
        name = outputName(file.name, r.convertedFrom, taken);
        outputs.push({ name, data: new Uint8Array(r.data) });
        done++;
      }
      rows.append(row(file, r, name));
    }
    const refused = batch.length - done;
    statusLine.textContent = `Finished: ${done} done${refused ? `, ${refused} skipped` : ''}.`;
    zipButton.hidden = outputs.length === 0;
    startButton.classList.toggle('quiet', outputs.length > 0);
  } catch (e) {
    statusLine.textContent = `Something went wrong: ${e.message}`;
  } finally {
    busy = false;
    for (const el of form.elements) el.disabled = false;
    startButton.disabled = files.length === 0;
  }
});

zipButton.addEventListener('click', () => {
  if (!zipUrl) zipUrl = URL.createObjectURL(zip(outputs));
  const a = document.createElement('a');
  a.href = zipUrl;
  a.download = 'squint.zip';
  document.body.append(a);
  a.click();
  a.remove();
});

input.addEventListener('change', () => setFiles(input.files));
for (const type of ['dragenter', 'dragover']) {
  drop.addEventListener(type, (e) => {
    e.preventDefault();
    if (!busy) drop.classList.add('over');
  });
}
for (const type of ['dragleave', 'drop']) drop.addEventListener(type, () => drop.classList.remove('over'));
drop.addEventListener('drop', (e) => {
  e.preventDefault();
  if (e.dataTransfer?.files?.length) setFiles(e.dataTransfer.files);
});

showLimits().then(() => {
  document.documentElement.dataset.engine = 'ready';
}, (e) => {
  document.documentElement.dataset.engine = 'failed';
  statusLine.textContent = `The engine could not start in this browser: ${e.message}`;
  startButton.disabled = true;
});
