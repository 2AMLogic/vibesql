/**
 * Vitest setup: make the WASM-dependent suites run without an HTTP server.
 *
 * Issue #6794. Under happy-dom, `fetch`, `Response` and `location` are
 * happy-dom's, and `location.origin` is http://localhost:3000. Two things in
 * the app fetch from that origin at runtime:
 *
 * 1. The wasm-pack loader. With no argument, the generated `__wbg_init()`
 *    fetches `new URL('vibesql_wasm_bg.wasm', import.meta.url)`, which
 *    resolves to http://localhost:3000/pkg/vibesql_wasm_bg.wasm. With no
 *    server that is ECONNREFUSED. With one, the loader passes happy-dom's
 *    Response to Node's `WebAssembly.instantiateStreaming`, which only accepts
 *    Node's own (undici) Response and throws ERR_INVALID_ARG_TYPE "... Received
 *    an instance of Response". The Content-Type is application/wasm, so the
 *    loader's non-streaming fallback is skipped and the error is rethrown.
 *    Browsers are unaffected: there `Response` is the native class.
 *
 *    Fix: initialise the bindings once here from the bytes on disk. That takes
 *    the `WebAssembly.instantiate(bytes)` path with no fetch, and the later
 *    no-argument `module.default()` call in src/db/wasm.ts is a no-op because
 *    the generated init returns early once the module is loaded.
 *
 * 2. `loadSqlDump()` fetches root-relative paths such as
 *    `/data/sqllogictest_results.sql`, which the dev server serves from
 *    `public/`. We answer same-origin requests for files under `public/` from
 *    disk; every other request goes to happy-dom's fetch unchanged.
 *
 * Production code paths are unchanged. If the bindings have not been built
 * (`./scripts/build-wasm.sh`), step 1 is skipped and the WASM-dependent suites
 * fail loudly on the missing import.
 */
import { existsSync, readFileSync, statSync } from 'node:fs'
import { dirname, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

const publicDir = resolve(dirname(fileURLToPath(import.meta.url)), '../../../public')
const wasmPath = resolve(publicDir, 'pkg/vibesql_wasm_bg.wasm')
const jsPath = resolve(publicDir, 'pkg/vibesql_wasm.js')

if (existsSync(wasmPath) && existsSync(jsPath)) {
  // Variable specifier so Vite's import analysis does not fail when the
  // bindings are absent; it resolves to the same module id as the static
  // `../../public/pkg/vibesql_wasm.js` import in src/db/wasm.ts.
  const bindings = (await import(/* @vite-ignore */ jsPath)) as {
    default: (input: { module_or_path: BufferSource }) => Promise<unknown>
  }
  await bindings.default({ module_or_path: readFileSync(wasmPath) })
}

const domFetch = globalThis.fetch.bind(globalThis)

/** Map a same-origin request to a file under public/, or null. */
function publicFileFor(input: RequestInfo | URL): string | null {
  const raw = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
  const url = new URL(raw, globalThis.location?.href ?? 'http://localhost:3000/')
  if (globalThis.location && url.origin !== globalThis.location.origin) return null
  const file = resolve(publicDir, '.' + decodeURIComponent(url.pathname))
  if (!file.startsWith(publicDir + sep)) return null
  return existsSync(file) && statSync(file).isFile() ? file : null
}

globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
  const file = publicFileFor(input)
  if (file) return new Response(readFileSync(file), { status: 200 })
  return domFetch(input, init)
}) as typeof fetch
