// a helper module for modules.js
export let counter = 0;
export function increment() {
  counter += 1;
}
export const add = (a, b) => a + b;
export class Point {
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
}
export var version = '1.0';
const hidden = 'not exported';
export { hidden as renamed };
export default function multiply(a, b) {
  return a * b;
}
