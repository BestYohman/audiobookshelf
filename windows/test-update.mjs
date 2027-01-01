// Installs the original program, uses it, installs this version over it, and checks that nothing is lost.
// Then it does the same with the version before, lets the program update itself, and uninstalls it.
//
//   node windows/test-update.mjs <original installer> <last installer of this fork> <new installer> <new version>
//
// Only for a throwaway Windows PC: it changes the installed Audiobookshelf.
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import crypto from 'node:crypto'
import http from 'node:http'
import fs from 'node:fs'
import path from 'node:path'
import os from 'node:os'

const [originalInstaller, lastInstaller, forkInstaller, forkVersion] = process.argv.slice(2).map((a, i) => (i < 3 ? path.resolve(a) : a))
const RUN = 'HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run'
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

const reg = (name, key = KEY) => {
  const result = spawnSync('reg', ['query', key, '/v', name], { encoding: 'utf8' })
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

/** The program finds a newer version in a list of releases, asks, loads it and installs it */
async function updatesItself(installDir) {
  const installer = fs.readFileSync(forkInstaller)
  const name = 'AudiobookshelfInstaller.v99.0.0.exe'
  const asked = []
  const site = http.createServer((req, res) => {
    asked.push(req.url)
    if (req.url.startsWith('/releases')) res.end(JSON.stringify([{ tag_name: 'v99.0.0', assets: [{ name, size: installer.length, digest: `sha256:${crypto.createHash('sha256').update(installer).digest('hex')}`, browser_download_url: `http://127.0.0.1:13556/${name}` }] }]))
    else res.end(installer)
  })
  await new Promise((resolve) => site.listen(13556, '127.0.0.1', resolve))
  closeTray()
  await waitUntilStopped()
  const before = fs.statSync(path.join(installDir, 'AudiobookshelfTray.exe')).ctimeMs
  spawn(path.join(installDir, 'AudiobookshelfTray.exe'), { detached: true, stdio: 'ignore', env: { ...process.env, AUDIOBOOKSHELF_TEST_RELEASES: 'http://127.0.0.1:13556/releases' } }).unref()
  await waitForServer(forkVersion)
  // It looks for updates after a minute
  let question = ''
  for (let i = 0; i < 100 && !question; i++) { await sleep(1000); question = windows('press') }
  check('it asks about the newer version', question.includes('v99.0.0'), question)
  await waitUntilStopped()
  await waitForServer(forkVersion)
  site.close()
  check('it loaded the installer', asked.includes(`/${name}`), asked.join())
  check('it installed the newer version by itself', fs.statSync(path.join(installDir, 'AudiobookshelfTray.exe')).ctimeMs > before)
  await login()
  check('all books are there after it updated itself', (await books()).length === 2)
}

/** Closes the program as the installer does, or presses "Yes" in its question and returns the text of it */
function windows(what) {
  const script = `
Add-Type @'
using System; using System.Text; using System.Runtime.InteropServices;
public static class W {
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string c, string t);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowEx(IntPtr p, IntPtr a, string c, string t);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr w, StringBuilder t, int n);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr w, uint m, IntPtr a, IntPtr b);
}
'@
if ('${what}' -eq 'close') { [void][W]::PostMessage([W]::FindWindow([NullString]::Value, 'AudiobookshelfTray'), 0x10, [IntPtr]0, [IntPtr]0); exit }
$w = [W]::FindWindow('#32770', 'Audiobookshelf')
if ($w -eq [IntPtr]0) { exit }
$c = [IntPtr]0
while (($c = [W]::FindWindowEx($w, $c, 'Static', [NullString]::Value)) -ne [IntPtr]0) { $t = New-Object Text.StringBuilder 1000; [void][W]::GetWindowText($c, $t, 1000); Write-Output $t.ToString() }
[void][W]::PostMessage($w, 0x111, [IntPtr]6, [IntPtr]0)`
  return spawnSync('powershell', ['-NoProfile', '-EncodedCommand', Buffer.from(script, 'utf16le').toString('base64')], { encoding: 'utf8' }).stdout.trim()
}
const closeTray = () => windows('close')
async function waitUntilStopped() {
  for (let i = 0; i < 60; i++) {
    if (!(await fetch(`${base}/status`).catch(() => null))) return
    await sleep(500)
  }
  throw new Error('the server does not stop')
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

  const files = () => fs.readdirSync(installDir).sort()
  const known = ['AudiobookshelfTray.exe', 'LICENSE.txt', 'audiobookshelf.exe', 'ffmpeg.exe', 'ffprobe.exe', 'unins000.dat', 'unins000.exe', 'unins000.msg']
  check('nothing of the original program is left', files().every((f) => known.includes(f)), files().join(', '))
  check('it starts together with Windows', reg('Audiobookshelf', RUN) === `"${path.join(installDir, 'AudiobookshelfTray.exe')}"`, reg('Audiobookshelf', RUN))
  const memory = (name) => spawnSync('powershell', ['-NoProfile', '-Command', `(Get-Process ${name}).PrivateMemorySize64 / 1MB; (Get-Process ${name}).WorkingSet64 / 1MB`], { encoding: 'utf8' }).stdout.trim().split(/\s+/).map((n) => Math.round(n))
  for (const name of ['audiobookshelf', 'AudiobookshelfTray']) console.log(`RAM of ${name}: ${memory(name)[0]} MB of its own, ${memory(name)[1]} MB with parts that programs share`)

  install(forkInstaller, 'update-again')
  await waitForServer(forkVersion)
  await login()
  check('a second update keeps the first saved database', backups().length === 2 && backups().some((f) => f.startsWith('absdatabase-original-')) && backups().includes('absdatabase-before-last-update.sqlite'), backups().join())
  check('all books are there after a second update', (await books()).length === 2)

  // Back to the version before, as somebody would do who is not happy with the new one
  install(lastInstaller, 'version-before')
  await waitForServer('2.39.1')
  await login()
  check('the version before can still use the data', (await books()).length === 2)
  install(forkInstaller, 'update-from-version-before')
  await waitForServer(forkVersion)
  await login()
  check('all books are there after the update from the version before', (await books()).length === 2)
  check('one entry in the list of apps', uninstallEntries().length === 1, uninstallEntries().join())
  check('nothing of the version before is left', files().every((f) => known.includes(f)), files().join(', '))

  await updatesItself(installDir)

  spawnSync(path.join(installDir, 'unins000.exe'), ['/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART'], { timeout: 120000 })
  for (let i = 0; i < 30 && fs.existsSync(path.join(installDir, 'audiobookshelf.exe')); i++) await sleep(1000)
  check('uninstalled', !fs.existsSync(installDir), fs.existsSync(installDir) && files().join(', '))
  check('the data stays after uninstalling', fs.existsSync(path.join(dataDir, 'config', 'absdatabase.sqlite')) && reg('DataDir') === dataDir)
  check('it does not start with Windows any more', reg('Audiobookshelf', RUN) === null, reg('Audiobookshelf', RUN))
} catch (error) {
  console.log(error.stack)
  problems.push(error.message)
}
console.log(problems.length ? `\n${problems.length} problem(s)` : '\nall good')
process.exit(problems.length ? 1 : 0)
