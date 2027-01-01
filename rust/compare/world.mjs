// A pretend internet: metadata services, podcast feeds, mail, notifications, OpenID
import https from 'node:https'; import http from 'node:http'; import net from 'node:net'; import fs from 'node:fs'; import path from 'node:path'; import crypto from 'node:crypto'
import { execFileSync } from 'node:child_process'
export const HOSTS = ['api.audible.com', 'api.audible.de', 'api.audnex.us', 'itunes.apple.com', 'www.googleapis.com', 'openlibrary.org', 'covers.openlibrary.org', 'api.audiobookcovers.com', 'api.fantlab.ru', 'fantlab.ru', 'pics.test']
export const PLAIN = ['feeds.test', 'custom.test', 'apprise.test', 'oidc.test', 'mail.test']
const C = '/tmp/cmp/certs', T = '/tmp/cmp/template'
export const CA = `${C}/ca.pem`
function certs() {
  if (fs.existsSync(CA)) return
  fs.mkdirSync(C, { recursive: true })
  const o = (...a) => execFileSync('openssl', a, { cwd: C, stdio: 'ignore' })
  o('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '3650', '-keyout', 'ca.key', '-out', 'ca.pem', '-subj', '/CN=Test CA', '-addext', 'basicConstraints=critical,CA:TRUE')
  o('req', '-newkey', 'rsa:2048', '-nodes', '-keyout', 'srv.key', '-out', 'srv.csr', '-subj', '/CN=world')
  fs.writeFileSync(`${C}/ext`, `subjectAltName=${HOSTS.map((h) => 'DNS:' + h).join(',')}\nbasicConstraints=CA:FALSE`)
  o('x509', '-req', '-in', 'srv.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial', '-days', '3650', '-out', 'srv.pem', '-extfile', 'ext')
}
export let seen = []
export const mails = []
export const world = { feedExtra: false, fail: false }
const { publicKey, privateKey } = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 })
const b64 = (o) => Buffer.from(typeof o === 'string' ? o : JSON.stringify(o)).toString('base64url')
const ISS = 'http://oidc.test:8099'
const nonces = {}
function idToken(claims) {
  const now = Math.floor(Date.now() / 1000)
  const head = b64({ alg: 'RS256', kid: 'k1', typ: 'JWT' }), body = b64({ iss: ISS, aud: 'abs-client', sub: 'sub-1', iat: now, exp: now + 300, ...claims })
  return `${head}.${body}.${crypto.sign('RSA-SHA256', Buffer.from(`${head}.${body}`), privateKey).toString('base64url')}`
}
const book = (asin, title, extra = {}) => ({ asin, title, authors: [{ asin: 'B000AUTH01', name: 'Ann Author' }, { name: 'Second Writer' }], narrators: [{ name: 'Nora Narrator' }, { name: 'New Narrator' }], publisherName: 'Audible Pub', summary: '<p>Summary of <b>' + title + '</b></p>', releaseDate: '2015-06-07T00:00:00.000Z', image: 'https://pics.test/b.jpg', genres: [{ name: 'Sci-Fi', type: 'genre' }, { name: 'Space', type: 'tag' }, { name: 'Sci-Fi', type: 'genre' }], seriesPrimary: { name: 'Great Saga', position: 'Book 1.5' }, seriesSecondary: { name: 'Side', position: '' }, language: 'english', runtimeLengthMin: 1, formatType: 'unabridged', isbn: '9780000000009', region: 'us', rating: '4.5', isAdult: false, subtitle: 'A Sub', ...extra })
const epoch = 1700000000
const item = (i, title, file, extra = '') => `<item><title>${title}</title><itunes:title>${title}</itunes:title><guid isPermaLink="false">guid-${i}</guid><pubDate>${new Date((epoch + i * 86400) * 1000).toUTCString()}</pubDate><description><![CDATA[<p>About <b>${title}</b> &amp; more</p>]]></description><itunes:subtitle>Sub ${i}</itunes:subtitle><itunes:duration>00:00:2${i}</itunes:duration><itunes:season>2</itunes:season><itunes:episode>${i}</itunes:episode><itunes:episodeType>full</itunes:episodeType><enclosure url="http://feeds.test:8099/media/${file}" length="1000" type="${file.endsWith('m4a') ? 'audio/x-m4a' : 'audio/mpeg'}"/>${extra}</item>`
const feed = () => `<?xml version="1.0" encoding="UTF-8"?><rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:podcast="https://podcastindex.org/namespace/1.0" xmlns:content="http://purl.org/rss/1.0/modules/content/"><channel><title>Feed &amp; Cast</title><link>http://feeds.test:8099/home</link><description>&lt;p&gt;The feed&lt;/p&gt;</description><itunes:author>Feed Author</itunes:author><itunes:owner><itunes:name>Owner</itunes:name><itunes:email>o@x.test</itunes:email></itunes:owner><itunes:image href="http://feeds.test:8099/img/d.jpg"/><itunes:category text="Society &amp; Culture"><itunes:category text="Documentary"/></itunes:category><itunes:category text="News"/><itunes:type>serial</itunes:type><itunes:explicit>yes</itunes:explicit><language>en-us</language>${world.feedExtra ? item(4, 'Brand New Episode', 'f3.m4a') : ''}${item(3, 'Third: the / one?', 'f3.m4a', '<podcast:chapters url="http://feeds.test:8099/chapters.json" type="application/json+chapters"/><content:encoded><![CDATA[<h1>Long</h1><p>encoded</p>]]></content:encoded>')}${item(2, 'Second Feed Episode', 'f2.mp3')}${item(1, 'First Feed Episode', 'f1.mp3')}<item><title>No file</title></item></channel></rss>`
function file(req, res, f, type) {
  const size = fs.statSync(f).size; res.writeHead(200, { 'content-type': type, 'content-length': size }); req.method === 'HEAD' ? res.end() : fs.createReadStream(f).pipe(res)
}
async function handle(req, res) {
  const host = (req.headers.host || '').split(':')[0], u = new URL(req.url.replace(/^\/+/, '/'), `http://${host}`), q = u.searchParams
  let body = ''; for await (const c of req) body += c
  seen.push({ host, method: req.method, url: req.url.replace(/^\/+/, '/').replace(/%20/g, '+'), auth: req.headers.authorization, type: body ? req.headers['content-type'] : undefined, body: body || undefined, accept: undefined })
  const json = (o, code = 200) => { res.writeHead(code, { 'content-type': 'application/json' }); res.end(JSON.stringify(o)) }
  if (world.fail) return json({ error: 'down' }, 500)
  const p = u.pathname
  if (host.startsWith('api.audible')) return json({ products: q.get('title')?.includes('Nothing') ? [] : [{ asin: 'B00AUD0001' }, { asin: 'B00AUD0002' }, { asin: 'B00MISSING' }] })
  if (host === 'api.audnex.us') {
    const m = p.match(/^\/(books|authors)\/([^/]+)(\/chapters)?$/)
    if (p === '/authors') return json(/author|person/i.test(q.get('name')) ? [{ asin: 'B000OTHER1', name: 'Somebody Else' }, { asin: 'B000AUTH01', name: q.get('name') }] : [])
    if (m?.[1] === 'authors') return json({ asin: m[2], name: 'Ann Author', description: 'Ann writes. She is an author.', image: 'https://pics.test/a.jpg', genres: [] })
    if (m?.[3]) return m[2] === 'B00TEST001' ? json({ asin: m[2], brandIntroDurationMs: 2000, brandOutroDurationMs: 3000, chapters: [{ lengthMs: 30000, startOffsetMs: 0, startOffsetSec: 0, title: 'Opening' }, { lengthMs: 33000, startOffsetMs: 30000, startOffsetSec: 30, title: 'Rest' }], isAccurate: true, runtimeLengthMs: 63000, runtimeLengthSec: 63 }) : json({ error: 'no' }, 404)
    if (m?.[2] === 'B00AUD0002') return json(book('B00AUD0002', 'The First Book', { subtitle: undefined, seriesPrimary: undefined, seriesSecondary: undefined, runtimeLengthMin: 300, formatType: 'abridged', genres: [] }))
    if (m?.[2] === 'B00MISSING') return json({ error: 'no' }, 404)
    return json(book(m?.[2], 'Audible Title ' + (m?.[2] || '').slice(-3)))
  }
  if (host === 'itunes.apple.com') return json({ resultCount: 2, results: q.get('entity') === 'podcast' ? [{ collectionId: 777, artistId: 5, collectionName: 'Feed & Cast', artistName: 'Feed Author', releaseDate: '2024-02-03T04:05:06Z', genres: ['News', 'Podcasts'], artworkUrl30: 'https://pics.test/30x30bb.jpg', artworkUrl600: 'https://pics.test/b.jpg', trackCount: 3, feedUrl: 'http://feeds.test:8099/feed.xml', collectionViewUrl: 'https://podcasts.test/777', trackExplicitness: 'explicit' }, { collectionId: 778, collectionName: 'Other', artistName: 'O', description: '<p>hi</p>' }] : [{ collectionId: 99, artistId: 3, collectionName: 'iTunes First Book', artistName: 'Ann Author, Jr., Carl Co & Dan, Z', releaseDate: '2004-01-01', primaryGenreName: 'Kids', description: 'x<br />y', artworkUrl60: 'https://pics.test/60x60bb.jpg', artworkUrl100: 'https://pics.test/100x100bb.jpg' }] })
  if (host === 'www.googleapis.com') return json({ items: [{ id: 'g1', volumeInfo: { title: 'Google First Book', subtitle: 'gs', authors: ['Ann Author', 'B'], publisher: 'GP', publisherDate: '1999-01-02', publishedDate: '1999-01-02', description: 'gd', industryIdentifiers: [{ type: 'ISBN_10', identifier: '0000000001' }, { type: 'ISBN_13', identifier: '9780000000001' }], categories: ['Fiction'], imageLinks: { smallThumbnail: 'http://pics.test/s.jpg', thumbnail: 'http://pics.test/b.jpg' } } }, { id: 'g2', volumeInfo: { title: 'The First Book' } }] })
  if (host === 'openlibrary.org') {
    if (p.startsWith('/search.json')) return json({ docs: [{ key: '/works/OL1W', title: 'The First Book', author_name: ['Ann Author'], first_publish_year: 2001, cover_edition_key: 'OL1M' }, { key: '/works/OL2W', title: 'The First Books', author_name: ['Ann Author'] }, { key: '/works/OL3W', title: 'Completely different and much longer name', author_name: ['Who'] }] })
    return json(p.includes('OL1W') ? { covers: [11, -1, 12], description: { value: 'works text' }, first_publish_date: '2001-02-03' } : { description: 'plain', first_publish_date: '1998-02-03' })
  }
  if (host === 'api.audiobookcovers.com') return json([{ versions: { png: { original: 'https://pics.test/b.jpg' } } }, { versions: { png: { original: 'https://pics.test/a.jpg' } } }])
  if (host === 'api.fantlab.ru') {
    if (p === '/search-works') return json([{ work_id: 1, work_type_id: 1 }, { work_id: 2, work_type_id: 7 }])
    if (p.startsWith('/edition/')) return json({ image: '/images/editions/big/5' })
    return json({ authors: [{ name: 'Анна' }, { name: ' ' }], work_name_alts: ['Alt'], work_id: 1, work_name: 'Книга', work_year: 1990, work_description: 'd', image: '/x.jpg', classificatory: { genre_group: [{ genre_group_id: 1, genre: [{ label: 'Фэнтези', genre: [{ label: 'sub' }] }] }] }, editions_blocks: { 10: { list: [{ edition_id: 4 }, { edition_id: 5, isbn: '5' }] } } })
  }
  if (host === 'pics.test' || host === 'covers.openlibrary.org' || host === 'fantlab.ru') return file(req, res, `${T}/pics/${p.endsWith('b.jpg') ? 'b' : 'a'}.jpg`, 'image/jpeg')
  if (host === 'custom.test') return q.get('query') === 'Nothing' ? json({ matches: [] }) : json({ matches: [{ title: 'Custom Title', subtitle: 5, author: 'Ann Author', narrator: 'Nora Narrator', publisher: 'CP', publishedYear: '2020', description: '<p>custom</p>', cover: 'https://pics.test/b.jpg', isbn: '1', asin: 'B00CUSTOM1', genres: ['CG'], tags: ['ct'], series: [{ series: 'CS', sequence: 3 }], language: 'English', duration: 100, unknown: 'x' }] })
  if (host === 'apprise.test') return json({ ok: true }, q.has('bad') ? 500 : 200)
  if (host === 'feeds.test') {
    if (p === '/feed.xml') { res.writeHead(200, { 'content-type': 'application/rss+xml' }); return res.end(feed()) }
    if (p === '/broken.xml') { res.writeHead(200); return res.end('<html>nope') }
    if (p === '/chapters.json') return json({ version: '1.2', chapters: [{ startTime: 0, title: 'A' }, { startTime: 10, title: 'B' }] })
    if (p.startsWith('/media/')) return file(req, res, `${T}/feedfiles/${path.basename(p)}`, p.endsWith('m4a') ? 'audio/mp4' : 'audio/mpeg')
    if (p.startsWith('/img/')) return file(req, res, `${T}/pics/${path.basename(p)}`, 'image/jpeg')
  }
  if (host === 'oidc.test') {
    if (p === '/.well-known/openid-configuration') return json({ issuer: ISS, authorization_endpoint: `${ISS}/authorize`, token_endpoint: `${ISS}/token`, userinfo_endpoint: `${ISS}/userinfo`, jwks_uri: `${ISS}/jwks`, end_session_endpoint: `${ISS}/logout`, id_token_signing_alg_values_supported: ['RS256'], response_types_supported: ['code'], subject_types_supported: ['public'] })
    if (p === '/jwks') return json({ keys: [{ ...publicKey.export({ format: 'jwk' }), kid: 'k1', use: 'sig', alg: 'RS256' }] })
    if (p === '/authorize') { const code = 'code' + Object.keys(nonces).length; nonces[code] = { nonce: q.get('nonce'), challenge: q.get('code_challenge') }; res.writeHead(302, { location: `${q.get('redirect_uri')}?code=${code}&state=${encodeURIComponent(q.get('state'))}` }); return res.end() }
    if (p === '/token') {
      const f = new URLSearchParams(body), n = nonces[f.get('code')]
      const ok = n && crypto.createHash('sha256').update(f.get('code_verifier') || '').digest('base64url') === n.challenge
      seen.at(-1).body = `grant=${f.get('grant_type')} redirect=${f.get('redirect_uri')} pkce=${ok}`
      if (!ok) return json({ error: 'invalid_grant' }, 400)
      return json({ access_token: 'at', token_type: 'Bearer', expires_in: 300, id_token: idToken(n.nonce ? { nonce: n.nonce } : {}) })
    }
    if (p === '/userinfo') return json({ sub: 'sub-1', preferred_username: 'oidcuser', name: 'Oidc User', email: 'oidc@x.test', email_verified: true, groups: ['ABS-Admins', 'user'] })
  }
  json({ error: 'unknown ' + host + p }, 404)
}
function smtp() {
  return net.createServer((s) => {
    let data = false, buf = '', mail = ''; s.write('220 mail.test ESMTP\r\n'); s.on('error', () => {})
    s.on('data', (d) => { buf += d; let i
      while ((i = buf.indexOf('\r\n')) >= 0) { const l = buf.slice(0, i); buf = buf.slice(i + 2)
        if (data) { if (l === '.') { data = false; mails.push(mail); mail = ''; s.write('250 ok\r\n') } else mail += l + '\n'; continue }
        mail += /^(MAIL|RCPT)/i.test(l) ? l + '\n' : ''
        if (/^(EHLO)/i.test(l)) s.write('250-mail.test\r\n250 8BITMIME\r\n'); else if (/^DATA/i.test(l)) { data = true; s.write('354 go\r\n') } else if (/^QUIT/i.test(l)) s.end('221 bye\r\n'); else s.write('250 ok\r\n') } })
  })
}
export async function startWorld() {
  certs()
  const hosts = fs.readFileSync('/etc/hosts', 'utf8'); const need = [...HOSTS, ...PLAIN].filter((h) => !hosts.includes(` ${h}\n`)); if (need.length) fs.appendFileSync('/etc/hosts', need.map((h) => `127.0.0.1 ${h}\n`).join(''))
  const a = https.createServer({ key: fs.readFileSync(`${C}/srv.key`), cert: fs.readFileSync(`${C}/srv.pem`) }, handle), b = http.createServer(handle), c = smtp()
  await new Promise((r) => a.listen(443, '127.0.0.1', r)); await new Promise((r) => b.listen(8099, '127.0.0.1', r)); await new Promise((r) => c.listen(2525, '127.0.0.1', r))
  return () => { a.close(); b.close(); c.close(); a.closeAllConnections(); b.closeAllConnections() }
}
export const takeSeen = () => { const s = seen; seen = []; return s }
