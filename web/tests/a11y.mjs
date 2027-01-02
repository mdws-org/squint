// axe on the browser page, empty and after a finished job with a written file
// and a refused one, at a desktop and a phone width.
// usage: node a11y.mjs <repo root> [--browsers chromium,firefox,webkit]
// Exit status 0 only when axe reports no violation and the empty page shows
// no results.
import path from 'node:path';
import { chromium, firefox, webkit } from 'playwright';
import { AxeBuilder } from '@axe-core/playwright';
import { serve } from './serve.mjs';

const args = process.argv.slice(2);
const root = path.resolve(args[0]);
const i = args.indexOf('--browsers');
const browsers = (i >= 0 ? args[i + 1] : 'chromium').split(',');
const server = await serve(path.join(root, 'site'));
const base = `http://127.0.0.1:${server.address().port}`;
const engines = { chromium, firefox, webkit };
let violations = 0;

for (const name of browsers) {
  const browser = await engines[name].launch(name === 'chromium' ? { args: ['--no-sandbox'] } : {});
  for (const viewport of [{ width: 1512, height: 982 }, { width: 390, height: 844 }]) {
    const context = await browser.newContext({ viewport });
    const page = await context.newPage();
    page.setDefaultTimeout(5 * 60 * 1000);
    await page.goto(`${base}/web/`);
    await page.waitForFunction(() => document.documentElement.dataset.engine === 'ready');
    const states = [['empty', null]];
    states.push(['finished', async () => {
      await page.setInputFiles('#files', [path.join(root, 'web/tests/inputs/photo.jpg'), path.join(root, 'web/tests/inputs/garbage.jpg')]);
      await page.click('#start');
      await page.waitForFunction(() => document.getElementById('status').textContent.startsWith('Finished'));
    }]);
    for (const [state, act] of states) {
      if (act) await act();
      // Before any job, the results and the zip button are hidden.
      if (!act) for (const id of ['#results', '#zip']) {
        if (await page.locator(id).isVisible()) { violations += 1; console.log(`${name} ${viewport.width}x${viewport.height}: ${id} is visible before any job`); }
      }
      const r = await new AxeBuilder({ page }).analyze();
      violations += r.violations.length;
      console.log(JSON.stringify({
        browser: name, viewport: `${viewport.width}x${viewport.height}`, state, axe: r.testEngine.version,
        passes: r.passes.length, incomplete: r.incomplete.map((v) => v.id),
        violations: r.violations.map((v) => ({ id: v.id, impact: v.impact, nodes: v.nodes.map((n) => n.target.join(' ')) })),
      }));
    }
    await context.close();
  }
  await browser.close();
}
server.close();
console.log(violations === 0 ? 'AXE PASS' : `AXE FAIL: ${violations}`);
process.exit(violations === 0 ? 0 : 1);
