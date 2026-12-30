// Installs the original program, uses it, installs this fork over it, and checks that nothing is lost.
//
//   node windows/test-update.mjs <original installer> <installer of this fork> <version of this fork>
//
// Only for a throwaway Windows PC: it changes the installed Audiobookshelf.
import { execFileSync, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import os from 'node:os'

const [originalInstaller, forkInstaller, forkVersion] = process.argv.slice(2).map((a, i) => (i < 2 ? path.resolve(a) : a))
const KEY = 'HKCU\\Software\\Audiobookshelf'
const UNINSTALL = 'HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall'
const PORT = '13555'
const work = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), 'abs-update-')))
const dataDir = path.join(work, 'my data folder')
const booksDir = path.join(work, 'Audio Books')
const base = `http://127.0.0.1:${PORT}/audiobookshelf`
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

const problems = []
const check = (name, ok, detail = '') => {
  console.log(`${ok ? 'OK     ' : 'PROBLEM'} ${name}${ok || detail === '' ? '' : `: ${detail}`}`)
  if (!ok) problems.push(name)
}

const reg = (name) => {
  const result = spawnSync('reg', ['query', KEY, '/v', name], { encoding: 'utf8' })
  return result.status === 0 ? result.stdout.trim().split(/ {4}/).pop().trim() : null
}
const setReg = (name, type, value) => execFileSync('reg', ['add', KEY, '/v', name, '/t', type, '/d', value, '/f'])
const uninstallEntries = () => {
  const out = spawnSync('reg', ['query', UNINSTALL, '/s', '/f', 'Audiobookshelf', '/d'], { encoding: 'utf8' }).stdout
  return [...new Set(out.split(/\r?\n/).filter((line) => line.startsWith('HKEY')))]
}

function install(installer, name) {
  const log = path.join(work, `${name}.log`)
  console.log(`\nInstalling ${path.basename(installer)} (${name})`)
  const result = spawnSync(installer, ['/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', `/LOG=${log}`], { timeout: 240000 })
  if (result.status !== 0) {
    if (fs.existsSync(log)) console.log(fs.readFileSync(log, 'utf8').slice(-6000))
    throw new Error(`${name} ended with ${result.status} ${result.error || ''}`)
  }
}

let token = ''
async function api(method, url, body) {
  const res = await fetch(base + url, { method, headers: { connection: 'close', 'content-type': 'application/json', authorization: `Bearer ${token}` }, body: body ? JSON.stringify(body) : undefined })
  const text = await res.text()
  if (!res.ok) throw new Error(`${method} ${url} -> ${res.status} ${text.slice(0, 200)}`)
  try { return JSON.parse(text) } catch { return text }
}
async function waitForServer(version) {
  let last
  for (let i = 0; i < 240; i++) {
    try {
      last = (await api('GET', '/status')).serverVersion
      if (last === version) return
    } catch (error) { last = error.message }
    await sleep(1000)
  }
  const trayLog = path.join(process.env.LOCALAPPDATA, 'AudiobookshelfTray', 'logfile.txt')
  if (fs.existsSync(trayLog)) console.log(fs.readFileSync(trayLog, 'utf8').slice(-6000))
  throw new Error(`Server ${version} did not start: ${last}`)
}
const login = async () => {
  const { user } = await api('POST', '/login', { username: 'root', password: 'my password' })
  token = user.accessToken
}
function makeBook(folder, title, seconds, kbps) {
  const dir = path.join(booksDir, 'Ann Author', folder)
  fs.mkdirSync(dir, { recursive: true })
  execFileSync('ffmpeg', ['-y', '-loglevel', 'error', '-f', 'lavfi', '-i', `sine=duration=${seconds}`, '-metadata', `album=${title}`, '-metadata', 'artist=Ann Author', '-c:a', 'aac', '-b:a', `${kbps}k`, path.join(dir, `${title}.m4b`)])
}

let library
async function scan() {
  await api('POST', `/api/libraries/${library.id}/scan`)
  await sleep(1500)
  while ((await api('GET', '/api/tasks')).tasks.some((t) => !t.isFinished)) await sleep(500)
}
const books = async () => (await api('GET', `/api/libraries/${library.id}/items?limit=100`)).results

