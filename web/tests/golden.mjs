// Golden-file test: run every case in web/tests/golden.json through the page
// (file input, mode, Optimize, the per-file download) in each browser, and
// compare the downloaded bytes with the native command line's. Also checks the
// zip of each batch against the single downloads, and that no request starts
// while a batch is being worked on.
//
// usage: node golden.mjs <repo root> [--browsers chromium,firefox,webkit]
//                        [--mutate] [--json <results file>]
// Exit status 0 only when every case in every browser matched.
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { chromium, firefox, webkit } from 'playwright';
import { serve } from './serve.mjs';
import { unzip } from './unzip.mjs';

const args = process.argv.slice(2);
const root = path.resolve(args[0]);
const opt = (name, fallback) => { const i = args.indexOf(name); return i >= 0 ? args[i + 1] : fallback; };
const browsers = opt('--browsers', 'chromium,firefox,webkit').split(',');
const mutate = args.includes('--mutate');
const jsonOut = opt('--json', null);
const golden = JSON.parse(fs.readFileSync(path.join(root, 'web/tests/golden.json'), 'utf8'));

const PDF_ID = /(\/ID\s*\[\s*<)([0-9A-Fa-f]*)(>\s*<)([0-9A-Fa-f]*)(>)/g;
function normalize(buf, how) {
  if (how !== 'pdf-id') return buf;
  const text = buf.toString('latin1').replace(PDF_ID, (_, a, x, b, y, c) => a + '0'.repeat(x.length) + b + '0'.repeat(y.length) + c);
  return Buffer.from(text, 'latin1');
}
const sha = (b) => crypto.createHash('sha256').update(b).digest('hex');

// The planted bug for the mutation check: flip one byte of every result in the Worker.
const MUTATION_FROM = 'const bytes = out.takeData();';
const MUTATION_TO = 'const bytes = out.takeData(); bytes[bytes.length >> 1] ^= 1;';
let mutated = 0;
const transform = mutate ? (p, text) => {
  if (p !== '/web/worker.js') return text;
  if (!text.includes(MUTATION_FROM)) throw new Error('mutation target not found in worker.js');
  mutated++;
  return text.replace(MUTATION_FROM, MUTATION_TO);
} : null;

const server = await serve(path.join(root, 'site'), { transform });
const base = `http://127.0.0.1:${server.address().port}`;
const engines = { chromium, firefox, webkit };
const results = [];
let failures = 0;

for (const name of browsers) {
  // Firefox saves a WebP download and then opens it in a tab, which Playwright
  // does not report as a download; an empty list of internally viewed types
  // makes it a plain download.
  const options = { chromium: { args: ['--no-sandbox'] }, firefox: { firefoxUserPrefs: { 'browser.download.viewableInternally.enabledTypes': '' } } }[name] ?? {};
  const browser = await engines[name].launch(options);
  const context = await browser.newContext({ acceptDownloads: true });
  const requests = [];
  context.on('request', (r) => requests.push({ url: r.url(), at: Date.now(), request: r }));
  const console_ = [];
  const version = browser.version();
  // A fresh tab for each batch: Chromium stops delivering downloads after the
  // tenth from one tab (its multiple-download limiter), so a batch is held to
  // nine downloads, its files and the zip.
  async function openPage() {
    const page = await context.newPage();
    page.on('console', (m) => console_.push(`${m.type()}: ${m.text()}`));
    page.on('pageerror', (e) => console_.push(`pageerror: ${e}`));
    // Status-line changes with their times, recorded by the test, not the page.
    await page.addInitScript(() => {
      window.__status = [];
      document.addEventListener('DOMContentLoaded', () => {
        const el = document.getElementById('status');
        new MutationObserver(() => window.__status.push([Date.now(), el.textContent])).observe(el, { childList: true, characterData: true, subtree: true });
      });
    });
    page.setDefaultTimeout(20 * 60 * 1000);
    await page.goto(`${base}/web/`);
    await page.waitForFunction(() => document.documentElement.dataset.engine);
    if (await page.evaluate(() => document.documentElement.dataset.engine) !== 'ready') throw new Error(`${name}: the engine did not start`);
    return page;
  }

  const modes = [...new Set(golden.cases.map((c) => c.mode))];
  for (const mode of modes) {
    const cases = golden.cases.filter((c) => c.mode === mode);
    if (cases.filter((c) => !c.refused && c.expect?.sha256).length > 8) throw new Error(`${mode}: more than eight written files in one batch; split it`);
    const page = await openPage();
    await page.setInputFiles('#files', cases.map((c) => path.join(root, c.input)));
    await page.check(`input[name="mode"][value="${mode}"]`);
    const before = requests.length;
    const t0 = Date.now();
    await page.click('#start');
    await page.waitForFunction(() => /^(Finished|Something went wrong)/.test(document.getElementById('status').textContent));
    const wall = Date.now() - t0;
    const status = await page.evaluate(() => window.__status.slice());
    const working = status.find(([, t]) => t.startsWith('Working on 1 of'))?.[0];
    const finished = status.find(([, t]) => /^(Finished|Something went wrong)/.test(t))?.[0];
    const batchRequests = requests.slice(before);
    const during = batchRequests.filter((r) => {
      const start = r.request.timing().startTime;
      const at = start > 0 ? start : r.at;
      return working !== undefined && at >= working && at <= finished;
    }).map((r) => r.url);
    const preparing = batchRequests.map((r) => r.url.replace(base, ''));

    const rowData = await page.$$eval('#rows li', (lis) => lis.map((li) => ({
      name: li.dataset.name, state: li.dataset.state, ms: +li.dataset.ms, memory: +(li.dataset.memory || 0),
      detail: li.querySelector('.row-detail').textContent, download: li.querySelector('a')?.download ?? null,
    })));
    const singles = new Map();
    for (const c of cases) {
      const file = path.basename(c.input);
      const r = rowData.find((x) => x.name === file);
      const result = { browser: name, version, input: c.input, format: c.format, mode, ms: r?.ms, memory: r?.memory };
      if (!r) {
        result.pass = false; result.why = 'no result row';
      } else if (r.state === 'done') {
        const [download] = await Promise.all([page.waitForEvent('download'), page.click(`#rows li[data-name="${file}"] a`)]);
        const bytes = fs.readFileSync(await download.path());
        singles.set(r.download, bytes);
        result.bytes = bytes.length;
        result.sha256 = sha(normalize(bytes, c.normalize));
        if (c.refused) { result.pass = false; result.why = 'written, but the page must refuse it'; }
        else if (!c.expect || !c.expect.sha256) { result.pass = false; result.why = `written, native refused: ${c.expect?.error}`; }
        else { result.pass = result.sha256 === c.expect.sha256 && bytes.length === c.expect.bytes; if (!result.pass) result.why = 'bytes differ from native'; }
      } else {
        result.error = r.detail;
        if (c.refused) { result.pass = r.detail.includes(c.refused); if (!result.pass) result.why = 'refusal text differs'; }
        else if (c.expect?.error !== undefined) { result.pass = r.detail === c.expect.error; if (!result.pass) result.why = 'error differs from native'; }
        else { result.pass = false; result.why = 'refused, native wrote a file'; }
      }
      if (!result.pass) failures++;
      results.push(result);
      console.log(JSON.stringify({ case: `${name} ${mode} ${c.input}`, pass: result.pass, why: result.why, ms: result.ms, memory_mb: Math.round((result.memory || 0) / 1048576), error: result.error }));
    }

    // The zip holds the same bytes as the single downloads, under the same names.
    let zipOk = null;
    if (singles.size > 0) {
      const [download] = await Promise.all([page.waitForEvent('download'), page.click('#zip')]);
      const entries = unzip(fs.readFileSync(await download.path()));
      zipOk = entries.length === singles.size && entries.every((e) => singles.has(e.name) && singles.get(e.name).equals(e.data));
      if (!zipOk) failures++;
    }
    const network = { browser: name, mode, wall_ms: wall, requests_while_working: during, requests_in_batch: preparing, zip_matches_downloads: zipOk };
    if (during.length) failures++;
    results.push(network);
    console.log(JSON.stringify(network));
    await page.close();
  }
  if (console_.some((l) => l.startsWith('pageerror') || l.startsWith('error'))) console.log(JSON.stringify({ browser: name, console: console_ }));
  await browser.close();
}
server.close();
if (mutate) console.log(JSON.stringify({ mutation: MUTATION_TO, served_mutated_worker: mutated }));
if (jsonOut) fs.writeFileSync(jsonOut, JSON.stringify(results, null, 2));
console.log(failures === 0 ? 'GOLDEN PASS' : `GOLDEN FAIL: ${failures}`);
process.exit(failures === 0 ? 0 : 1);
