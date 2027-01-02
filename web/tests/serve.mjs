// A static server for site/ on 127.0.0.1 that sends the headers site/_headers
// gives each path, so the page is tested under the policy it is deployed with.
// Rules are applied in file order: a matching rule's `! Name` removes that
// header, and a header set again is joined to the earlier value with a comma,
// as Cloudflare Pages documents. `wrangler pages dev` is the reference; this
// only has to agree with it for the rules in site/_headers.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';

const TYPES = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css',
  '.wasm': 'application/wasm', '.svg': 'image/svg+xml', '.woff2': 'font/woff2', '.webp': 'image/webp',
  '.jpg': 'image/jpeg', '.png': 'image/png', '.txt': 'text/plain', '.xml': 'application/xml',
};

export function parseHeaders(text) {
  const rules = [];
  for (const raw of text.split('\n')) {
    if (!raw.trim() || raw.trim().startsWith('#')) continue;
    if (!/^\s/.test(raw)) {
      rules.push({ pattern: raw.trim(), set: [], detach: [] });
    } else if (raw.trim().startsWith('!')) {
      rules.at(-1).detach.push(raw.trim().slice(1).trim().toLowerCase());
    } else {
      const i = raw.indexOf(':');
      rules.at(-1).set.push([raw.slice(0, i).trim(), raw.slice(i + 1).trim()]);
    }
  }
  return rules;
}

function matches(pattern, pathname) {
  const re = new RegExp('^' + pattern.split('*').map((s) => s.replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/:\w+/g, '[^/]+')).join('.*') + '$');
  return re.test(pathname);
}

export function headersFor(rules, pathname) {
  const out = new Map();
  for (const rule of rules) {
    if (!matches(rule.pattern, pathname)) continue;
    for (const name of rule.detach) out.delete(name);
    for (const [name, value] of rule.set) {
      const key = name.toLowerCase();
      const prev = out.get(key);
      out.set(key, prev ? [prev[0], `${prev[1]}, ${value}`] : [name, value]);
    }
  }
  return [...out.values()];
}

// transform(pathname, text) may rewrite a JavaScript file as it is served.
export function serve(siteDir, { port = 0, transform = null } = {}) {
  const rules = parseHeaders(fs.readFileSync(path.join(siteDir, '_headers'), 'utf8'));
  const server = http.createServer((req, res) => {
    const pathname = decodeURIComponent(new URL(req.url, 'http://x').pathname);
    let file = path.join(siteDir, pathname);
    if (!file.startsWith(siteDir)) { res.writeHead(403); return res.end(); }
    if (fs.existsSync(file) && fs.statSync(file).isDirectory()) file = path.join(file, 'index.html');
    if (!fs.existsSync(file)) { res.writeHead(404); return res.end(); }
    const headers = { 'content-type': TYPES[path.extname(file)] || 'application/octet-stream', 'cache-control': 'no-store' };
    for (const [name, value] of headersFor(rules, pathname)) headers[name] = value;
    let body = fs.readFileSync(file);
    if (transform && file.endsWith('.js')) body = Buffer.from(transform(pathname, body.toString('utf8')));
    res.writeHead(200, headers);
    res.end(body);
  });
  return new Promise((resolve) => server.listen(port, '127.0.0.1', () => resolve(server)));
}

// node web/tests/serve.mjs [port]: serve site/ with its _headers on 127.0.0.1.
if (import.meta.url === `file://${process.argv[1]}`) {
  const siteDir = new URL('../../site', import.meta.url).pathname;
  const server = await serve(siteDir, { port: Number(process.argv[2] ?? 8790) });
  console.log(`http://127.0.0.1:${server.address().port}/web/`);
}
