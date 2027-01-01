// usage: node run.mjs <node|rust> [part ...]   -> /tmp/cmp/<which>.json
import { spawn, execFileSync } from 'node:child_process'
import fs from 'node:fs'; import path from 'node:path'; import crypto from 'node:crypto'
import { createRequire } from 'node:module'; import { fileURLToPath } from 'node:url'
import { startWorld, takeSeen, mails, world, CA } from './world.mjs'
const here = path.dirname(fileURLToPath(import.meta.url)), repo = path.resolve(here, '../..')
const require = createRequire(`${repo}/package.json`)
const { io } = createRequire(`${here}/package.json`)('socket.io-client')
const sqlite = require('sqlite3')
const [which, ...parts] = process.argv.slice(2)
const W = '/tmp/cmp/work', port = 3955, base = `http://127.0.0.1:${port}/audiobookshelf`
fs.rmSync(W, { recursive: true, force: true }); execFileSync('cp', ['-a', '/tmp/cmp/template', W]); for (const d of ['config', 'metadata']) fs.mkdirSync(`${W}/${d}`)
// "wine" runs the Windows program with Wine. FFMPEG_WIN and FFPROBE_WIN are the Windows versions of ffmpeg.
const WINE = which === 'wine', toWin = (t) => WINE ? t.replaceAll('/tmp/cmp/work', 'Z:/tmp/cmp/work') : t, toUnix = (t) => WINE ? t.replaceAll('Z:/tmp', '/tmp').replaceAll('Z%3A%2Ftmp', '%2Ftmp') : t
const env = { PATH: process.env.PATH, HOME: '/root', NODE_EXTRA_CA_CERTS: (which === 'wine' ? 'Z:' : '') + CA, DISABLE_SSRF_REQUEST_FILTER: '1', FFMPEG_PATH: WINE ? process.env.FFMPEG_WIN : '/usr/local/bin/ffmpeg', FFPROBE_PATH: WINE ? process.env.FFPROBE_WIN : '/usr/bin/ffprobe', LANG: 'C.UTF-8', WINEDEBUG: '-all', SKIP_BINARIES_CHECK: '1', RATE_LIMIT_AUTH_MAX: '9999', TZ: 'America/Chicago', CONFIG_PATH: toWin(`${W}/config`), METADATA_PATH: toWin(`${W}/metadata`), PORT: String(port), HOST: '127.0.0.1', SOURCE: 'test' }
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const stopWorld = await startWorld()
const startTime = Date.now()
let proc
const logFile = `/tmp/cmp/${which}.log`; fs.writeFileSync(logFile, '')
async function start() {
  const out = fs.openSync(logFile, 'a')
  const args = ['--port', String(port), '--host', '127.0.0.1', '--config', toWin(`${W}/config`), '--metadata', toWin(`${W}/metadata`), '--source', 'test']
  proc = which === 'node' ? spawn(process.execPath, ['dist-server/index.js', ...args], { cwd: repo, env, stdio: ['ignore', out, out] }) : spawn(WINE ? '/usr/bin/wine' : process.env.SERVER_EXE || `${repo}/rust/target/release/audiobookshelf`, [...(WINE ? [`${repo}/rust/target/x86_64-pc-windows-gnu/release/audiobookshelf.exe`] : []), ...args], { cwd: '/tmp/cmp', env, stdio: ['ignore', out, out] })
  for (let i = 0; i < 100; i++) { try { if ((await fetch(base + '/ping')).ok) return } catch {} await sleep(200) }
  throw new Error('does not start')
}
async function stop() { const gone = new Promise((r) => proc.on('exit', r)); proc.kill('SIGINT'); await Promise.race([gone, sleep(6000)]); proc.kill('SIGKILL'); await sleep(200) }
const steps = []
let token = '', cookies = {}
let events = []
const HEAD = ['content-type', 'content-disposition', 'content-range', 'accept-ranges', 'location', 'cache-control', 'vary', 'x-accel-redirect', 'access-control-allow-origin', 'content-length']
async function call(method, url, body, o = {}) {
  const headers = { connection: 'close', ...(o.noAuth ? {} : { authorization: `Bearer ${o.token || token}` }), ...(o.headers || {}) }
  if (Object.keys(cookies).length && o.cookies) headers.cookie = Object.entries(cookies).map(([k, v]) => `${k}=${v}`).join('; ')
  let data
  if (body instanceof FormData) data = body; else if (body !== undefined) { headers['content-type'] ??= 'application/json'; data = toWin(typeof body === 'string' ? body : JSON.stringify(body)) }
  let res
  try { res = await fetch(url.startsWith('http') ? url : (o.root ? `http://127.0.0.1:${port}` : base) + toWin(url), { method, headers, body: data, redirect: 'manual', signal: AbortSignal.timeout(60000) }) } catch (e) { return { status: 'ERR ' + (e.cause?.code || e.message), headers: {}, body: null } }
  for (const c of res.headers.getSetCookie()) { const [kv] = c.split(';'); const i = kv.indexOf('='); if (o.cookies) cookies[kv.slice(0, i)] = kv.slice(i + 1) }
  const buf = Buffer.from(await res.arrayBuffer()); const type = res.headers.get('content-type') || ''
  let out
  if (type.includes('json')) { try { out = JSON.parse(toUnix(buf.toString())) } catch { out = buf.toString() } } else if (!type || type.startsWith('text/') || type.includes('xml') || type.includes('mpegurl')) out = toUnix(buf.toString())
  else if (type.includes('zip') && buf.length) { const f = `/tmp/cmp/z-${which}.zip`; fs.writeFileSync(f, buf); out = execFileSync('unzip', ['-Z1', f]).toString().split('\n').sort() } else out = buf.length ? `${buf.length} bytes ${crypto.createHash('sha1').update(buf).digest('hex').slice(0, 10)}` : ''
  const h = {}; for (const k of HEAD) if (res.headers.has(k)) h[k] = res.headers.get(k)
  if (type.includes('json') || type.includes('zip') || o.noLength) delete h['content-length']
  if (o.setCookie) h['set-cookie'] = res.headers.getSetCookie().map((c) => c.replace(/=[^;]*/, '=*').replace(/Expires=[^;]*/i, 'Expires=*'))
  return { status: res.status, headers: h, body: out }
}
/** Calls and keeps the answer */
async function rec(method, url, body, o = {}) {
  const r = await call(method, url, body, o)
  if (method !== 'GET' || o.wait) await sleep(o.wait ?? 60)
  steps.push({ name: `${method} ${url}${body && !(body instanceof FormData) ? ' ' + JSON.stringify(body).slice(0, 160) : ''}${o.note ? ' #' + o.note : ''}`, ...(o.hide ? {} : r), events: events.sort((a, b) => JSON.stringify(a) < JSON.stringify(b) ? -1 : 1) }); events = []
  return r.body
}
const get = (u, o) => rec('GET', u, undefined, o), post = (u, b, o) => rec('POST', u, b ?? {}, o), patch = (u, b, o) => rec('PATCH', u, b, o), del = (u, b, o) => rec('DELETE', u, b, o)
const db = (sql) => new Promise((ok, bad) => { const d = new sqlite.Database(`${W}/config/absdatabase.sqlite`, sqlite.OPEN_READONLY, (e) => e && bad(e)); d.all(sql, (e, r) => { d.close(); e ? bad(e) : ok(r) }) })
const ORDER = { libraryItems: 'path', books: 'title, asin', podcasts: 'title', authors: 'name', series: 'name', podcastEpisodes: 'title', default: 'rowid' }
async function dump(note) {
  const out = {}
  for (const { name } of await db("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name NOT IN ('SequelizeMeta')")) {
    const rows = await db(`SELECT * FROM \`${name}\` ORDER BY ${ORDER[name] || ORDER.default}`)
    for (const r of rows) for (const k in r) { if (typeof r[k] === 'string') r[k] = toUnix(r[k]); if (typeof r[k] === 'string' && /^[[{]/.test(r[k])) try { r[k] = JSON.parse(r[k]) } catch {} }
    out[name] = rows
  }
  steps.push({ name: `DATABASE ${note}`, status: 200, headers: {}, body: out, events: [] })
}
function files(note, dirs = ['books', 'books2', 'podcasts', 'metadata', 'config']) {
  const out = []
  const walk = (d) => { for (const e of fs.readdirSync(d, { withFileTypes: true }).sort((a, b) => a.name < b.name ? -1 : 1)) { const p = path.join(d, e.name); if (p.includes('/logs') || p.includes('absdatabase') || p.includes('/backups/')) continue; if (e.isDirectory()) { out.push(p.slice(W.length) + '/'); walk(p) } else { const s = fs.readFileSync(p); let c = /\.(json|txt|opf)$/.test(p) ? s.toString() : `${s.length} ${crypto.createHash('sha1').update(s).digest('hex').slice(0, 10)}`; if (p.endsWith('.json')) try { c = JSON.parse(c) } catch {} out.push([p.slice(W.length), c]) } } }
  for (const d of dirs) if (fs.existsSync(`${W}/${d}`)) walk(`${W}/${d}`)
  steps.push({ name: `FILES ${note}`, status: 200, headers: {}, body: out, events: [] })
}
function out(note) { const s = takeSeen(); steps.push({ name: `REQUESTS OUT ${note}`, status: 200, headers: {}, body: s.sort((a, b) => JSON.stringify(a) < JSON.stringify(b) ? -1 : 1), events: [] }) }
function mailsOut(note) { steps.push({ name: `MAIL ${note}`, status: 200, headers: {}, body: mails.splice(0).map((m) => m.replace(/^(Date|Message-ID):.*$/gim, '$1: *').replace(/--_?NmP[^\s"]*|boundary="[^"]*"/g, '*').split('\n')), events: [] }) }
async function tasks() { for (let i = 0, quiet = 0; i < 400; i++) { const r = await call('GET', '/api/tasks?include=queue'), q = r.body.queuedTaskData; if (!r.body.tasks?.some((t) => !t.isFinished) && !q?.embedMetadata?.length) { if (++quiet > 4) return } else quiet = 0; await sleep(120) } }
/** Gathers the events of something that goes on for a while */
async function settle(note, ms = 400) { await sleep(ms); await tasks(); await sleep(ms); steps.push({ name: `EVENTS ${note}`, status: 200, headers: {}, body: null, events: events.sort((a, b) => JSON.stringify(a) < JSON.stringify(b) ? -1 : 1) }); events = [] }
let socket
async function connect(t) {
  socket?.close()
  socket = io(`http://127.0.0.1:${port}`, { path: '/audiobookshelf/socket.io', transports: ['websocket'], forceNew: true })
  socket.onAny((name, ...args) => { if (!['log', 'daily_logs'].includes(name)) events.push(JSON.parse(toUnix(JSON.stringify([name, ...args])))) })
  await new Promise((r) => socket.on('connect', r)); socket.emit('auth', t); await sleep(300)
}
const S = { W, base, port, which, rec, call, get, post, patch, del, db, dump, files, out, mailsOut, tasks, settle, connect, sleep, start, stop, world, steps, mails, env, get socket() { return socket }, get token() { return token }, set token(t) { token = t }, cookies, fs, path, clearEvents() { events = [] }, takeEvents() { const e = events; events = []; return e } }
try {
  await start()
  const script = (await import(process.env.SCRIPT || './script.mjs')).default(S)
  await script.base()
  for (const p of parts.length ? parts : Object.keys(script).filter((k) => k !== 'base')) { const n = steps.length; console.log('part', p); steps.push({ name: `=== ${p}`, status: 200, headers: {}, body: null, events: [] }); try { await script[p]() } catch (e) { console.log('BROKEN', p, e.stack.slice(0, 600)); steps.push({ name: 'BROKEN ' + p, status: 500, headers: {}, body: e.message, events: [] }) } console.log('  ', steps.length - n, 'steps') }
} catch (e) { console.log(e.stack) } finally {
  socket?.close(); await stop(); stopWorld()
  fs.writeFileSync(`/tmp/cmp/${which}.json`, JSON.stringify({ startTime, steps }))
  process.exit()
}
