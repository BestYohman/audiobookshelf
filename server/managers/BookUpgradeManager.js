const Path = require('path')
const { Op } = require('sequelize')
const Logger = require('../Logger')
const SocketAuthority = require('../SocketAuthority')
const Database = require('../Database')
const CacheManager = require('./CacheManager')
const RssFeedManager = require('./RssFeedManager')
const ShareManager = require('./ShareManager')
const fs = require('../libs/fsExtra')
const globals = require('../utils/globals')
const { LogLevel } = require('../utils/constants')
const { filePathToPOSIX, recurseFiles, isSameOrSubPath } = require('../utils/fileUtils')
const { compareBooks, mapPosition, chooseChapters, normalizeTitle, normalizeName } = require('../utils/bookUpgrade')

/**
 * @typedef {import('../models/LibraryItem').LibraryItemExpanded} LibraryItemExpanded
 *
 * @typedef BookCandidate
 * @property {string} libraryItemId
 * @property {string} path
 * @property {import('../utils/bookUpgrade').BookIdentity} identity
 */

/** Below this a position is most likely from opening the book to see if it works */
const BARELY_STARTED = 60

/**
 * Keeps a book's library item when its files are replaced by another copy, so listening positions, bookmarks,
 * collections, playlists and edited details stay with the book.
 */
class BookUpgradeManager {
  constructor() {
    /** @type {import('./PlaybackSessionManager')} - set by Server */
    this.playbackSessionManager = null
    /** @type {Promise} - a library scan, the watcher and a person can ask for the same book */
    this.lastReplace = Promise.resolve()
  }

  /**
   * @param {string} libraryItemId
   * @returns {boolean} true if someone is listening to it right now
   */
  isBeingPlayed(libraryItemId) {
    // Players sync every few seconds. Sessions of closed browser tabs stay in the list for much longer.
    const cutoff = Date.now() - 5 * 60 * 1000
    return !!this.playbackSessionManager?.sessions.some((s) => s.libraryItemId === libraryItemId && s.updatedAt > cutoff)
  }

  /**
   * @param {LibraryItemExpanded} libraryItem
   * @returns {import('../utils/bookUpgrade').BookIdentity}
   */
  getIdentity(libraryItem) {
    const book = libraryItem.media
    return {
      title: book.title,
      subtitle: book.subtitle,
      asin: book.asin,
      language: book.language,
      duration: book.duration,
      abridged: book.abridged,
      narrators: book.narrators || [],
      authors: (book.authors || []).map((au) => au.name),
      series: (book.series || []).map((se) => ({ name: se.name, sequence: se.bookSeries?.sequence }))
    }
  }

  /**
   * Books in a library that have audio and are where they should be
   *
   * @param {string} libraryId
   * @returns {Promise<BookCandidate[]>}
   */
  async getAvailableBooks(libraryId) {
    // The file lists are big and not needed to compare books
    const libraryItems = await Database.libraryItemModel.findAll({
      attributes: ['id', 'path', 'mediaId', 'mediaType'],
      where: { libraryId, mediaType: 'book', isMissing: { [Op.not]: true }, isInvalid: { [Op.not]: true } },
      include: {
        model: Database.bookModel,
        attributes: ['id', 'title', 'subtitle', 'asin', 'language', 'duration', 'abridged', 'narrators'],
        include: [
          { model: Database.authorModel, attributes: ['id', 'name'], through: { attributes: [] } },
          { model: Database.seriesModel, attributes: ['id', 'name'], through: { attributes: ['id', 'sequence'] } }
        ]
      }
    })
    return libraryItems.filter((li) => li.media?.duration > 0).map((li) => ({ libraryItemId: li.id, path: li.path, identity: this.getIdentity(li) }))
  }

  /**
   * A drive that is unplugged also makes its books go missing. Those come back by themselves.
   *
   * @param {LibraryItemExpanded} libraryItem
   * @param {Map<string, Promise<boolean>>} reachableFolders results shared between books of the same folder
   * @returns {Promise<boolean>} true if the library folder can be read and the audio of this book is not in it
   */
  async areFilesGone(libraryItem, reachableFolders = new Map()) {
    const folderId = libraryItem.libraryFolderId
    if (!reachableFolders.has(folderId)) {
      const check = async () => {
        const folder = await Database.libraryFolderModel.findByPk(folderId)
        if (!folder) return false
        const entries = await fs.readdir(folder.path).catch(() => [])
        return entries.length > 0
      }
      reachableFolders.set(folderId, check())
    }
    if (!(await reachableFolders.get(folderId))) return false

    if (!(await fs.pathExists(libraryItem.path))) return true
    if (libraryItem.isFile) return false
    const files = await recurseFiles(libraryItem.path)
    return !files.some((f) => globals.SupportedAudioTypes.includes(Path.extname(f.path).slice(1).toLowerCase()))
  }

