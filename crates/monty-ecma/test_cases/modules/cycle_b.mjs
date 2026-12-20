// the other half of the import cycle
import { describeA } from './cycle_a.mjs';
export const b = 'b';
export function describeB() {
  return 'b ran first';
}
console.log('cycle_b runs first, a hoisted function is ready:', typeof describeA);
export function later() {
  return describeA();
}
