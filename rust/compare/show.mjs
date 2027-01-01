import fs from 'node:fs'
const [f, re, n = '1200'] = process.argv.slice(2); const d = JSON.parse(fs.readFileSync(`/tmp/cmp/${f}.json`))
for (const s of d.steps) if (new RegExp(re).test(s.name)) console.log('##', s.name.slice(0, 200), '->', s.status, JSON.stringify(s.headers).slice(0, 300), '\n', (typeof s.body === 'string' ? s.body : JSON.stringify(s.body) || '').slice(0, +n), s.events?.length ? '\n EVENTS ' + JSON.stringify(s.events).slice(0, +n) : '')
