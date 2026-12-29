// Smoke program for scripts/node-wasi-smoke.mjs (web.yml): console output,
// a promise reaction and an async function resumed by the module's own
// microtask queue.
console.log('answer', 42)
Promise.resolve('resolved').then((v) => console.log('then', v))
async function f() {
  const v = await Promise.resolve(7)
  console.log('awaited', v * 6)
}
f()
console.log('sync done')
// Unbounded recursion is a RangeError before the host's stack runs out.
function recurse() {
  return 1 + recurse()
}
try {
  recurse()
} catch (e) {
  console.log(e.name)
}
