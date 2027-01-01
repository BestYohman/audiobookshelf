// usage: node diff.mjs [max steps] [name regex]   compares /tmp/cmp/node.json and rust.json
import fs from 'node:fs'
const [max = '30', re = '', depth = '8'] = process.argv.slice(2)
const load = (w) => JSON.parse(fs.readFileSync(`/tmp/cmp/${w}.json`))
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi
function prepare(d) {
  const label = new Map(), used = new Map(), t0 = d.startTime - 120000
  const add = (id, l) => { if (label.has(id)) return; const n = (used.get(l) || 0) + 1; used.set(l, n); label.set(id, n > 1 ? `<${l} ~${n}>` : `<${l}>`) }
  const dumps = d.steps.filter((s) => s.name.startsWith('DATABASE'))
  for (const s of dumps) { const b = s.body, by = Object.fromEntries([...(b.books || []), ...(b.podcasts || [])].map((x) => [x.id, x]))
    for (const r of b.libraryItems || []) { add(r.id, 'item ' + r.path); if (r.ino) add('ino' + r.ino, 'ino ' + r.path); for (const f of r.libraryFiles || []) add('ino' + f.ino, 'ino ' + f.metadata.path); if (by[r.mediaId]) add(r.mediaId, 'media ' + r.path) }
    for (const [t, k] of [['authors', 'name'], ['series', 'name'], ['libraries', 'id'], ['users', 'username'], ['libraryFolders', 'path'], ['collections', 'name'], ['playlists', 'name'], ['podcastEpisodes', 'title'], ['feeds', 'slug'], ['customMetadataProviders', 'name'], ['apiKeys', 'name']]) for (const r of b[t] || []) add(r.id, `${t} ${k === 'id' ? r.mediaType : r[k]}`)
    for (const r of b.bookAuthors || []) add(r.id, `ba ${label.get(r.bookId)} ${label.get(r.authorId)}`); for (const r of b.bookSeries || []) add(r.id, `bs ${label.get(r.bookId)} ${label.get(r.seriesId)}`); for (const r of b.feedEpisodes || []) add(r.id, `fe ${label.get(r.feedId)} ${r.title} ${r.filePath}`)
    for (const r of b.mediaProgresses || []) add(r.id, `mp ${label.get(r.mediaItemId)} ${label.get(r.userId)}`) }
  let n = 0
  const clean = (s) => s
    .replace(/\b2\.(39\.1|40\.0)\b/g, 'VERSION').replace(/((?:authors|series)\.)([A-Za-z0-9+/=%]{40,60})/g, (m, a, x) => { const t = Buffer.from(decodeURIComponent(x), 'base64').toString(); return t.match(UUID) ? a + t : m })
    .replace(/eyJ[\w-]+\.[\w-]+\.[\w-]+/g, 'JWT').replace(UUID, (u) => { if (/^(\d)\1{7}-/.test(u)) return u; if (!label.has(u)) add(u, 'id'); return label.get(u) })
    .replace(/(\/file\/|\/item\/<[^>]*>\/|ino":"|ebook\/|play_)(\d{5,12})\b/g, (m, a, i) => a + (label.get('ino' + i) || 'INO'))
    .replace(/\b(20\d\d-\d\d-\d\d)[ T](\d\d:\d\d:\d\d)(\.\d+)?( ?[+-]\d\d:?\d\d|Z)?/g, (m) => { const t = Date.parse(m.replace(' +', '+').replace(/([+-]\d\d)(\d\d)$/, '$1:$2')); return t > t0 || Date.parse(m.replace(/[ +].*$/, '').slice(0, 10)) >= Date.parse(new Date(t0).toISOString().slice(0, 10)) ? 'NOW' : m })
    .replace(/\b(1[7-9]\d{11})(\.\d+)?\b/g, (m, x) => (+x > t0 ? 'NOW' : m)).replace(/\b(Sun|Mon|Tue|Wed|Thu|Fri|Sat), \d\d? \w{3} \d{4} [\d:]{8} GMT/g, (m) => (Date.parse(m) > t0 ? 'NOW' : m)).replace(/ts=NOW/g, 'ts=NOW').replace(/2027-01-0\dT\d{4}/g, 'BACKUP').replace(/z-(node|rust)/g, 'z')
  const walk = (v, k) => {
    if (v === null || v === undefined) return v
    if (k === 'pash') return 'PASH'
    if (['authorName', 'authorNameLF', 'authorNamesFirstLast', 'authorNamesLastFirst', 'displayAuthor'].includes(k) && typeof v === 'string') return v.split(', ').sort().join(', ')
    if (k === 'mtimeMs' && v > 17e11) return 'MTIME'
    if (k === 'birthtimeMs' || k === 'birthtime') return 'BIRTH'
    if (typeof v === 'string') { if ((k === 'ino' || /inos?$/i.test(k || '')) && /^\d+$/.test(v)) return label.get('ino' + v) || 'INO'; return clean(v) }
    if (typeof v === 'number') { if (v > t0 && v < t0 + 1e9) return 'NOW'; return Number.isInteger(v) ? v : Math.round(v * 1e6) / 1e6 }
    if (Array.isArray(v)) return v.map((x) => walk(x, k))
    if (typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([a, b]) => [clean(/^\d{5,12}$/.test(a) ? 'ino' + a : a), walk(b, a)]))
    return v
  }
  const head = (h, s) => { h = { ...h }; if (h['content-type']?.startsWith('text/plain') || (h['content-type']?.startsWith('text/html') && typeof s.body === 'string' && !s.body.includes('<'))) delete h['content-type']; if (h['set-cookie']) h['set-cookie'] = h['set-cookie'].filter((c) => !c.startsWith('connect.sid')); return h }
  const order = (e) => JSON.stringify(e)
  return d.steps.map((s) => { const x = { name: clean(s.name), status: s.status, headers: head(walk(s.headers), s), body: s.name.startsWith('FILES') ? s.body.filter((f) => !/^\/config\/migrations|^\/metadata\/backups/.test(Array.isArray(f) ? f[0] : f)).map((x) => walk(x)).sort((p, q) => (JSON.stringify(p) < JSON.stringify(q) ? -1 : 1)) : typeof s.body === 'string' && s.body.includes('<pre>Range Not') ? 'Range Not Satisfiable' : walk(s.body), events: (walk(s.events) || []) }; x.events.sort((a, b) => (order(a) < order(b) ? -1 : 1)); return x })
}
const a = prepare(load(process.env.A || 'node')), b = prepare(load(process.env.B || 'rust'))
const canon = (v) => JSON.stringify(v, (k, o) => (o && typeof o === 'object' && !Array.isArray(o) ? Object.fromEntries(Object.entries(o).sort(([a], [b]) => (a < b ? -1 : 1))) : o))
function cmp(x, y, p, out) {
  if (out.length > 400) return
  if (x === y) return
  if (x && y && typeof x === 'object' && typeof y === 'object' && Array.isArray(x) === Array.isArray(y)) {
    if (Array.isArray(x)) { const sx = x.map((v) => canon(v)).sort(), sy = y.map((v) => canon(v)).sort(); if (x.length > 1 && x.length === y.length && sx.every((v, i) => v === sy[i])) { if (!x.every((v, i) => canon(v) === canon(y[i]))) out.push(`${p}: (order)`); return } if (x.length !== y.length) out.push(`${p}: length ${x.length} / ${y.length}` + (x.length + y.length < 12 ? `  ${JSON.stringify(x).slice(0, 300)}  |  ${JSON.stringify(y).slice(0, 300)}` : '')); for (let i = 0; i < Math.min(x.length, y.length); i++) cmp(x[i], y[i], `${p}[${i}]`, out); return }
    for (const k of new Set([...Object.keys(x), ...Object.keys(y)])) { if (!(k in x)) { if (k !== 'lastScanVersion') out.push(`${p}.${k}: missing / ${JSON.stringify(y[k])?.slice(0, 120)}`) } else if (!(k in y)) out.push(`${p}.${k}: ${JSON.stringify(x[k])?.slice(0, 120)} / missing`); else cmp(x[k], y[k], `${p}.${k}`, out) }
    return
  }
  out.push(`${p}: ${JSON.stringify(x)?.slice(0, 200)} / ${JSON.stringify(y)?.slice(0, 200)}`)
}
let shown = 0, bad = 0, ok = 0, orders = 0
const keyed = (l) => { const m = new Map(); let part = 'base', n = 0; for (const s of l) { if (s.name.startsWith('=== ')) { part = s.name; n = 0 } m.set(`${part} ${n++}`, s) } return m }
const ka = keyed(a), kb = keyed(b)
for (const [key, x] of ka) {
  const y = kb.get(key)
  if (!y) { console.log('?? only in node:', key, x.name.slice(0, 120)); continue }
  if (x.name.split(' ')[0] !== y.name.split(' ')[0]) { console.log('?? not the same step:', key, x.name.slice(0, 100), '|', y.name.slice(0, 100)); continue }
  const out = []; if (x.status !== y.status) out.push(`status ${x.status} / ${y.status}: ${JSON.stringify(x.body)?.slice(0, 150)} / ${JSON.stringify(y.body)?.slice(0, 150)}`); else cmp(x.body, y.body, '', out)
  cmp(x.headers, y.headers, 'header', out)
  const ev = (l) => l.map((e) => e[0]); if (JSON.stringify(ev(x.events)) !== JSON.stringify(ev(y.events))) out.push(`events ${ev(x.events).join(',').slice(0, 300)} / ${ev(y.events).join(',').slice(0, 300)}`); else cmp(x.events, y.events, 'events', out)
  const real = out.filter((o) => !o.includes('(order)') && !/: missing \/ null$|: null \/ missing$|^header\.(accept-ranges|cache-control|content-length): missing|extraData: null \/ \{\}|fileType: "\w+" \/ missing|titleIgnorePrefix: null \/ ""|updated: missing \/ false/.test(o))
  if (!real.length) { if (out.length) orders++; else ok++; if (!(process.env.ORDER && out.length)) continue }
  bad++
  if (new RegExp(re).test(x.name) && shown++ < +max) { console.log(`\n## [${key}] ${x.name.slice(0, 200)}`); for (const o of (process.env.ORDER ? out : real).slice(0, +depth)) console.log('   ' + o) }
}
console.log(`\n${ok} steps equal, ${orders} only in another order, ${bad} differ`)
