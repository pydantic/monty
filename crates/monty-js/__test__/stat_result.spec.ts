import { test } from 'vitest'
import { ClassInstance, MontyFileHandle, StatResult, type MontyNamedTupleInput } from '@pydantic/monty'
import { t } from './assertions.js'
import { setupPool } from './helpers.js'

const { run } = setupPool()

test('StatResult.fileStat answers Path.stat for os.stat and os.path helpers', async () => {
  const os = (name: string) =>
    name === 'Path.stat' ? StatResult.fileStat(5, { mode: 0o644, mtime: 1700000000.5 }) : null

  t.is(await run("import os\nos.stat('/f').st_size", { os }), 5)
  t.is(await run("import os\nos.path.getsize('/f')", { os }), 5)
  t.is(await run("import os\nos.path.getmtime('/f')", { os }), 1700000000.5)
  t.is(await run("import os\nos.path.getatime('/f')", { os }), 1700000000.5)
  t.is(await run("import os\nos.path.getctime('/f')", { os }), 1700000000.5)
  t.deepEqual(
    await run("from pathlib import Path\ns = Path('/f').stat()\n(s.st_mode, s.st_size, s[0], s[6])", { os }),
    [0o100644, 5, 0o100644, 5],
  )
})

test('StatResult preserves Python float types for whole-number timestamps and canonical repr', async () => {
  const os = (name: string) => (name === 'Path.stat' ? StatResult.fileStat(512, { mode: 0o644, mtime: 0 }) : null)

  t.deepEqual(
    await run(
      "import os\ns = os.stat('/f')\n(type(s.st_atime) is float, type(s.st_mtime) is float, type(s.st_ctime) is float, type(os.path.getmtime('/f')) is float)",
      { os },
    ),
    [true, true, true, true],
  )
  t.is(
    await run("import os\nrepr(os.stat('/f'))", { os }),
    'StatResult(st_mode=33188, st_ino=0, st_dev=0, st_nlink=1, st_uid=0, st_gid=0, st_size=512, st_atime=0.0, st_mtime=0.0, st_ctime=0.0)',
  )
})

test('StatResult supports os.path.samefile, BigInt inodes, and os.chdir', async () => {
  const largeIno = (1n << 60n) + 7n
  const otherIno = (1n << 60n) + 8n
  const os = (name: string, args: unknown[]) => {
    if (name !== 'Path.stat') return null
    const path = String(args[0])
    if (path === '/dir') return StatResult.dirStat({ mode: 0o755, mtime: 0 })
    if (path === '/a' || path === '/a_link') {
      return new StatResult({ st_mode: 0o100644n, st_ino: largeIno, st_dev: 7n, st_size: 10n })
    }
    if (path === '/b') {
      return new StatResult({ st_mode: 0o100644n, st_ino: otherIno, st_dev: 7n, st_size: 10n })
    }
    return StatResult.fileStat(10)
  }

  t.is(await run("import os\nos.path.samefile('/a', '/a_link')", { os }), true)
  t.is(await run("import os\nos.path.samefile('/a', '/b')", { os }), false)
  t.is(await run("import os\nos.stat('/a').st_ino", { os }), largeIno)
  t.is(await run("import os\nos.chdir('/dir')\nos.getcwd()", { os }), '/dir')
  t.is(
    await run(
      "import os\ntry:\n    os.chdir('/a')\n    res = 'ok'\nexcept NotADirectoryError:\n    res = 'not_dir'\nres",
      { os },
    ),
    'not_dir',
  )
})

test('StatResult.fileStat supports file.seek(..., SEEK_END) via os callbacks', async () => {
  const payload = new TextEncoder().encode('hello world')
  const os = (name: string, args: unknown[]) => {
    if (name === 'open') return new MontyFileHandle(String(args[0]), String(args[1] ?? 'r'))
    if (name === 'Path.stat') return StatResult.fileStat(payload.length, { mode: 0o644, mtime: 0 })
    if (name === 'Path.read_bytes') return payload
    return null
  }

  t.is(await run("with open('/data.bin', 'rb') as f:\n    pos = f.seek(0, 2)\npos", { os }), payload.length)
})

