/**
 * Decisions used when the files of a book are replaced by another copy (an "upgrade").
 * Nothing in here touches the database or the disk.
 */

/** Words that describe a copy, not the book. "Abridged" is deliberately not one of them. */
const COPY_WORDS = /\b(unabridged|audiobook|audio book|retail|m4b|m4a|mp3|flac|aac|opus|\d{2,3} ?kbps)\b/g

/**
 * @param {string} value
 * @returns {string} lower case words separated by single spaces
 */
function normalize(value) {
  return String(value || '')
    .normalize('NFKD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase()
    .replace(/['’`]/g, '')
    .replace(/&/g, ' and ')
    .replace(/[^\p{L}\p{N}]+/gu, ' ')
    .trim()
}

/**
 * @param {string} title
 * @returns {string}
 */
function normalizeTitle(title) {
  // A year in brackets belongs to the copy. A bare number can be the title ("1984").
  const withoutYear = String(title || '').replace(/[([{]\s*(19|20)\d{2}\s*[)\]}]/g, ' ')
  const words = normalize(withoutYear).replace(COPY_WORDS, ' ').replace(/\s+/g, ' ').trim()
  return words.replace(/^(the|a|an) (?=.)/, '') || normalize(title)
}

/**
 * Names are compared without spaces so that "J. K. Rowling" and "J.K. Rowling" are the same person.
 *
 * @param {string} name
 * @returns {string}
 */
function normalizeName(name) {
  return normalize(name).replace(/ /g, '')
}

const intersects = (a, b) => a.some((value) => b.includes(value))
const numbersIn = (value) => (normalize(value).match(/\d+/g) || []).map(Number).sort((a, b) => a - b).join(',')
/** Languages are written as a name or as a code. Only two values of the same kind can be compared. */
function isOtherLanguage(a, b) {
  const [first, second] = [a, b].map((value) => normalize(value).split(' ')[0])
  if (!first || !second || first.length <= 3 !== second.length <= 3) return false
  return first !== second && !(first.length <= 3 && first.slice(0, 2) === second.slice(0, 2))
}
const cleanId = (value) => String(value || '').replace(/[^0-9a-z]/gi, '').toUpperCase()

/**
 * @typedef BookIdentity
 * @property {string} title
 * @property {string} [subtitle]
 * @property {string} [asin]
 * @property {string} [language]
 * @property {number} [duration] seconds
 * @property {boolean} [abridged]
 * @property {string[]} [authors]
 * @property {string[]} [narrators]
 * @property {{name:string, sequence:string}[]} [series]
 */

/**
 * Whether `found` is another copy of `missing`. Used without anyone checking the answer, so any doubt means no.
 *
 * @param {BookIdentity} missing
 * @param {BookIdentity} found
 * @returns {{match:boolean, reason:string}}
 */
function compareBooks(missing, found) {
  const no = (reason) => ({ match: false, reason })

  const missingAuthors = (missing.authors || []).map(normalizeName).filter(Boolean)
  const foundAuthors = (found.authors || []).map(normalizeName).filter(Boolean)
  const missingAsin = cleanId(missing.asin)
  const foundAsin = cleanId(found.asin)
  const sameAsin = !!missingAsin && missingAsin === foundAsin

  const missingFull = normalizeTitle([missing.title, missing.subtitle].filter(Boolean).join(' '))
  const foundFull = normalizeTitle([found.title, found.subtitle].filter(Boolean).join(' '))
  const sameTitle = normalizeTitle(missing.title) === normalizeTitle(found.title) || missingFull === foundFull
  if (!missing.title || !found.title) return no('no title')
  if (!sameAsin && !sameTitle) return no('different title')
  if (!sameAsin && !intersects(missingAuthors, foundAuthors)) return no('different author')

  // "Title: Book 1" and "Title: Book 2" share a title and an author
  const missingNumbers = numbersIn(missingFull)
  const foundNumbers = numbersIn(foundFull)
  if (missingNumbers && foundNumbers && missingNumbers !== foundNumbers) return no('different number in the title')

  for (const series of missing.series || []) {
    const other = (found.series || []).find((s) => normalizeTitle(s.name) === normalizeTitle(series.name))
    if (other?.sequence && series.sequence && normalize(other.sequence) !== normalize(series.sequence)) return no('different number in the series')
  }

  if (sameAsin) return { match: true, reason: 'same ASIN' }

  if (isOtherLanguage(missing.language, found.language)) return no('different language')
  if (!!missing.abridged !== !!found.abridged) return no('abridged and unabridged')

  const missingNarrators = (missing.narrators || []).map(normalizeName).filter(Boolean)
  const foundNarrators = (found.narrators || []).map(normalizeName).filter(Boolean)
  const sameNarrator = intersects(missingNarrators, foundNarrators)
  if (missingNarrators.length && foundNarrators.length && !sameNarrator) return no('different narrator')

  // "Book One" and "Book Two" can also be in the subtitle. Many sources leave the subtitle out.
  const missingSubtitle = normalizeTitle(missing.subtitle)
  const foundSubtitle = normalizeTitle(found.subtitle)
  const hasOtherSubtitle = missingFull !== foundFull && missingSubtitle !== foundSubtitle
  if (hasOtherSubtitle && missingSubtitle && foundSubtitle) return no('different subtitle')

  if (missing.duration > 0 && found.duration > 0) {
    // An upgrade can complete a book that was cut short, but much less audio is a different edition or a bad copy
    if (found.duration < missing.duration * 0.8) return no('much shorter')
    const closeInLength = Math.abs(found.duration - missing.duration) <= missing.duration * 0.05
    if (missingAsin && foundAsin && !sameNarrator && !closeInLength) return no('different ASIN and length')
    if (hasOtherSubtitle && !closeInLength) return no('subtitle in one of them and different length')
  } else if (hasOtherSubtitle) {
    return no('subtitle in one of them and unknown length')
  }

  return { match: true, reason: 'same title and author' }
}

/**
 * Where to resume in the new copy. Copies of the same recording run at the same speed, so the time itself is kept.
 *
 * @param {number} currentTime
 * @param {number} oldDuration
 * @param {number} newDuration
 * @returns {number}
 */
function mapPosition(currentTime, oldDuration, newDuration) {
  if (!currentTime || currentTime < 0) return 0
  if (!(newDuration > 0) || currentTime < newDuration) return currentTime
  // The new copy ends before that time
  if (oldDuration > currentTime) return (currentTime / oldDuration) * newDuration
  return newDuration
}

/**
 * Chapters for a book whose audio was replaced. Chapter times belong to the audio, so the ones saved
 * for the old copy are only kept when they still fit.
 *
 * @param {{start:number, end:number, title:string}[]} saved chapters of the old copy
 * @param {{start:number, end:number, title:string}[]} fromAudio chapters found in the new audio files
 * @param {number} duration length of the new copy
 * @returns {{id:number, start:number, end:number, title:string}[]}
 */
function chooseChapters(saved, fromAudio, duration) {
  saved = saved || []
  fromAudio = fromAudio || []
  const savedEnd = saved.length ? saved[saved.length - 1].end : 0
  const lengthDifference = Math.abs(savedEnd - duration)

  // Same audio in better quality: the saved chapters may have been corrected by hand
  const savedFits = saved.length > 0 && lengthDifference <= 2 && fromAudio.length <= saved.length
  if (!savedFits && fromAudio.length) return fromAudio

  const savedIsClose = saved.length > 0 && lengthDifference <= Math.max(2, duration * 0.01)
  if (!savedFits && !savedIsClose) return []

  const kept = saved.filter((c) => c.start < duration)
  return kept.map((c, i) => ({ ...c, id: i, end: i === kept.length - 1 ? duration : Math.min(c.end, duration) }))
}

/**
 * While a book is upgraded in place both copies can be in its folder, which would play the book twice.
 * Only the clear case is handled: new files of another type that hold the same amount of audio.
 *
 * @param {import('../models/Book').AudioFileObject[]} before audio files the book already had
 * @param {import('../models/Book').AudioFileObject[]} added audio files that are new
 * @returns {boolean} true if `added` is another copy of `before`
 */
function isSecondCopy(before, added) {
  if (!before.length || !added.length) return false
  const extOf = (af) => (af.metadata.ext || '').toLowerCase()
  const extsBefore = before.map(extOf)
  if (added.some((af) => extsBefore.includes(extOf(af)))) return false

  const total = (files) => files.reduce((sum, af) => sum + (Number(af.duration) || 0), 0)
  const lengthBefore = total(before)
  const lengthAdded = total(added)
  return lengthBefore > 0 && lengthAdded > 0 && Math.abs(lengthAdded - lengthBefore) <= Math.max(5, lengthBefore * 0.02)
}

module.exports = {
  normalizeTitle,
  normalizeName,
  compareBooks,
  mapPosition,
  chooseChapters,
  isSecondCopy
}
