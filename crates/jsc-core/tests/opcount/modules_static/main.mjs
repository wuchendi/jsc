import { add, total } from './counter.mjs'
import * as shapes from './shapes.mjs'

for (let i = 0; i < 1000; i++) add(shapes.area({ w: i, h: shapes.SCALE }))
console.log(total)
