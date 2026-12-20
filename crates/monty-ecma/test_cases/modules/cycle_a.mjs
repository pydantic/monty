// half of an import cycle for modules.js
import { b, describeB } from './cycle_b.mjs';
export const a = 'a';
export function describeA() {
  return `a sees ${b}`;
}
console.log('cycle_a runs after cycle_b:', describeB());
