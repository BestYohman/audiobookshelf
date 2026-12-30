// Runs an Audiobookshelf server on made-up audiobooks and replaces their files in every way that happens in practice.
//
//   node scripts/upgrade-test/run.mjs                      the server in dist-server
//   SERVER_EXE=dist/win/audiobookshelf.exe node ...        a packaged server
//   SECOND_DRIVE=D:/ node ...                              the second library folder on another drive
//   node scripts/upgrade-test/run.mjs newFolder otherDrive only these cases
//
// ffmpeg and ffprobe have to be on the PATH, or set FFMPEG_PATH and FFPROBE_PATH.
import { spawn, execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import os from 'node:os'
import { fileURLToPath } from 'node:url'

const only = process.argv.slice(2)
const port = process.env.TEST_PORT || '13390'
const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
const onPath = (name) => execFileSync(process.platform === 'win32' ? 'where' : 'which', [name]).toString().split(/\r?\n/)[0]
const ffmpeg = process.env.FFMPEG_PATH || onPath('ffmpeg')
const ffprobe = process.env.FFPROBE_PATH || onPath('ffprobe')

const root = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), 'abs-')))
const F = path.join(root, 'F', 'Audio Books 2')
const G = path.join(process.env.SECOND_DRIVE ? fs.mkdtempSync(path.join(process.env.SECOND_DRIVE, 'abs-')) : root, 'G', 'Audio Books 3')
const stash = path.join(root, 'incoming')
for (const d of [F, G, stash, path.join(root, 'config'), path.join(root, 'metadata')]) fs.mkdirSync(d, { recursive: true })

const base = `http://127.0.0.1:${port}`
const logPath = path.join(root, 'server.log')
const log = fs.createWriteStream(logPath)
const [command, args] = process.env.SERVER_EXE ? [path.resolve(repo, process.env.SERVER_EXE), []] : [process.execPath, ['dist-server/index.js']]
const server = spawn(command, [...args, '--port', port, '--host', '127.0.0.1', '--config', path.join(root, 'config'), '--metadata', path.join(root, 'metadata'), '--source', 'test'], {
  cwd: repo,
  env: { ...process.env, FFMPEG_PATH: ffmpeg, FFPROBE_PATH: ffprobe, SKIP_BINARIES_CHECK: '1', ROUTER_BASE_PATH: '' }
})
server.stdout.pipe(log)
server.stderr.pipe(log)
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

let token = ''
async function api(method, url, body) {
  const res = await fetch(base + url, { method, headers: { connection: 'close', 'content-type': 'application/json', authorization: token ? `Bearer ${token}` : '' }, body: body ? JSON.stringify(body) : undefined })
  const text = await res.text()
  if (!res.ok) throw new Error(`${method} ${url} -> ${res.status} ${text.slice(0, 200)}`)
  try { return JSON.parse(text) } catch { return text }
}

// seconds long, with chapters every `step` seconds
function makeAudio(file, seconds, { kbps = 64, title = 'Book', author = 'Author', step = 0, chapterPrefix = 'Chapter', track } = {}) {
  fs.mkdirSync(path.dirname(file), { recursive: true })
  const args = ['-y', '-loglevel', 'error', '-f', 'lavfi', '-i', `sine=frequency=300:duration=${seconds}`]
  if (step) {
    let meta = ';FFMETADATA1\n'
    for (let s = 0, n = 1; s < seconds; s += step, n++) meta += `[CHAPTER]\nTIMEBASE=1/1000\nSTART=${s * 1000}\nEND=${Math.min(seconds, s + step) * 1000}\ntitle=${chapterPrefix} ${n}\n`
    const metaFile = path.join(root, `meta-${Math.random()}.txt`)
    fs.writeFileSync(metaFile, meta)
    args.push('-i', metaFile, '-map', '0:a', '-map_metadata', '1', '-map_chapters', '1')
  }
  args.push('-metadata', `album=${title}`, '-metadata', `artist=${author}`, ...(track ? ['-metadata', `track=${track}`] : []))
  args.push('-c:a', file.endsWith('.mp3') ? 'libmp3lame' : 'aac', '-b:a', `${kbps}k`, file)
  execFileSync(ffmpeg, args)
}

let library
const items = async () => (await api('GET', `/api/libraries/${library.id}/items?limit=500`)).results
const item = (id) => api('GET', `/api/items/${id}?expanded=1`)
async function waitTasks() {
  for (;;) {
    const { tasks } = await api('GET', '/api/tasks')
    if (!tasks.some((t) => !t.isFinished)) return
    await sleep(300)
  }
}
async function scan() {
  await api('POST', `/api/libraries/${library.id}/scan`)
  await sleep(500)
  await waitTasks()
}
// Long enough for the folder watcher to notice, wait its 10 seconds, and scan.
const settle = async () => { await sleep(17000); await waitTasks() }

