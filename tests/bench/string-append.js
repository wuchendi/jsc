const N = 200000
let out = ''
for (let i = 0; i < N; i++) out += 'item,'
const state = { text: '' }
for (let i = 0; i < N; i++) state.text = `${state.text}${i % 10}`
console.log(out.length, state.text.length)
