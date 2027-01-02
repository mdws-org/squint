// One job per Worker. The page posts the compiled module first, then at most
// one job; it terminates this Worker when the job has answered or trapped.
import { initSync, optimize, kind, qualityPixelCap, pngPixelCap } from './pkg/squint_web.js';

let module = null;

self.onmessage = ({ data }) => {
  if (data.module) {
    module = data.module;
    self.postMessage({ ready: true });
    return;
  }
  if (data.limits) {
    initSync({ module });
    self.postMessage({ qualityCap: qualityPixelCap(), pngCap: pngPixelCap() });
    return;
  }
  const input = new Uint8Array(data.bytes);
  let exports = null;
  const started = performance.now();
  try {
    exports = initSync({ module });
    const out = optimize(input, data.mode, data.qualityCap);
    const bytes = out.takeData();
    const reply = {
      ok: true,
      ms: performance.now() - started,
      kind: kind(input),
      score: out.score ?? null,
      quantized: out.quantized,
      convertedFrom: out.convertedFrom ?? null,
      memory: exports.memory.buffer.byteLength,
      data: bytes.buffer,
    };
    out.free();
    self.postMessage(reply, [bytes.buffer]);
  } catch (e) {
    self.postMessage({
      ok: false,
      ms: performance.now() - started,
      trapped: e instanceof WebAssembly.RuntimeError,
      error: e instanceof WebAssembly.RuntimeError ? `the engine stopped (${e.message})` : String(e && e.message || e),
      memory: exports ? exports.memory.buffer.byteLength : null,
    });
  }
};