  /**
   * Find missing books whose replacement is in the same library and connect the two
   *
   * @param {import('../models/Library')} library
   * @param {import('../scanner/LibraryScan')|import('../scanner/ScanLogger')} scanLogger
   * @returns {Promise<number>} number of books that got their files back
   */
  async relinkMissingBooks(library, scanLogger) {
    if (library.mediaType !== 'book' || library.settings?.relinkReplacedBooks === false) return 0

    const missingItems = await Database.libraryItemModel.findAllExpandedWhere({ libraryId: library.id, mediaType: 'book', isMissing: true })
    if (!missingItems.length) return 0

    // The oldest entry of a book is the one that other apps know, so that one always stays
    missingItems.sort((a, b) => a.createdAt - b.createdAt)

    const reachableFolders = new Map()
    const availableBooks = await this.getAvailableBooks(library.id)
    let numRelinked = 0

    for (const missingItem of missingItems) {
      if (!missingItem.media) continue
      // An e-book is not replaced by an audiobook
      if (missingItem.media.ebookFile && !missingItem.media.audioFiles?.length) continue

      const identity = this.getIdentity(missingItem)
      let matches = []
      for (const book of availableBooks) {
        const result = compareBooks(identity, book.identity)
        if (result.match) matches.push({ book, reason: result.reason })
      }
      if (matches.length > 1) {
        const sameAsin = matches.filter((m) => m.reason === 'same ASIN')
        if (sameAsin.length === 1) matches = sameAsin
      }
      if (!matches.length) continue
      if (matches.length > 1) {
        scanLogger.addLog(LogLevel.INFO, `Missing book "${identity.title}" has ${matches.length} possible replacements, so none was chosen: ${matches.map((m) => `"${m.book.path}"`).join(', ')}`)
        continue
      }

      const { book, reason } = matches[0]
      if (this.isBeingPlayed(book.libraryItemId)) {
        scanLogger.addLog(LogLevel.INFO, `Replacement for missing book "${identity.title}" is being played. It will be linked in a later scan`)
        continue
      }
      if (!(await this.areFilesGone(missingItem, reachableFolders))) continue
      if (!(await fs.pathExists(book.path))) continue

      try {
        const oldPath = missingItem.path
        const updatedItem = await this.replace(missingItem.id, book.libraryItemId, scanLogger, true)
        if (!updatedItem) continue
        scanLogger.addLog(LogLevel.INFO, `Book "${identity.title}" was replaced (${reason}): "${oldPath}" => "${updatedItem.path}"`)

        // Another missing entry of the same book now matches this one
        availableBooks.splice(availableBooks.indexOf(book), 1, { libraryItemId: updatedItem.id, path: updatedItem.path, identity: this.getIdentity(updatedItem) })
        numRelinked++
      } catch (error) {
        Logger.error(`[BookUpgradeManager] Failed to link "${identity.title}" to "${book.path}"`, error)
      }
    }

    if (numRelinked) await Database.resetLibraryIssuesFilterData(library.id)
    return numRelinked
  }

  /**
   * Books a person could pick as the replacement of a missing book, most likely ones first
   *
   * @param {LibraryItemExpanded} libraryItem
   * @param {string} [query] words to look for in title, author and path. Without it only similar books are returned
   * @param {number} [limit]
   */
  async findPossibleReplacements(libraryItem, query = '', limit = 20) {
    const wordsOf = (value) => normalizeTitle(value).split(' ').filter(Boolean)
    const wanted = this.getIdentity(libraryItem)
    const wantedWords = wordsOf(wanted.title)
    const wantedAuthors = wanted.authors.map(normalizeName)
    const queryWords = wordsOf(query)

    const results = []
    for (const { libraryItemId, path, identity } of await this.getAvailableBooks(libraryItem.libraryId)) {
      const words = wordsOf(identity.title)
      if (queryWords.length) {
        const text = [...words, ...wordsOf(identity.subtitle), ...identity.authors.flatMap(wordsOf), ...wordsOf(path)].join(' ')
        if (!queryWords.every((w) => text.includes(w))) continue
      }

      const shared = words.filter((w) => wantedWords.includes(w)).length
      let score = words.length && wantedWords.length ? (2 * shared) / (words.length + wantedWords.length) : 0
      if (!queryWords.length && score <= 0.5) continue
      if (identity.authors.some((name) => wantedAuthors.includes(normalizeName(name)))) score += 0.5
      if (compareBooks(wanted, identity).match) score += 1

      results.push({ libraryItemId, path, title: identity.title, subtitle: identity.subtitle, authors: identity.authors, narrators: identity.narrators, duration: identity.duration, score })
    }
    return results.sort((a, b) => b.score - a.score || a.title.localeCompare(b.title)).slice(0, limit)
  }

