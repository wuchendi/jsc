const N = 4000000
let x = 0
for (let i = 1; i <= N; i++) x += Math.sqrt(i) / (i + 1)
console.log(x.toFixed(6))