const findBook = async (title) => (await items()).filter((i) => i.media.metadata.title === title || i.relPath.includes(title))
async function describe(title) {
  const out = []
  for (const it of await findBook(title)) {
    const full = await item(it.id)
    const prog = await api('GET', `/api/me/progress/${it.id}`).catch(() => null)
    out.push({
      id: full.id.slice(0, 8),
      missing: full.isMissing,
      path: full.relPath,
      tracks: full.media.tracks.map((t) => `${path.basename(t.metadata.path)} ${Math.round(t.duration)}s ${Math.round((t.bitRate || 0) / 1000) || Math.round((full.media.audioFiles.find((a) => a.ino === t.contentUrl.split('/').pop())?.bitRate || 0) / 1000)}kbps`),
      duration: Math.round(full.media.duration),
      chapters: `${full.media.chapters.length} [${full.media.chapters.slice(0, 2).map((c) => c.title).join(', ')}] end ${Math.round(full.media.chapters.at(-1)?.end || 0)}`,
      progress: prog ? `${Math.round(prog.currentTime)}s of ${Math.round(prog.duration)}s${prog.isFinished ? ' FINISHED' : ''}` : 'none',
      description: full.media.metadata.description,
      narrators: full.media.metadata.narrators?.join(',')
    })
  }
  return out
}

/** Fetch every track the way a player does. */
async function playable(title) {
  const res = []
  for (const it of await findBook(title)) {
    const full = await item(it.id)
    for (const t of full.media.tracks) {
      const r = await fetch(base + t.contentUrl, { headers: { authorization: `Bearer ${token}`, range: 'bytes=0-99' } })
      res.push(r.status)
      await r.arrayBuffer()
    }
  }
  return res.join(',')
}

async function as(username, password, fn) {
  const mine = token
  const login = await api('POST', '/login', { username, password })
  token = login.user.accessToken || login.user.token
  try { return await fn() } finally { token = mine }
}

export const ctx = { base, F, G, stash, root, makeAudio, api, items, item, scan, settle, describe, playable, sleep, findBook, as, get library() { return library } }

const scenarios = (await import('./scenarios.mjs')).default(ctx)
let failed = 0
try {
  for (let i = 0; i < 60; i++) { try { await fetch(base + '/status'); break } catch { await sleep(500) } }
  await api('POST', '/init', { newRoot: { username: 'root', password: 'test-pass' } })
  const login = await api('POST', '/login', { username: 'root', password: 'test-pass' })
  token = login.user.accessToken || login.user.token
  const chosen = Object.entries(scenarios).filter(([name]) => !only.length || only.includes(name))
  for (const [, s] of chosen) await s.setup()
  library = await api('POST', '/api/libraries', { name: 'Audiobooks', folders: [{ fullPath: F }, { fullPath: G }], mediaType: 'book', provider: 'audible' })
  await scan()
  for (const [name, s] of chosen) {
    console.log(`\n=== ${name}: ${s.about}`)
    const found = await findBook(s.title)
    const book = s.pick ? s.pick(found) : found[0]
    if (!book) { console.log('  NOT FOUND after first scan'); failed++; continue }
    await api('PATCH', `/api/items/${book.id}/media`, { metadata: { description: 'my own description' } })
    await api('PATCH', `/api/me/progress/${book.id}`, { currentTime: s.at ?? 60, duration: (await item(book.id)).media.duration })
    console.log('  before:', JSON.stringify(await describe(s.title), null, 1).replace(/\n\s*/g, ' '))
    try {
      await s.run(book)
      const after = await describe(s.title)
      console.log('  after: ', JSON.stringify(after, null, 1).replace(/\n\s*/g, ' '))
      console.log('  plays: ', await playable(s.title))
      const problems = await s.check(after, book)
      if (problems.length) { failed++; console.log('  PROBLEM:', problems.join('; ')) } else console.log('  OK')
    } catch (e) { failed++; console.log('  ERROR', e.stack) }
  }
} catch (e) { failed++; console.log(e.stack) } finally {
  server.kill()
  console.log(`\n${failed ? failed + ' scenario(s) with problems' : 'all good'}; log: ${logPath}`)
  if (failed && process.env.CI) console.log(fs.readFileSync(logPath, 'utf8').split('\n').slice(-400).join('\n'))
  process.exit(failed ? 1 : 0)
}
