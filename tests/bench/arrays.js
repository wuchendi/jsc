const N = 200000
const values = []
for (let i = 0; i < N; i++) values.push((i * 7919) % 100003)
const kept = values.filter((v) => v % 3 === 0).map((v) => v * 2)
kept.sort((a, b) => a - b)
console.log(
  kept.length,
  kept.reduce((a, b) => a + b, 0),
)
