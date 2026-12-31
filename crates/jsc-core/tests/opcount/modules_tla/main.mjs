import { load } from './config.mjs'
import './log.mjs'

let total = 0
for (let i = 0; i < 1000; i++) total += await load(i)
console.log(total)
