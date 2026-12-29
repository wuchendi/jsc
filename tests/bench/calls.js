const N = 4000000
function add(a, b) {
  return a + b
}
let sum = 0
for (let i = 0; i < N; i++) sum = add(sum, i)
console.log(sum)
