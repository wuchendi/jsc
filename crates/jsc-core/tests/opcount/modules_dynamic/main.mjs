const load = (name) => import(name)

let total = 0
for (let i = 0; i < 200; i++) {
  const { scale } = await import('./scale.mjs')
  total += scale(i)
}
const { url } = await load('./meta.mjs')
console.log(total, url)
