// Makes the library that both servers get
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'; import path from 'node:path'
export const T = '/tmp/cmp/template'
const ff = (...a) => execFileSync('/usr/local/bin/ffmpeg', ['-y', '-loglevel', 'error', ...a])
const w = (f, s) => { f = path.join(T, f); fs.mkdirSync(path.dirname(f), { recursive: true }); fs.writeFileSync(f, s) }
const jpg = (f, color, size = '400x600') => { f = path.join(T, f); fs.mkdirSync(path.dirname(f), { recursive: true }); ff('-f', 'lavfi', '-i', `color=${color}:s=${size}`, '-frames:v', '1', f) }
let n = 0
function audio(file, seconds, tags = {}, { step = 0, cover, kbps = 32, vbr } = {}) {
  file = path.join(T, file); fs.mkdirSync(path.dirname(file), { recursive: true })
  const args = ['-f', 'lavfi', '-i', `sine=frequency=${300 + n++ * 7}:duration=${seconds}`]
  let maps = ['-map', '0:a'], next = 1
  if (step) {
    let m = ';FFMETADATA1\n'
    for (let s = 0, i = 1; s < seconds; s += step, i++) m += `[CHAPTER]\nTIMEBASE=1/1000\nSTART=${s * 1000}\nEND=${Math.min(seconds, s + step) * 1000}\ntitle=Chapter ${i}: Ünï\n`
    fs.writeFileSync('/tmp/cmp/chapters.txt', m); args.push('-i', '/tmp/cmp/chapters.txt'); maps.push('-map_chapters', String(next++))
  }
  if (cover) { args.push('-i', path.join(T, cover)); maps.push('-map', `${next++}:v`, '-c:v', 'copy', '-disposition:v:0', 'attached_pic') }
  args.push(...maps); for (const [k, v] of Object.entries(tags)) args.push('-metadata', `${k}=${v}`)
  const codec = { '.mp3': 'libmp3lame', '.flac': 'flac', '.opus': 'libopus', '.ogg': 'libvorbis' }[path.extname(file)] || 'aac'
  if (codec === 'aac') args.push('-movflags', 'use_metadata_tags')
  if (path.extname(file) === '.m4b') args.push('-f', 'mp4')
  args.push('-c:a', codec, ...(codec === 'flac' || codec === 'libvorbis' ? [] : ['-b:a', `${kbps}k`]), file)
  ff(...args)
}
function zip(file, files) { // files: {name: content|path}
  const d = '/tmp/cmp/zipdir'; fs.rmSync(d, { recursive: true, force: true }); fs.mkdirSync(d)
  const names = []
  for (const [name, c] of Object.entries(files)) { fs.mkdirSync(path.dirname(path.join(d, name)), { recursive: true }); typeof c === 'string' && c.startsWith('@') ? fs.copyFileSync(path.join(T, c.slice(1)), path.join(d, name)) : fs.writeFileSync(path.join(d, name), c); names.push(name) }
  const out = path.join(T, file); fs.mkdirSync(path.dirname(out), { recursive: true }); execFileSync('zip', ['-q', '-X', out, ...names], { cwd: d })
}
fs.rmSync('/tmp/cmp/template', { recursive: true, force: true }); fs.mkdirSync(T, { recursive: true })
jpg('pics/a.jpg', 'red'); jpg('pics/b.jpg', 'blue', '500x500'); jpg('pics/c.png', 'green'); jpg('pics/d.jpg', 'yellow', '1200x1200')
const B = 'books/', B2 = 'books2/'
// Series, folder with narrator, tags, cover in the file
for (const t of [1, 2, 3]) audio(`${B}Ann Author/Great Saga/Vol. 1 - 2001 - The First Book - A Subtitle {Nora Narrator; Ned Reader}/0${t}.mp3`, 20 + t, { album: 'The First Book', artist: 'Ann Author, Carl Co', album_artist: 'Ann Author', composer: 'Nora Narrator', genre: 'Fantasy/Adventure', date: '2001', comment: 'A comment about <b>the book</b>', track: `${t}/3`, title: `Part ${t}`, publisher: 'Pub House', series: 'Great Saga', 'series-part': '1', asin: 'B00TEST001', isbn: '9781234567897', language: 'English' }, { cover: 'pics/a.jpg' })
w(`${B}Ann Author/Great Saga/Vol. 1 - 2001 - The First Book - A Subtitle {Nora Narrator; Ned Reader}/desc.txt`, 'Text from desc.txt\nsecond line')
w(`${B}Ann Author/Great Saga/Vol. 1 - 2001 - The First Book - A Subtitle {Nora Narrator; Ned Reader}/reader.txt`, 'Reader From File')
audio(`${B}Ann Author/Great Saga/2 - The Second Book/The Second Book.m4b`, 120, { album: 'The Second Book', artist: 'Ann Author', composer: 'Nora Narrator', genre: 'Fantasy; Drama', date: '2003-04-05', description: 'Description in the file' }, { step: 30 })
fs.copyFileSync(`${T}/pics/b.jpg`, `${T}/${B}Ann Author/Great Saga/2 - The Second Book/cover.jpg`)
w(`${B}Ann Author/Great Saga/2 - The Second Book/metadata.opf`, `<?xml version="1.0" encoding="utf-8"?><package version="2.0" xmlns="http://www.idpf.org/2007/opf"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf"><dc:title>The Second Book &amp; More</dc:title><dc:creator opf:role="aut">Ann Author</dc:creator><dc:creator opf:role="aut">Dora Dual</dc:creator><dc:creator opf:role="nrt">Nora Narrator</dc:creator><dc:description>&lt;p&gt;OPF &lt;i&gt;description&lt;/i&gt;&lt;/p&gt;</dc:description><dc:publisher>OPF Pub</dc:publisher><dc:date>2003-04-05T00:00:00+00:00</dc:date><dc:language>en</dc:language><dc:subject>Fantasy</dc:subject><dc:subject>Epic</dc:subject><dc:identifier opf:scheme="ISBN">9780000000002</dc:identifier><dc:identifier opf:scheme="ASIN">B00TEST002</dc:identifier><dc:tag>mytag</dc:tag><meta name="calibre:series" content="Great Saga"/><meta name="calibre:series_index" content="2"/></metadata></package>`)
for (const cd of [1, 2]) for (const t of [1, 2]) audio(`${B}Bob Writer & Ann Author/Discs Book/CD ${cd}/${t} track.mp3`, 10 + cd + t, { album: 'Discs Book', artist: 'Bob Writer & Ann Author', disc: `${cd}/2`, track: `${t}`, title: `Chapter ${(cd - 1) * 2 + t}`, genre: 'Horror' })
zip('pics/epub.epub', { mimetype: 'application/epub+zip', 'META-INF/container.xml': '<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>', 'OEBPS/content.opf': '<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>The Epub Title</dc:title><dc:creator id="c1">Eve Epub</dc:creator><dc:language>de</dc:language><dc:publisher>E House</dc:publisher><dc:description>About an epub</dc:description><dc:identifier>urn:isbn:9783161484100</dc:identifier><meta name="cover" content="cov"/></metadata><manifest><item id="cov" href="images/cover.jpg" media-type="image/jpeg"/><item id="p1" href="p1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="p1"/></spine></package>', 'OEBPS/images/cover.jpg': '@pics/b.jpg', 'OEBPS/p1.xhtml': '<html xmlns="http://www.w3.org/1999/xhtml"><body><p>Hi</p></body></html>' })
for (const f of [`${B}Only Ebook/My Ebook.epub`, `${B}Bob Writer & Ann Author/Discs Book/extra.epub`, `${B}Two Ebooks/one.epub`, `${B}Two Ebooks/two.epub`]) { fs.mkdirSync(path.dirname(path.join(T, f)), { recursive: true }); fs.copyFileSync(`${T}/pics/epub.epub`, `${T}/${f}`) }
zip(`${B}Comics/Comic 1.cbz`, { 'page01.jpg': '@pics/a.jpg', 'page02.jpg': '@pics/b.jpg', 'ComicInfo.xml': '<?xml version="1.0"?><ComicInfo><Title>Comic Title</Title><Series>Comic Series</Series><Number>4</Number><Writer>Will Writer, Wanda Writer</Writer><Publisher>Comic House</Publisher><Year>1999</Year><Month>5</Month><Summary>A comic</Summary><Genre>Comedy, Action</Genre><LanguageISO>en</LanguageISO></ComicInfo>' })
w(`${B}Paper/PDF Book/doc.pdf`, '%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 144]>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF')
audio(`${B}Loose Book.m4b`, 40, { album: 'Loose Book', artist: 'Zed Last' }, { step: 20 })
audio(`${B}Meta Json/a.mp3`, 15, { album: 'wrong title' })
w(`${B}Meta Json/metadata.json`, JSON.stringify({ tags: ['json tag', 'mytag'], chapters: [{ id: 0, start: 0, end: 7, title: 'One' }, { id: 1, start: 7, end: 15, title: 'Two' }], title: 'A Json Title', subtitle: 'Json Sub', authors: ['Json Person', 'Ann Author'], narrators: ['Nora Narrator'], series: ['Great Saga #3.5', 'Other Series'], genres: ['Fantasy'], publishedYear: '2010', publishedDate: null, publisher: 'J', description: '<p>json <script>bad()</script>desc</p>', isbn: null, asin: 'B00TEST003', language: 'English', explicit: true, abridged: false }, null, 2))
audio(`${B}Nfo Author/Nfo Book/x.flac`, 12, { ALBUM: 'Nfo Book', ARTIST: 'Nfo Author' })
w(`${B}Nfo Author/Nfo Book/book.nfo`, 'Title: Nfo Title\nAuthor: Nfo Author\nRead By: Nfo Reader\nGenre: Mystery\nPublisher: NP\nSeries Name: Nfo Series\nPosition in Series: 7\nAbridged: No\nRelease: 2012\n\nBook Description\n================\nNfo text\nhere\n')
audio(`${B}Émile Zóla/Ça Va - Und Großes/teil 10.opus`, 11, { title: 'Ten', album: 'Ça Va', artist: 'Émile Zóla' }); audio(`${B}Émile Zóla/Ça Va - Und Großes/teil 2.opus`, 12, { title: 'Two', album: 'Ça Va', artist: 'Émile Zóla' })
audio(`${B}Émile Zóla/The Ogg Book [B00TEST009]/1.ogg`, 13, {}); audio(`${B}Émile Zóla/The Ogg Book [B00TEST009]/2.ogg`, 13, {})
audio(`${B2}Ann Author/A Plain Book/one.m4a`, 30, { title: 'A Plain Book', artist: 'Ann Author', genre: 'Drama' }); audio(`${B2}Ann Author/A Plain Book/two.m4a`, 30, { title: 'A Plain Book 2', artist: 'Ann Author' })
audio(`${B2}Zoë Smith Jr., Mary Ann Jones/An Old Book (1850)/1.mp3`, 25, {})
audio(`${B2}Zed Last/Series X/Book 1 - Xone/x1.mp3`, 14, { genre: 'Drama' }); audio(`${B2}Zed Last/Series X/Book 2 - Xtwo/x2.mp3`, 14, {}); audio(`${B2}Zed Last/Series X/Book 10 - Xten/x3.mp3`, 14, {})
w(`${B2}Ignored/.ignore`, ''); audio(`${B2}Ignored/i.mp3`, 5, {}); w(`${B2}.hidden/x.txt`, 'a'); fs.mkdirSync(`${T}/${B2}Empty Folder`); w(`${B2}Only Text/readme.txt`, 'nothing')
const P = 'podcasts/'
for (const e of [1, 2, 3]) audio(`${P}My Podcast/episode ${e}.mp3`, 15 + e, { album: 'My Podcast', artist: 'Pod Caster', title: `Episode ${e} Title`, genre: 'News', 'podcast-type': 'episodic', comment: `About episode ${e}`, season: '1', episode: String(e), date: `2024-0${e}-02`, TDRL: `2024-0${e}-02T10:00:00`, 'itunes-id': '12345' }, e === 1 ? { cover: 'pics/d.jpg' } : {})
audio(`${P}Second Podcast/zz.mp3`, 9, { title: 'Zz' })
fs.copyFileSync(`${T}/pics/a.jpg`, `${T}/${P}Second Podcast/cover.jpg`)
w('upload/up.mp3', fs.readFileSync(`${T}/${P}Second Podcast/zz.mp3`))
audio('feedfiles/f1.mp3', 21, { title: 'feed one' }); audio('feedfiles/f2.mp3', 22, { title: 'feed two' }); audio('feedfiles/f3.m4a', 23, { title: 'feed three' })