try {
  setReg('DataDir', 'REG_SZ', dataDir)
  setReg('ServerPort', 'REG_SZ', PORT)
  // The first start would set the default port
  setReg('SettingsMigrated', 'REG_DWORD', '1')
  fs.mkdirSync(dataDir)
  makeBook('First Book', 'First Book', 120, 32)
  makeBook('Second Book', 'Second Book', 120, 32)

  install(originalInstaller, 'original')
  await waitForServer('2.39.0')
  await api('POST', '/init', { newRoot: { username: 'root', password: 'my password' } })
  await login()
  library = await api('POST', '/api/libraries', { name: 'My books', folders: [{ fullPath: booksDir }], mediaType: 'book', provider: 'audible' })
  await scan()
  const before = await books()
  check('the original found both books', before.length === 2, before.length)
  for (const book of before) {
    await api('PATCH', `/api/items/${book.id}/media`, { metadata: { description: 'my own description' } })
    await api('PATCH', `/api/me/progress/${book.id}`, { currentTime: 77, duration: book.media.duration })
    await api('POST', `/api/me/item/${book.id}/bookmark`, { time: 30, title: 'my bookmark' })
  }
  await api('POST', '/api/collections', { libraryId: library.id, name: 'Favorites', books: before.map((b) => b.id) })
  await api('PATCH', '/api/settings', { sortingIgnorePrefix: true })

  // A book that was upgraded with the original program, which left the old entry behind
  makeBook('Second Book HQ', 'Second Book', 121, 128)
  fs.rmSync(path.join(booksDir, 'Ann Author', 'Second Book'), { recursive: true })
  await scan()
  const messy = await books()
  check('the original left a missing entry behind', messy.length === 3 && messy.filter((b) => b.isMissing).length === 1, messy.length)

  const installDir = reg('InstallDir')
  const entries = uninstallEntries()
  console.log(`installed in ${installDir}; ${entries.length} entry in the list of apps`)

  // The original is still running, like on a PC that is in use
  install(forkInstaller, 'update')
  await waitForServer(forkVersion)
  await login()

  check('installed in the same folder', reg('InstallDir') === installDir, reg('InstallDir'))
  check('still one entry in the list of apps', uninstallEntries().join() === entries.join() && entries.length === 1, uninstallEntries().join())
  check('app version', reg('AppVersion') === `v${forkVersion}`, reg('AppVersion'))
  check('same data folder', reg('DataDir') === dataDir, reg('DataDir'))
  check('same port', reg('ServerPort') === PORT, reg('ServerPort'))

  const backups = () => fs.readdirSync(path.join(dataDir, 'update-backups')).filter((f) => f.endsWith('.sqlite'))
  check('the database was saved first', backups().length === 1 && backups()[0].startsWith('absdatabase-original-'), backups().join())
  const saved = fs.readFileSync(path.join(dataDir, 'update-backups', backups()[0]))
  check('the saved database is complete', saved.subarray(0, 15).toString() === 'SQLite format 3' && saved.includes('my own description'), saved.length)

  await scan()
  const after = await books()
  check('the missing entry is connected again', after.length === 2 && !after.some((b) => b.isMissing), JSON.stringify(after.map((b) => [b.path, b.isMissing])))
  for (const book of before) {
    const now = await api('GET', `/api/items/${book.id}?expanded=1`).catch(() => null)
    const progress = await api('GET', `/api/me/progress/${book.id}`).catch(() => null)
    const title = book.media.metadata.title
    check(`${title}: same book with my description`, now?.media.metadata.description === 'my own description')
    check(`${title}: listening position`, Math.round(progress?.currentTime) === 77, progress?.currentTime)
  }
  const me = await api('GET', '/api/me')
  check('bookmarks', me.bookmarks.length === 2 && me.bookmarks.every((b) => before.some((x) => x.id === b.libraryItemId)), me.bookmarks.length)
  const { collections } = await api('GET', `/api/libraries/${library.id}/collections`).then((r) => ({ collections: r.results }))
  check('collection', collections.length === 1 && collections[0].books.length === 2)
  check('server settings', (await api('POST', '/api/authorize')).serverSettings.sortingIgnorePrefix === true)

  // The programs may only know the releases of this fork
  const tray = fs.readFileSync(path.join(installDir, 'AudiobookshelfTray.exe'))
  const has = (text) => tray.includes(Buffer.from(text, 'utf16le'))
  check('the tray program updates from this fork', has('BestYohman') && !has('audiobookshelf-windows') && !has('github.com/audiobookshelf/'))
  const page = await fetch(`${base}/login`).then((r) => r.text())
  const scripts = [...page.matchAll(/(?:src|href)="([^"]+\.js)"/g)].map((m) => m[1])
  const code = (await Promise.all(scripts.map((s) => fetch(new URL(s, `${base}/`)).then((r) => r.text())))).join('\n')
  check('the web page looks for updates of this fork', code.includes('BestYohman/audiobookshelf') && !/repos\/(advplyr|audiobookshelf)\/audiobookshelf/.test(code), `${scripts.length} scripts`)

  install(forkInstaller, 'update-again')
  await waitForServer(forkVersion)
  await login()
  check('a second update keeps the first saved database', backups().length === 2 && backups().some((f) => f.startsWith('absdatabase-original-')) && backups().includes('absdatabase-before-last-update.sqlite'), backups().join())
  check('all books are there after a second update', (await books()).length === 2)
} catch (error) {
  console.log(error.stack)
  problems.push(error.message)
}
console.log(problems.length ? `\n${problems.length} problem(s)` : '\nall good')
process.exit(problems.length ? 1 : 0)