test('StatResult.symlinkStat crosses with symlink mode bits', async () => {
  const os = (name: string) => (name === 'Path.stat' ? StatResult.symlinkStat({ mode: 0o777, mtime: 0 }) : null)
  t.is(await run("import os\n(os.stat('/link').st_mode & 0o170000) == 0o120000", { os }), true)
})

test('StatResult static helpers preserve explicit file type bits', () => {
  t.is(StatResult.fileStat(10, { mode: 0o644, mtime: 0 }).st_mode, 0o100644)
  t.is(StatResult.fileStat(10, { mode: 0o100755, mtime: 0 }).st_mode, 0o100755)
  t.is(StatResult.fileStat(10n, { mode: 0o644n, mtime: 0 }).st_mode, 0o100644n)
  t.is(StatResult.dirStat({ mode: 0o755, mtime: 0 }).st_mode, 0o040755)
  t.is(StatResult.dirStat({ mode: 0o040700, mtime: 0 }).st_mode, 0o040700)
  t.is(StatResult.symlinkStat({ mode: 0o777, mtime: 0 }).st_mode, 0o120777)
  t.is(StatResult.symlinkStat({ mode: 0o120755, mtime: 0 }).st_mode, 0o120755)
})

test('MontyNamedTupleInput marker crosses as a Python namedtuple with attribute and index access', async () => {
  const point: MontyNamedTupleInput = {
    __monty_type__: 'NamedTuple',
    typeName: 'Point',
    fieldNames: ['x', 'y'],
    values: [10, 20],
  }
  t.deepEqual(await run('(p.x, p.y, p[0], p[1], p == (10, 20))', { inputs: { p: point } }), [10, 20, 10, 20, true])
})

test('MontyNamedTupleInput walks nested ClassInstance values and supports shared markers and sparse values', async () => {
  class Box {
    constructor(public readonly value: number) {}
  }
  const shared: MontyNamedTupleInput = {
    __monty_type__: 'NamedTuple',
    typeName: 'BoxPair',
    fieldNames: ['box', 'label'],
    values: [new ClassInstance(new Box(7), { eagerAttrs: 'all' }), 'seven'],
  }
  t.deepEqual(await run('(a.box.value, b.label, a == b)', { inputs: { a: shared, b: shared } }), [7, 'seven', true])

  const sparseValues = Array.from<unknown>({ length: 2 })
  delete sparseValues[0]
  sparseValues[1] = 'ok'
  const sparse: MontyNamedTupleInput = {
    __monty_type__: 'NamedTuple',
    typeName: 'Maybe',
    fieldNames: ['empty', 'value'],
    values: sparseValues,
  }
  t.deepEqual(await run('(m.empty, m.value)', { inputs: { m: sparse } }), [null, 'ok'])
})

test('NamedTuple validation rejects malformed and cyclic markers in runtime', async () => {
  const badCases: Array<[Record<string, unknown>, string]> = [
    [{ __monty_type__: 'NamedTuple', typeName: '', fieldNames: [], values: [] }, 'non-empty string'],
    [{ __monty_type__: 'NamedTuple', typeName: 123, fieldNames: [], values: [] }, 'typeName must be a string'],
    [{ __monty_type__: 'NamedTuple', typeName: 'P', fieldNames: 'x', values: [] }, 'array of strings'],
    [{ __monty_type__: 'NamedTuple', typeName: 'P', fieldNames: [1], values: [1] }, 'array of strings'],
    [{ __monty_type__: 'NamedTuple', typeName: 'P', fieldNames: [''], values: [1] }, 'non-empty strings'],
    [{ __monty_type__: 'NamedTuple', typeName: 'P', fieldNames: ['x', 'x'], values: [1, 2] }, 'duplicate field names'],
    [{ __monty_type__: 'NamedTuple', typeName: 'P', fieldNames: ['x'], values: 'x' }, 'values must be an array'],
    [{ __monty_type__: 'NamedTuple', typeName: 'P', fieldNames: ['x', 'y'], values: [1] }, 'same length'],
  ]

  for (const [marker, expected] of badCases) {
    await t.throwsAsync(() => run('x', { inputs: { x: marker } }), { message: new RegExp(expected) })
  }

  const cyclic: Record<string, unknown> = {
    __monty_type__: 'NamedTuple',
    typeName: 'Loop',
    fieldNames: ['self'],
    values: [],
  }
  ;(cyclic.values as unknown[]).push(cyclic)
  await t.throwsAsync(() => run('x', { inputs: { x: cyclic } }), { message: /Circular reference/ })
})