  /**
   * Make one library item out of a missing book and the item that has its new files
   *
   * @param {string} missingItemId
   * @param {string} replacementItemId the item that has the files
   * @param {import('../scanner/LibraryScan')|import('../scanner/ScanLogger')} [scanLogger]
   * @param {boolean} [keepOldest] keep the item that was added first. Otherwise the missing item stays
   * @returns {Promise<LibraryItemExpanded|null>} the item that stayed
   */
  replace(missingItemId, replacementItemId, scanLogger = null, keepOldest = false) {
    const result = this.lastReplace.then(() => this.runReplace(missingItemId, replacementItemId, scanLogger, keepOldest))
    this.lastReplace = result.catch(() => {})
    return result
  }

  /**
   * @param {string} missingItemId
   * @param {string} replacementItemId
   * @param {import('../scanner/LibraryScan')|import('../scanner/ScanLogger')} [scanLogger]
   * @param {boolean} [keepOldest]
   * @returns {Promise<LibraryItemExpanded|null>}
   */
  async runReplace(missingItemId, replacementItemId, scanLogger, keepOldest) {
    const missingItem = await Database.libraryItemModel.getExpandedById(missingItemId)
    const replacement = await Database.libraryItemModel.getExpandedById(replacementItemId)
    if (!missingItem || !replacement || missingItem.id === replacement.id || !missingItem.isBook || !replacement.isBook || missingItem.libraryId !== replacement.libraryId) return null
    if (!missingItem.isMissing || replacement.isMissing) return null

    // `item` stays and `other` is removed
    const keepReplacement = keepOldest && replacement.createdAt < missingItem.createdAt
    const item = keepReplacement ? replacement : missingItem
    const other = keepReplacement ? missingItem : replacement

    const book = item.media
    const otherBook = other.media
    const coverPath = await this.getCoverAfterReplace(item, other)
    const otherAuthorIds = otherBook.authors.map((au) => au.id)
    const otherSeriesIds = otherBook.series.map((se) => se.id)

    const transaction = await Database.sequelize.transaction()
    let userIds = []
    try {
      userIds = await this.moveUserData(item, other, replacement.media.duration, transaction)

      for (const key of ['libraryFolderId', 'ino', 'path', 'relPath', 'isFile', 'mtime', 'ctime', 'birthtime', 'size', 'libraryFiles', 'lastScan', 'lastScanVersion']) {
        item[key] = replacement[key]
      }
      item.isMissing = false
      item.isInvalid = false
      item.changed('libraryFiles', true)
      await item.save({ transaction })

      if (!keepReplacement) {
        book.chapters = chooseChapters(book.chapters, otherBook.chapters, otherBook.duration)
        book.audioFiles = otherBook.audioFiles
        book.ebookFile = otherBook.ebookFile
        book.duration = otherBook.duration
      }
      book.coverPath = coverPath
      // Details that were matched or edited stay. Only what was empty is filled in.
      for (const key of ['subtitle', 'publishedYear', 'publishedDate', 'publisher', 'description', 'isbn', 'asin', 'language']) {
        if (!book[key] && otherBook[key]) book[key] = otherBook[key]
      }
      for (const key of ['narrators', 'genres', 'tags']) {
        if (!book[key]?.length && otherBook[key]?.length) book[key] = otherBook[key]
      }
      for (const key of ['audioFiles', 'ebookFile', 'chapters']) book.changed(key, true)
      await book.save({ transaction })

      const move = { where: { bookId: otherBook.id }, transaction }
      if (!book.authors.length) await Database.bookAuthorModel.update({ bookId: book.id }, move)
      if (!book.series.length) await Database.bookSeriesModel.update({ bookId: book.id }, move)

      await Database.libraryItemModel.destroy({ where: { id: other.id }, transaction })
      await Database.bookModel.destroy({ where: { id: otherBook.id }, individualHooks: true, transaction })

      await transaction.commit()
    } catch (error) {
      await transaction.rollback()
      throw error
    }

    for (const { mediaItemShare } of ShareManager.openMediaItemShares) {
      if (mediaItemShare.mediaItemId === otherBook.id) mediaItemShare.mediaItemId = book.id
    }
    await RssFeedManager.closeFeedForEntityId(other.id)
    await CacheManager.purgeCoverCache(other.id)
    await CacheManager.purgeCoverCache(item.id)
    if (global.MetadataPath) await fs.remove(Path.join(global.MetadataPath, 'items', other.id))

    const updatedItem = await Database.libraryItemModel.getExpandedById(item.id)
    await updatedItem.saveMetadataFile()

    if (scanLogger) {
      otherAuthorIds.forEach((id) => scanLogger.authorsNumBooksChangedIds.add(id))
      scanLogger.authorsRemovedFromBooks.push(...otherAuthorIds)
      scanLogger.seriesRemovedFromBooks.push(...otherSeriesIds)
    }

    SocketAuthority.libraryEmitter('item_removed', { id: other.id, libraryId: other.libraryId }, other.libraryId)
    SocketAuthority.libraryItemEmitter('item_updated', updatedItem)
    await this.refreshUsers(userIds)
    return updatedItem
  }

