// re-exports for modules.js
export { add as sum, default as times } from './math.mjs';
export * from './greet.mts';
export * as maths from './math.mjs';
import { version } from './math.mjs';
export { version as mathVersion };
export const value = 42;