test('StatResult rejects invalid, negative, and null inputs', () => {
  t.throws(() => new StatResult({ st_mode: 1.5 }), { instanceOf: TypeError })
  t.throws(() => new StatResult({ st_mode: -1 }), { instanceOf: TypeError, message: /non-negative/ })
  t.throws(() => new StatResult({ st_mode: 0o100644, st_size: -1 }), { instanceOf: TypeError, message: /non-negative/ })
  t.throws(() => new StatResult({ st_mode: 0o100644, st_size: -1n }), {
    instanceOf: TypeError,
    message: /non-negative/,
  })
  t.throws(() => new StatResult({ st_mode: 0o100644, st_nlink: -1 }), {
    instanceOf: TypeError,
    message: /non-negative/,
  })
  t.throws(() => new StatResult({ st_mode: 0o100644, st_size: Number.NaN }), { instanceOf: TypeError })
  t.throws(() => new StatResult({ st_mode: 0o100644, st_size: null as never }), { instanceOf: TypeError })
  t.throws(() => new StatResult({ st_mode: 0o100644, st_ino: null as never }), { instanceOf: TypeError })
  t.throws(() => new StatResult({ st_mode: 0o100644, st_mtime: null as never }), { instanceOf: TypeError })
  t.throws(() => new StatResult({ st_mode: 0o100644, st_mtime: Number.POSITIVE_INFINITY }), { instanceOf: TypeError })
  t.throws(() => StatResult.fileStat(1, { mode: null as never }), { instanceOf: TypeError })
  t.throws(() => StatResult.fileStat(1, { mtime: null as never }), { instanceOf: TypeError })
  t.throws(() => StatResult.fileStat(1, null as never), { instanceOf: TypeError, message: /options must be an object/ })
  t.throws(() => StatResult.dirStat(null as never), { instanceOf: TypeError, message: /options must be an object/ })
  t.throws(() => StatResult.symlinkStat(null as never), { instanceOf: TypeError, message: /options must be an object/ })
})

test('StatResult raw marker enforces safe integer bounds and rejects null/string fields', async () => {
  const base = {
    __monty_type__: 'StatResult',
    st_mode: 0o100644,
    st_ino: 0,
    st_dev: 0,
    st_nlink: 1,
    st_uid: 0,
    st_gid: 0,
    st_size: 0,
    st_atime: 0,
    st_mtime: 0,
    st_ctime: 0,
  }
  t.is(await run('x.st_ino', { inputs: { x: { ...base, st_ino: Number.MAX_SAFE_INTEGER } } }), Number.MAX_SAFE_INTEGER)
  t.is(await run('x.st_ino', { inputs: { x: { ...base, st_ino: Number.MIN_SAFE_INTEGER } } }), Number.MIN_SAFE_INTEGER)
  await t.throwsAsync(() => run('x', { inputs: { x: { ...base, st_ino: 2 ** 53 } } }), {
    message: /safe integer or bigint/,
  })
  await t.throwsAsync(() => run('x', { inputs: { x: { ...base, st_ino: -(2 ** 53) } } }), {
    message: /safe integer or bigint/,
  })
  await t.throwsAsync(() => run('x', { inputs: { x: { ...base, st_ino: null } } }), {
    message: /safe integer or bigint/,
  })
  await t.throwsAsync(() => run('x', { inputs: { x: { ...base, st_ino: '5' } } }), {
    message: /safe integer or bigint/,
  })
})

test('MontyNamedTupleInput uses indexed array reads even when Symbol.iterator is overridden', async () => {
  const values = [1, 2]
  Object.defineProperty(values, Symbol.iterator, {
    value: function* () {
      yield 99
    },
  })
  const marker: MontyNamedTupleInput = {
    __monty_type__: 'NamedTuple',
    typeName: 'Pair',
    fieldNames: ['a', 'b'],
    values,
  }
  t.deepEqual(await run('(p.a, p.b)', { inputs: { p: marker } }), [1, 2])
})