  /**
   * The cover may be in the folder that is gone, or in the metadata folder of the item that will be removed
   *
   * @param {LibraryItemExpanded} item
   * @param {LibraryItemExpanded} other
   * @returns {Promise<string|null>}
   */
  async getCoverAfterReplace(item, other) {
    if (item.media.coverPath && (await fs.pathExists(item.media.coverPath))) return item.media.coverPath

    const otherCover = other.media.coverPath
    if (!otherCover || !(await fs.pathExists(otherCover))) return null
    const itemsPath = Path.join(global.MetadataPath, 'items')
    if (!isSameOrSubPath(Path.join(itemsPath, other.id), otherCover)) return otherCover

    const newPath = Path.join(itemsPath, item.id, Path.basename(otherCover))
    await fs.ensureDir(Path.dirname(newPath))
    await fs.copy(otherCover, newPath)
    return filePathToPOSIX(newPath)
  }

  /**
   * Move everything people have on one book to another book
   *
   * @param {LibraryItemExpanded} item the book that stays
   * @param {LibraryItemExpanded} other the book that will be removed
   * @param {number} newDuration length of the audio that the book has from now on
   * @param {import('sequelize').Transaction} transaction
   * @returns {Promise<string[]>} ids of the users that were changed
   */
  async moveUserData(item, other, newDuration, transaction) {
    const bookId = item.media.id
    const otherBookId = other.media.id
    const userIds = new Set()

    // Listening positions
    const progressModel = Database.mediaProgressModel
    const itemProgress = await progressModel.findAll({ where: { mediaItemId: bookId }, transaction })
    const otherProgress = await progressModel.findAll({ where: { mediaItemId: otherBookId }, transaction })
    for (const theirs of otherProgress) {
      userIds.add(theirs.userId)
      const index = itemProgress.findIndex((mp) => mp.userId === theirs.userId)
      const mine = itemProgress[index]
      if (mine && !this.shouldUseSecondProgress(mine, theirs)) {
        await progressModel.destroy({ where: { id: theirs.id }, individualHooks: false, hooks: false, transaction })
        continue
      }
      if (mine) {
        itemProgress.splice(index, 1)
        await progressModel.destroy({ where: { id: mine.id }, individualHooks: false, hooks: false, transaction })
      }
      theirs.extraData = { ...theirs.extraData, libraryItemId: item.id }
      const values = { mediaItemId: bookId, extraData: theirs.extraData }
      if (mine && !theirs.ebookLocation && mine.ebookLocation) {
        values.ebookLocation = mine.ebookLocation
        values.ebookProgress = mine.ebookProgress
      }
      await progressModel.update(values, { where: { id: theirs.id }, silent: true, transaction })
      await this.updateProgressDuration(theirs, newDuration, transaction)
    }
    for (const mine of itemProgress) {
      userIds.add(mine.userId)
      await this.updateProgressDuration(mine, newDuration, transaction)
    }

    // Listening history
    await Database.sequelize.query(`UPDATE playbackSessions SET mediaItemId = :bookId, extraData = json_set(COALESCE(extraData, '{}'), '$.libraryItemId', :itemId) WHERE mediaItemId = :otherBookId AND mediaItemType = 'book'`, {
      replacements: { bookId, otherBookId, itemId: item.id },
      transaction
    })

    // Bookmarks
    const users = await Database.userModel.findAll({ attributes: ['id', 'bookmarks'], transaction })
    for (const user of users) {
      if (!user.bookmarks?.some((bm) => bm.libraryItemId === other.id)) continue
      const bookmarks = user.bookmarks.filter((bm) => bm.libraryItemId !== other.id)
      for (const bookmark of user.bookmarks.filter((bm) => bm.libraryItemId === other.id)) {
        if (bookmarks.some((bm) => bm.libraryItemId === item.id && bm.time === bookmark.time)) continue
        bookmarks.push({ ...bookmark, libraryItemId: item.id })
      }
      await Database.userModel.update({ bookmarks }, { where: { id: user.id }, silent: true, transaction })
      userIds.add(user.id)
    }

    // Playlists and collections
    await this.moveListEntries(Database.playlistMediaItemModel, 'mediaItemId', 'playlistId', bookId, otherBookId, transaction)
    await this.moveListEntries(Database.collectionBookModel, 'bookId', 'collectionId', bookId, otherBookId, transaction)

    // Share links
    await Database.mediaItemShareModel.update({ mediaItemId: bookId }, { where: { mediaItemId: otherBookId, mediaItemType: 'book' }, transaction })

    return [...userIds]
  }

