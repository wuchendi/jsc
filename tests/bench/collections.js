const N = 200000
const counts = new Map()
const seen = new Set()
for (let i = 0; i < N; i++) {
  const key = `k${i % (N / 4)}`
  counts.set(key, (counts.get(key) ?? 0) + 1)
  seen.add(i)
}
console.log(counts.size, seen.size)
