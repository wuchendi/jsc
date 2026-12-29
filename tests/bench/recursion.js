const N = 300
function depth(n) {
  return n === 0 ? 0 : 1 + depth(n - 1)
}
let sum = 0
for (let i = 0; i < N; i++) sum += depth(1500)
console.log(sum)
