const N = 300000
class Point {
  constructor(x, y) {
    this.x = x
    this.y = y
  }
  dot(p) {
    return this.x * p.x + this.y * p.y
  }
}
const unit = new Point(1, 2)
let sum = 0
for (let i = 0; i < N; i++) sum += new Point(i, 1).dot(unit)
console.log(sum)