  /**
   * @param {typeof import('sequelize').Model} model
   * @param {string} bookKey
   * @param {string} listKey
   * @param {string} bookId
   * @param {string} otherBookId
   * @param {import('sequelize').Transaction} transaction
   */
  async moveListEntries(model, bookKey, listKey, bookId, otherBookId, transaction) {
    const already = (await model.findAll({ where: { [bookKey]: bookId }, transaction })).map((entry) => entry[listKey])
    for (const entry of await model.findAll({ where: { [bookKey]: otherBookId }, transaction })) {
      if (already.includes(entry[listKey])) {
        await model.destroy({ where: { id: entry.id }, transaction })
      } else {
        await model.update({ [bookKey]: bookId }, { where: { id: entry.id }, transaction })
        already.push(entry[listKey])
      }
    }
  }

  /**
   * Someone can have a position in both copies. The newest one is right, unless that copy was only opened briefly.
   *
   * @param {import('../models/MediaProgress')} first
   * @param {import('../models/MediaProgress')} second
   * @returns {boolean}
   */
  shouldUseSecondProgress(first, second) {
    const barelyStarted = (mp) => !mp.isFinished && (mp.currentTime || 0) < BARELY_STARTED
    if (barelyStarted(second) !== barelyStarted(first)) return barelyStarted(first)
    return second.updatedAt > first.updatedAt
  }

  /**
   * The date of the position is kept, so that an app that was listening offline can still send a newer one.
   * While files are still being copied the book is shorter than it will be. A position that did not fit is
   * remembered, and used again when it does.
   *
   * @param {import('../models/MediaProgress')} mediaProgress
   * @param {number} newDuration
   * @param {import('sequelize').Transaction} [transaction]
   * @returns {Promise<boolean>} true if something changed
   */
  async updateProgressDuration(mediaProgress, newDuration, transaction = null) {
    if (!(newDuration > 0) || Math.abs((mediaProgress.duration || 0) - newDuration) < 0.5) return false
    const { positionBefore, ...extraData } = mediaProgress.extraData || {}
    const hasListenedSince = !positionBefore || Math.abs(mediaProgress.currentTime - positionBefore.movedTo) > 1
    const position = hasListenedSince ? { currentTime: mediaProgress.currentTime || 0, duration: mediaProgress.duration } : positionBefore
    const currentTime = mapPosition(position.currentTime, position.duration, newDuration)
    if (currentTime !== position.currentTime) {
      extraData.positionBefore = { currentTime: position.currentTime, duration: position.duration, movedTo: currentTime }
    }
    extraData.progress = mediaProgress.isFinished ? 1 : Math.min(1, currentTime / newDuration)
    await Database.mediaProgressModel.update({ duration: newDuration, currentTime, extraData }, { where: { id: mediaProgress.id }, silent: true, transaction })
    return true
  }

  /**
   * Called after the audio files of a book changed in its own folder
   *
   * @param {string} bookId
   * @param {number} newDuration
   */
  async updateProgressForBook(bookId, newDuration) {
    if (!(newDuration > 0)) return // Between removing the old copy and adding the new one
    const userIds = []
    for (const mediaProgress of await Database.mediaProgressModel.findAll({ where: { mediaItemId: bookId } })) {
      if (await this.updateProgressDuration(mediaProgress, newDuration)) userIds.push(mediaProgress.userId)
    }
    await this.refreshUsers(userIds)
  }

  /**
   * Users are kept in memory with their positions and bookmarks
   *
   * @param {string[]} userIds
   */
  async refreshUsers(userIds) {
    for (const userId of new Set(userIds)) {
      const user = await Database.userModel.refreshCachedUserData(userId)
      if (user) SocketAuthority.clientEmitter(userId, 'user_updated', user.toOldJSONForBrowser())
    }
  }
}
module.exports = new BookUpgradeManager()
