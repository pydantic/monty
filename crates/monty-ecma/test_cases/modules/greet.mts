// a TypeScript helper module for modules.js
interface Options {
  punctuation: string;
}
const defaults: Options = { punctuation: '!' };
export function shout(name: string): string {
  return name.toUpperCase() + defaults.punctuation;
}
export type Greeting = string;
export default (name: string): Greeting => `hello ${name}`;
