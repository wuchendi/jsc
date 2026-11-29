const words = ['alpha1', 'beta22', 'gamma', 'delta333']
let hits = 0
let total = 0
for (let i = 0; i < 20; i++) {
  const w = words[i % words.length]
  const m = /([a-z]+)(\d*)/.exec(w)
  total = total + m[1].length + m[2].length
  if (/\d$/.test(w)) hits++
}
const g = /a/g
let n = 0
while (g.exec('banana')) n++
console.log(hits, total, n, String(/x+/i))
