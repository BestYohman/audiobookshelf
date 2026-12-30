import fs from 'node:fs'
import path from 'node:path'

export default (ctx) => {
  const { F, G, stash, makeAudio, scan, settle } = ctx
  const join = path.join

  /** Three mp3 parts, 40 seconds each, no chapters of their own. */
  const mp3s = (dir, title, author) => {
    for (let i = 1; i <= 3; i++) makeAudio(join(dir, `${title.replace(':', '')} - 0${i}.mp3`), 40, { kbps: 32, title, author, track: i })
  }
  const one = (after, book, { duration, chapters, at, tracks = 1 }) => {
    const p = []
    if (after.length !== 1) p.push(`${after.length} entries instead of 1`)
    const a = after.find((x) => x.id === book.id.slice(0, 8))
    if (!a) return [...p, 'the original entry is gone']
    if (a.missing) p.push('original entry shows as missing')
    if (a.tracks.length !== tracks) p.push(`${a.tracks.length} tracks instead of ${tracks}`)
    if (Math.abs(a.duration - duration) > 2) p.push(`length ${a.duration} instead of ${duration}`)
    if (chapters !== undefined && !a.chapters.startsWith(`${chapters} `)) p.push(`chapters ${a.chapters}, expected ${chapters}`)
    if (at !== undefined && !a.progress.startsWith(`${at}s of ${duration}s`)) p.push(`listening position ${a.progress}, expected ${at}s of ${duration}s`)
    if (a.description !== 'my own description') p.push(`description became ${a.description}`)
    return p
  }

  return {
    newFormat: {
      about: 'mp3 parts swapped for one m4b in the same folder (what Listenarr does)',
      title: 'Alpha Book',
      at: 60,
      setup: () => mp3s(join(F, 'Ann Author/Alpha Book'), 'Alpha Book', 'Ann Author'),
      run: async () => {
        const dir = join(F, 'Ann Author/Alpha Book')
        makeAudio(join(stash, 'Alpha Book.m4b'), 122, { kbps: 128, title: 'Alpha Book', author: 'Ann Author', step: 20, chapterPrefix: 'New' })
        for (const f of fs.readdirSync(dir)) fs.renameSync(join(dir, f), join(dir, `.listenarr-upgrade-${f}.bak`))
        fs.renameSync(join(stash, 'Alpha Book.m4b'), join(dir, 'Alpha Book.m4b'))
        for (const f of fs.readdirSync(dir)) if (f.endsWith('.bak')) fs.rmSync(join(dir, f))
        await settle()
      },
      check: (a, b) => one(a, b, { duration: 122, chapters: 7, at: 60 })
    },
    sameName: {
      about: 'm4b replaced by a better m4b with exactly the same name',
      title: 'Beta Book',
      setup: () => makeAudio(join(F, 'Ann Author/Beta Book/Beta Book.m4b'), 120, { kbps: 32, title: 'Beta Book', author: 'Ann Author', step: 30, chapterPrefix: 'Old' }),
      run: async () => {
        const file = join(F, 'Ann Author/Beta Book/Beta Book.m4b')
        makeAudio(join(stash, 'Beta Book.m4b'), 132, { kbps: 128, title: 'Beta Book', author: 'Ann Author', step: 20, chapterPrefix: 'New' })
        fs.renameSync(join(stash, 'Beta Book.m4b'), file)
        await settle()
      },
      check: (a, b) => one(a, b, { duration: 132, chapters: 7, at: 60 })
    },
    overwritten: {
      about: 'm4b overwritten in place by copying over it',
      title: 'Gamma Book',
      setup: () => makeAudio(join(F, 'Ann Author/Gamma Book/Gamma Book.m4b'), 120, { kbps: 32, title: 'Gamma Book', author: 'Ann Author', step: 30, chapterPrefix: 'Old' }),
      run: async () => {
        const file = join(F, 'Ann Author/Gamma Book/Gamma Book.m4b')
        makeAudio(join(stash, 'Gamma Book.m4b'), 120, { kbps: 128, title: 'Gamma Book', author: 'Ann Author', step: 20, chapterPrefix: 'New' })
        fs.writeFileSync(file, fs.readFileSync(join(stash, 'Gamma Book.m4b')))
        await settle()
      },
      check: (a, b) => {
        const p = one(a, b, { duration: 120, chapters: 6, at: 60 })
        if (!/ 1[0-4]\d?kbps| [6-9]\dkbps/.test(a[0]?.tracks[0] || '')) p.push(`still shows the old quality: ${a[0]?.tracks[0]}`)
        return p
      }
    },
    newFolder: {
      about: 'better copy arrives in a differently named folder, old folder deleted',
      title: 'Delta Book',
      setup: () => mp3s(join(F, 'Ann Author/Delta Book'), 'Delta Book', 'Ann Author'),
      run: async () => {
        makeAudio(join(F, 'Ann Author/Delta Book (2019) [Unabridged]/Delta Book.m4b'), 122, { kbps: 128, title: 'Delta Book', author: 'Ann Author', step: 20, chapterPrefix: 'New' })
        fs.rmSync(join(F, 'Ann Author/Delta Book'), { recursive: true })
        await settle()
      },
      check: (a, b) => one(a, b, { duration: 122, chapters: 7, at: 60 })
    },
    otherDrive: {
      about: 'better copy arrives on the other drive, old folder deleted later',
      title: 'Epsilon Book',
      setup: () => mp3s(join(F, 'Ann Author/Epsilon Book'), 'Epsilon Book', 'Ann Author'),
      run: async () => {
        makeAudio(join(G, 'Ann Author/Epsilon Book/Epsilon Book.m4b'), 122, { kbps: 128, title: 'Epsilon Book', author: 'Ann Author', step: 20, chapterPrefix: 'New' })
        await settle()
        fs.rmSync(join(F, 'Ann Author/Epsilon Book'), { recursive: true })
        await settle()
      },
      check: (a, b) => one(a, b, { duration: 122, chapters: 7, at: 60 })
    },
    deletedFirst: {
      about: 'old folder deleted, scan runs, better copy arrives afterwards somewhere else',
      title: 'Zeta Book',
      setup: () => mp3s(join(F, 'Ann Author/Zeta Book'), 'Zeta Book', 'Ann Author'),
      run: async () => {
        fs.rmSync(join(F, 'Ann Author/Zeta Book'), { recursive: true })
        await settle()
        makeAudio(join(G, 'Ann Author/Zeta Book Complete/Zeta Book.m4b'), 122, { kbps: 128, title: 'Zeta Book', author: 'Ann Author', step: 20, chapterPrefix: 'New' })
        await settle()
        await scan()
      },
      check: (a, b) => one(a, b, { duration: 122, chapters: 7, at: 60 })
    },
    singleFile: {
      about: 'book that is one file directly in the library folder, replaced under the same name',
      title: 'Eta Book',
      setup: () => makeAudio(join(F, 'Eta Book.m4b'), 120, { kbps: 32, title: 'Eta Book', author: 'Eve Author', step: 30, chapterPrefix: 'Old' }),
      run: async () => {
        makeAudio(join(stash, 'Eta Book.m4b'), 122, { kbps: 128, title: 'Eta Book', author: 'Eve Author', step: 20, chapterPrefix: 'New' })
        fs.renameSync(join(stash, 'Eta Book.m4b'), join(F, 'Eta Book.m4b'))
        await settle()
      },
      check: (a, b) => one(a, b, { duration: 122, chapters: 7, at: 60 })
    },
    bothCopies: {
      about: 'new m4b sits beside the old mp3s for a while before they are deleted',
      title: 'Theta Book',
      setup: () => mp3s(join(F, 'Tom Author/Theta Book'), 'Theta Book', 'Tom Author'),
      run: async (book) => {
        const dir = join(F, 'Tom Author/Theta Book')
        makeAudio(join(stash, 'Theta Book.m4b'), 122, { kbps: 128, title: 'Theta Book', author: 'Tom Author', step: 20, chapterPrefix: 'New' })
        fs.renameSync(join(stash, 'Theta Book.m4b'), join(dir, 'Theta Book.m4b'))
        await settle()
        const during = await ctx.describe('Theta Book')
        ctx.during = one(during, book, { duration: 122, chapters: 7, at: 60 })
        for (const f of fs.readdirSync(dir)) if (f.endsWith('.mp3')) fs.rmSync(join(dir, f))
        await settle()
      },
      check: (a, b) => [...ctx.during.map((p) => `while both were there: ${p}`), ...one(a, b, { duration: 122, chapters: 7, at: 60 })]
    },
    nextInSeries: {
      about: 'book 1 is deleted and book 2 of the same series arrives (must stay separate)',
      title: 'Iota Saga',
      setup: () => mp3s(join(F, 'Ida Author/Iota Saga Book 1'), 'Iota Saga: Book 1', 'Ida Author'),
      run: async () => {
        makeAudio(join(F, 'Ida Author/Iota Saga Book 2/Iota.m4b'), 122, { kbps: 128, title: 'Iota Saga: Book 2', author: 'Ida Author', step: 20 })
        fs.rmSync(join(F, 'Ida Author/Iota Saga Book 1'), { recursive: true })
        await settle()
        await scan()
      },
      check: (a) => (a.length === 2 && a.filter((x) => x.missing).length === 1 ? [] : [`expected 2 separate books: ${JSON.stringify(a)}`])
    },
    slowCopy: {
      about: 'six mp3s replaced by six others that arrive slowly, position near the end',
      title: 'Sigma Book',
      at: 200,
      setup: () => { for (let i = 1; i <= 6; i++) makeAudio(join(F, `Sam Author/Sigma Book/old ${i}.mp3`), 40, { kbps: 32, title: 'Sigma Book', author: 'Sam Author', track: i }) },
      run: async () => {
        const dir = join(F, 'Sam Author/Sigma Book')
        for (const f of fs.readdirSync(dir)) fs.rmSync(join(dir, f))
        await settle()
        for (let i = 1; i <= 6; i++) {
          makeAudio(join(stash, `Part ${i}.mp3`), 41, { kbps: 128, title: 'Sigma Book', author: 'Sam Author', track: i })
          fs.renameSync(join(stash, `Part ${i}.mp3`), join(dir, `Part ${i}.mp3`))
          if (i % 2 === 0) await settle()
        }
      },
      check: (a, b) => one(a, b, { duration: 246, chapters: 6, at: 200, tracks: 6 })
    },
    twoCandidates: {
      about: 'two possible replacements (must not guess), then one is picked by hand',
      title: 'Kappa Book',
      setup: () => {
        mp3s(join(F, 'Kim Author/Kappa Book'), 'Kappa Book', 'Kim Author')
        makeAudio(join(F, 'Kim Author/Kappa Book copy A/k.m4b'), 122, { title: 'Kappa Book', author: 'Kim Author', step: 20 })
        makeAudio(join(G, 'Kim Author/Kappa Book copy B/k.m4b'), 124, { title: 'Kappa Book', author: 'Kim Author', step: 20 })
      },
      pick: (books) => books.find((b) => b.relPath.endsWith('Kappa Book')),
      run: async (book) => {
        fs.rmSync(join(F, 'Kim Author/Kappa Book'), { recursive: true })
        await settle()
        ctx.before = await ctx.describe('Kappa Book')
        const { replacements } = await ctx.api('GET', `/api/items/${book.id}/replacements`)
        ctx.offered = replacements.map((r) => r.path.split('/').pop())
        const pick = replacements.find((r) => r.path.endsWith('copy B'))
        await ctx.api('POST', `/api/items/${book.id}/replacement`, { libraryItemId: pick.libraryItemId })
        await scan()
      },
      check: (a, b) => {
        const p = []
        if (ctx.before.length !== 3 || !ctx.before.find((x) => x.id === b.id.slice(0, 8)).missing) p.push('it guessed')
        if (ctx.offered.slice().sort().join() !== 'Kappa Book copy A,Kappa Book copy B') p.push(`offered ${ctx.offered}`)
        return [...p, ...one(a.filter((x) => x.id === b.id.slice(0, 8)), b, { duration: 124, chapters: 7, at: 60 }), ...(a.length === 2 ? [] : [`${a.length} entries, expected 2`])]
      }
    },
    driveOffline: {
      about: 'the G drive disappears while F has another copy (must wait for the drive)',
      title: 'Lambda Book',
      setup: () => {
        mp3s(join(G, 'Lee Author/Lambda Book'), 'Lambda Book', 'Lee Author')
        makeAudio(join(F, 'Lee Author/Lambda Book other/l.m4b'), 122, { title: 'Lambda Book', author: 'Lee Author', step: 20 })
      },
      pick: (books) => books.find((b) => b.relPath.endsWith('Lambda Book')),
      run: async () => {
        fs.renameSync(G, G + ' offline')
        fs.mkdirSync(G)
        await scan()
        ctx.before = await ctx.describe('Lambda Book')
        fs.rmdirSync(G)
        await scan()
        ctx.before.push(...(await ctx.describe('Lambda Book')))
        fs.renameSync(G + ' offline', G)
        await scan()
      },
      check: (a, b) => {
        const p = []
        if (ctx.before.length !== 4) p.push('books were linked while the drive was gone')
        if (a.length !== 2) p.push(`${a.length} entries, expected 2`)
        return [...p, ...one(a.filter((x) => x.id === b.id.slice(0, 8)), b, { duration: 120, at: 60, tracks: 3 })]
      }
    },
    userData: {
      about: 'bookmarks, playlist, collection and a second listener come along to the new copy',
      title: 'Mu Book',
      setup: () => mp3s(join(F, 'Max Author/Mu Book'), 'Mu Book', 'Max Author'),
      run: async (book) => {
        const { api } = ctx
        const lib = ctx.library.id
        await api('POST', `/api/me/item/${book.id}/bookmark`, { time: 30, title: 'old mark' })
        const { user } = await api('POST', '/api/users', { username: 'wife', password: 'pw', type: 'user', isActive: true, permissions: { accessAllLibraries: true, accessAllTags: true, download: true } })
        const collection = await api('POST', '/api/collections', { libraryId: lib, name: 'Favorites', books: [book.id] })
        const playlist = await api('POST', '/api/playlists', { libraryId: lib, name: 'Queue', items: [{ libraryItemId: book.id }] })
        makeAudio(join(G, 'Max Author/Mu Book HQ/Mu.m4b'), 122, { kbps: 128, title: 'Mu Book', author: 'Max Author', step: 20, chapterPrefix: 'New' })
        await settle()
        const fresh = (await ctx.findBook('Mu Book')).find((b) => b.id !== book.id)
        // The second listener only ever used the new copy. Root opened the new copy for a moment.
        await ctx.as('wife', 'pw', () => api('PATCH', `/api/me/progress/${fresh.id}`, { currentTime: 90, duration: 122 }))
        await api('PATCH', `/api/me/progress/${fresh.id}`, { currentTime: 4, duration: 122 })
        await api('POST', `/api/me/item/${fresh.id}/bookmark`, { time: 45, title: 'new mark' })
        fs.rmSync(join(F, 'Max Author/Mu Book'), { recursive: true })
        await settle()
        const me = await api('GET', '/api/me')
        ctx.data = {
          marks: me.bookmarks.filter((b) => b.libraryItemId === book.id).map((b) => b.title).sort().join(),
          strayMarks: me.bookmarks.filter((b) => b.libraryItemId === fresh.id).length,
          strayProgress: me.mediaProgress.filter((p) => p.libraryItemId === fresh.id).length,
          wife: await ctx.as('wife', 'pw', () => api('GET', `/api/me/progress/${book.id}`)).then((p) => Math.round(p.currentTime)),
          collection: (await api('GET', `/api/collections/${collection.id}`)).books.map((b) => b.id === book.id).join(),
          playlist: (await api('GET', `/api/playlists/${playlist.id}`)).items.map((i) => i.libraryItemId === book.id).join()
        }
      },
      check: (a, b) => {
        const want = { marks: 'new mark,old mark', strayMarks: 0, strayProgress: 0, wife: 90, collection: 'true', playlist: 'true' }
        const p = Object.keys(want).filter((k) => want[k] !== ctx.data[k]).map((k) => `${k}: ${ctx.data[k]}, expected ${want[k]}`)
        return [...p, ...one(a, b, { duration: 122, chapters: 7, at: 60 })]
      }
    }
  }
}
