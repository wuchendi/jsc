const N = 400000
let keep = null
for (let i = 0; i < N; i++) keep = { i, prev: i % 100 === 0 ? null : keep }
console.log(keep.i)
