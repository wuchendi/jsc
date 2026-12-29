const N = 10000
const table = {}
for (let i = 0; i < N; i++) table[`p${i}`] = i
console.log(Object.keys(table).length)
