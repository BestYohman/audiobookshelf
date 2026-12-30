const { expect } = require('chai')
const { compareBooks, mapPosition, chooseChapters, isSecondCopy, normalizeTitle } = require('../../../server/utils/bookUpgrade')

const HOUR = 3600
const book = (values = {}) => ({ title: 'The Long Road', authors: ['Ann Author'], narrators: [], series: [], duration: 10 * HOUR, ...values })

describe('bookUpgrade', () => {
  describe('compareBooks', () => {
    const same = [
      ['the same title and author', {}, {}],
      ['words about the copy', {}, { title: 'Long Road (Unabridged) (2019)' }],
      ['a different bitrate in the title', { title: 'The Long Road [64kbps]' }, { title: 'The Long Road m4b' }],
      ['accents, case and punctuation', { title: "Les Misérables: L'Histoire" }, { title: 'les miserables - lhistoire' }],
      ['initials written another way', { authors: ['J. K. Rowling'] }, { authors: ['J.K. Rowling'] }],
      ['the subtitle in the title', { subtitle: 'A Novel' }, { title: 'The Long Road: A Novel' }],
      ['one of several authors', { authors: ['Ann Author', 'Bob Writer'] }, {}],
      ['the same narrator', { narrators: ['Ned Narrator'] }, { narrators: ['Ned Narrator', 'Nat Narrator'] }],
      ['a complete copy of a book that was cut short', { duration: 3 * HOUR }, {}],
      ['the same ASIN and another title', { asin: 'B00ABC1234' }, { asin: 'b00abc1234', title: 'Long Road, The', authors: ['A. Author'] }],
      ['another ASIN with the same length', { asin: 'B001' }, { asin: 'B002', duration: 10.2 * HOUR }],
      ['a title that is a year', { title: '1984' }, { title: '1984 (1949)' }],
      ['a subtitle in one of them with the same length', { subtitle: 'Roads, Book 1' }, {}],
      ['a language written in two ways', { language: 'English' }, { language: 'en-US' }]
    ]
    same.forEach(([name, a, b]) => {
      it(`accepts ${name}`, () => {
        expect(compareBooks(book(a), book(b))).to.include({ match: true })
      })
    })

    const different = [
      ['another title', {}, { title: 'The Long Road Home' }],
      ['another author', {}, { authors: ['Bob Writer'] }],
      ['a missing author', {}, { authors: [] }],
      ['a missing title', { title: '' }, { title: '' }],
      ['another part in the title', { title: 'Saga: Book 1' }, { title: 'Saga: Book 2' }],
      ['another part in the subtitle', { subtitle: 'Part 1' }, { subtitle: 'Part 2' }],
      ['another number in the series', { series: [{ name: 'Roads', sequence: '1' }] }, { series: [{ name: 'Roads', sequence: '2' }] }],
      ['the same ASIN and another number in the series', { asin: 'B001', series: [{ name: 'Roads', sequence: '1' }] }, { asin: 'B001', series: [{ name: 'Roads', sequence: '2' }] }],
      ['another narrator', { narrators: ['Ned Narrator'] }, { narrators: ['Nat Narrator'] }],
      ['an abridged edition', {}, { abridged: true }],
      ['an abridged edition in the title', {}, { title: 'The Long Road (Abridged)' }],
      ['a dramatized edition', {}, { title: 'The Long Road (Dramatized Adaptation)' }],
      ['a much shorter copy', {}, { duration: 6 * HOUR }],
      ['another ASIN and length', { asin: 'B001' }, { asin: 'B002', duration: 13 * HOUR }],
      ['titles of only numbers', { title: '1984' }, { title: '2001' }],
      ['a subtitle with a number in words', { subtitle: 'Book One' }, { subtitle: 'Book Two' }],
      ['a subtitle in one of them and another length', {}, { subtitle: 'Book Two', duration: 11 * HOUR }],
      ['another language', { language: 'English' }, { language: 'German' }],
      ['another language code', { language: 'en-US' }, { language: 'de' }],
      ['titles in another script', { title: '三体' }, { title: '活着' }]
    ]
    different.forEach(([name, a, b]) => {
      it(`refuses ${name}`, () => {
        expect(compareBooks(book(a), book(b))).to.include({ match: false })
      })
    })

    it('does not reduce a title to nothing', () => {
      expect(normalizeTitle('Audiobook')).to.equal('audiobook')
      expect(normalizeTitle('The')).to.equal('the')
    })
  })

  describe('mapPosition', () => {
    it('keeps the time', () => {
      expect(mapPosition(5000, 36000, 36030)).to.equal(5000)
      expect(mapPosition(5000, 9000, 36000)).to.equal(5000)
    })
    it('stays inside a shorter copy', () => {
      expect(mapPosition(7200, 14400, 7200)).to.equal(3600)
      expect(mapPosition(100, 90, 80)).to.equal(80)
    })
    it('handles missing values', () => {
      expect(mapPosition(null, 100, 100)).to.equal(0)
      expect(mapPosition(50, null, 100)).to.equal(50)
      expect(mapPosition(50, 100, 0)).to.equal(50)
    })
  })

  describe('chooseChapters', () => {
    const chapters = (count, length, title = 'Old') => Array.from({ length: count }, (_, i) => ({ id: i, start: (i * length) / count, end: ((i + 1) * length) / count, title: `${title} ${i + 1}` }))

    it('uses the chapters of the new audio', () => {
      expect(chooseChapters(chapters(3, 1000), chapters(10, 1100, 'New'), 1100)[0].title).to.equal('New 1')
    })
    it('uses more detailed chapters for the same length', () => {
      expect(chooseChapters(chapters(3, 1000), chapters(10, 1000, 'New'), 1000)).to.have.lengthOf(10)
    })
    it('keeps corrected chapters when the audio has the same length', () => {
      expect(chooseChapters(chapters(10, 1000), chapters(10, 1001, 'New'), 1001)[0].title).to.equal('Old 1')
    })
    it('keeps close chapters when the new audio has none, and ends them with the book', () => {
      const result = chooseChapters(chapters(10, 1000), [], 995)
      expect(result).to.have.lengthOf(10)
      expect(result[9].end).to.equal(995)
    })
    it('drops chapters that no longer fit', () => {
      expect(chooseChapters(chapters(10, 1000), [], 1500)).to.deep.equal([])
      expect(chooseChapters(null, null, 1500)).to.deep.equal([])
    })
  })

  describe('isSecondCopy', () => {
    const files = (ext, ...durations) => durations.map((duration) => ({ duration, metadata: { ext } }))

    it('finds the same book in another format', () => {
      expect(isSecondCopy(files('.mp3', 3600, 3600, 3600), files('.m4b', 10805))).to.be.true
    })
    it('does not mistake more parts for a second copy', () => {
      expect(isSecondCopy(files('.mp3', 3600), files('.mp3', 3600))).to.be.false
      expect(isSecondCopy(files('.mp3', 3600, 3600), files('.mp3', 3600))).to.be.false
      expect(isSecondCopy(files('.mp3', 3600, 3600), files('.m4b', 3600))).to.be.false
      expect(isSecondCopy([], files('.m4b', 3600))).to.be.false
    })
  })
})
