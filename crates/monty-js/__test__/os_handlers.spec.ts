// Typed `os` handlers: one entry per OS call, checked at compile time against
// the signatures generated from the Rust OS-call declarations.

import { test } from 'vitest'
import { NOT_HANDLED, StatResult, type OsHandlers } from '@pydantic/monty'
import { t } from './assertions.js'
import { setupPool } from './helpers.js'

const { run } = setupPool()

test('typed os handlers receive their arguments and answer each call', async () => {
  const calls: unknown[] = []
  const os: OsHandlers = {
    'Path.mkdir': ([path], { parents, exist_ok }) => {
      calls.push(['mkdir', path, parents, exist_ok])
    },
    'Path.stat': ([path]) => {
      calls.push(['stat', path])
      return StatResult.fileStat(5, { mtime: 0 })
    },
    'Path.read_text': async ([path]) => `text of ${path}`,
    'Path.read_bytes': () => new Uint8Array([1, 2, 3]),
    'os.getenv': ([key, fallback]) => (key === 'HOME' ? '/home/me' : fallback),
  }
  const code = `import os
from pathlib import Path
Path('/d').mkdir(parents=True)
(os.path.getsize('/f'), Path('/f').read_text(), list(Path('/b').read_bytes()), os.getenv('HOME'), os.getenv('X', 5))`
  t.deepEqual(await run(code, { os }), [5, 'text of /f', [1, 2, 3], '/home/me', 5])
  t.deepEqual(calls, [
    ['mkdir', '/d', true, false],
    ['stat', '/f'],
  ])
})

test('typed os handlers decline calls without an entry or that return NOT_HANDLED', async () => {
  const os: OsHandlers = { 'Path.exists': () => NOT_HANDLED }
  for (const code of [
    "from pathlib import Path\nPath('/f').read_text()",
    "from pathlib import Path\nPath('/f').exists()",
  ]) {
    await t.throwsAsync(() => run(code, { os }), { message: "PermissionError: Permission denied: '/f'" })
  }
})

test('string replies to Path.resolve and Path.absolute become paths', async () => {
  const os: OsHandlers = { 'Path.resolve': () => '/a/b', 'Path.absolute': () => '/c/d' }
  const code = `from pathlib import Path
(str(Path('x').resolve().parent), str(Path('x').absolute().parent))`
  t.deepEqual(await run(code, { os }), ['/a', '/c'])
})

test('typed os handlers reject mistyped replies and names no handler receives', () => {
  const handlers: OsHandlers = {
    // @ts-expect-error a plain object is not a stat result (issue #1702 found this at runtime)
    'Path.stat': () => ({ st_size: 5 }),
    // @ts-expect-error `Path.exists` answers a boolean
    'Path.exists': () => 'yes',
    // @ts-expect-error `Path.mkdir` delivers one positional path
    'Path.mkdir': ([path, extra]) => console.log(path, extra),
  }
  // @ts-expect-error not an OS call name
  const misspelt: OsHandlers = { 'Path.sta': () => null }
  // @ts-expect-error system sleeps are waited out without the `os` handler
  const systemSleep: OsHandlers = { 'system.sleep': () => null }
  t.is(Object.keys({ ...handlers, ...misspelt, ...systemSleep }).length, 5)
})
