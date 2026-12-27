import { test } from 'vitest'
import { t } from './assertions.js'

import { isWasm } from './env.js'
import { setupPool } from './helpers.js'
import { encodeValue } from '../ts/worker/value.js'

const { run } = setupPool()

function bytes(values: number[]): Uint8Array {
  return new Uint8Array(values)
}

function bytesArray(value: unknown): number[] {
  if (value instanceof Uint8Array) {
    return [...value]
  }
  throw new Error(`expected bytes-like value, got ${Object.prototype.toString.call(value)}`)
}

// =============================================================================
// None tests
// =============================================================================

test('none input', async () => {
  t.is(await run('x is None', { inputs: { x: null } }), true)
})

test('none output', async () => {
  t.is(await run('None'), null)
})

// =============================================================================
// Bool tests
// =============================================================================

test('bool true', async () => {
  t.is(await run('x', { inputs: { x: true } }), true)
})

test('bool false', async () => {
  t.is(await run('x', { inputs: { x: false } }), false)
})

// =============================================================================
// Number tests
// =============================================================================

test('int', async () => {
  t.is(await run('x', { inputs: { x: 42 } }), 42)
  t.is(await run('x', { inputs: { x: -100 } }), -100)
  t.is(await run('x', { inputs: { x: 0 } }), 0)
})

test('float', async () => {
  t.is(await run('x', { inputs: { x: 3.14 } }), 3.14)
  t.is(await run('x', { inputs: { x: -2.5 } }), -2.5)
  t.is(await run('x', { inputs: { x: 0.0 } }), 0.0)
})

// =============================================================================
// String tests
// =============================================================================

test('string', async () => {
  t.is(await run('x', { inputs: { x: 'hello' } }), 'hello')
  t.is(await run('x', { inputs: { x: '' } }), '')
  t.is(await run('x', { inputs: { x: 'unicode: éè' } }), 'unicode: éè')
})

// =============================================================================
// Bytes tests
// =============================================================================

test('bytes', async () => {
  const result = await run('x', { inputs: { x: bytes([104, 101, 108, 108, 111]) } })
  t.deepEqual(bytesArray(result), [104, 101, 108, 108, 111])
})

test('bytes empty', async () => {
  const result = await run('x', { inputs: { x: bytes([]) } })
  t.deepEqual(bytesArray(result), [])
})

test('bytes result', async () => {
  const result = await run('b"hello"')
  t.deepEqual(bytesArray(result), [104, 101, 108, 108, 111])
})

// =============================================================================
// str.encode('ascii') / bytes.decode('ascii') tests
// =============================================================================

test('str encode ascii ignore then bytes decode ascii round-trips', async () => {
  const result = await run('"café — 日本語 test".encode("ascii", "ignore").decode("ascii")')
  t.is(result, 'caf   test')
})

test('str encode ascii replace', async () => {
  const result = await run('"héllo".encode("ascii", "replace")')
  t.deepEqual(bytesArray(result), [104, 63, 108, 108, 111])
})

test('bytes decode ascii backslashreplace', async () => {
  const result = await run('b"h\\xe9llo".decode("ascii", "backslashreplace")')
  t.is(result, 'h\\xe9llo')
})

// =============================================================================
// List tests
// =============================================================================

test('list', async () => {
  t.deepEqual(await run('x', { inputs: { x: [1, 2, 3] } }), [1, 2, 3])
  t.deepEqual(await run('x', { inputs: { x: [] } }), [])
  t.deepEqual(await run('x', { inputs: { x: ['a', 'b'] } }), ['a', 'b'])
})

test('list output', async () => {
  t.deepEqual(await run('[1, 2, 3]'), [1, 2, 3])
})

// =============================================================================
// Tuple tests
// =============================================================================

test('tuple', async () => {
  const result = await run('(1, 2, 3)')
  // Tuples are returned as arrays with a non-enumerable __tuple__ marker property
  t.true(Array.isArray(result))
  t.deepEqual(result, [1, 2, 3])
  t.is((result as any).__tuple__, true)
})

test('tuple empty', async () => {
  const result = await run('()')
  t.true(Array.isArray(result))
  t.deepEqual(result, [])
  t.is((result as any).__tuple__, true)
})

// =============================================================================
// Dict tests
// =============================================================================

test('dict', async () => {
  const result = await run('{"a": 1, "b": 2}')
  // Dicts are returned as native JS Map (preserves key types and insertion order)
  t.true(result instanceof Map)
  const map = result as Map<string, number>
  t.is(map.get('a'), 1)
  t.is(map.get('b'), 2)
  t.is(map.size, 2)
})

test('dict empty', async () => {
  const result = await run('{}')
  t.true(result instanceof Map)
  t.is((result as Map<unknown, unknown>).size, 0)
})

// V8 hashes a BigInt by its low 64 bits, so these keys share one bucket on the
// host and each insert walks every earlier key; the sandbox hashes them apart
test.each([
  ['dict', '{k << 64: None for k in range(1, 40001)}'],
  ['set', '{k << 64 for k in range(1, 40001)}'],
  ['frozenset', 'frozenset(k << 64 for k in range(1, 40001))'],
])('%s with colliding keys exceeds the insert budget', async (_kind, code) => {
  const error = await t.throwsAsync(() => run(code))
  t.is(error?.message, 'dict and set keys took too long to insert on the host, likely from hash collisions')
})

test('dict with many ordinary keys stays within the insert budget', async () => {
  const result = await run('{k: k for k in range(200_000)}')
  t.is((result as Map<number, number>).size, 200_000)
})

// =============================================================================
// Set tests
// =============================================================================

test('set', async () => {
  t.deepEqual(await run('{1, 2, 3}'), new Set([1, 2, 3]))
})

test('set empty', async () => {
  t.deepEqual(await run('set()'), new Set())
})

// =============================================================================
// Frozenset tests
// =============================================================================

test('frozenset', async () => {
  const result = await run('frozenset([1, 2, 3])')
  // FrozenSet is returned as a native JS Set (no frozen equivalent in JS)
  t.true(result instanceof Set)
  t.deepEqual(result, new Set([1, 2, 3]))
})

test('frozenset empty', async () => {
  t.deepEqual(await run('frozenset()'), new Set())
})

// =============================================================================
// Ellipsis tests
// =============================================================================

test('ellipsis input', async () => {
  // In JS we represent ellipsis as an object with __monty_type__: 'Ellipsis'
  t.is(await run('x is ...', { inputs: { x: { __monty_type__: 'Ellipsis' } } }), true)
})

test('ellipsis output', async () => {
  t.deepEqual(await run('...'), { __monty_type__: 'Ellipsis' })
})

// =============================================================================
// Builtin function tests
// =============================================================================

test('builtin function output', async () => {
  t.deepEqual(await run('len'), { __monty_type__: 'BuiltinFunction', value: 'len' })
})

test('builtin function input', async () => {
  // the marker carries only the name, and resolves back to the builtin itself
  t.is(await run('x is len', { inputs: { x: { __monty_type__: 'BuiltinFunction', value: 'len' } } }), true)
})

test('builtin function round-trip', async () => {
  t.deepEqual(await run('x', { inputs: { x: await run('sorted') } }), {
    __monty_type__: 'BuiltinFunction',
    value: 'sorted',
  })
})

test('unknown builtin function input', async () => {
  const error = await t.throwsAsync(
    () => run('x', { inputs: { x: { __monty_type__: 'BuiltinFunction', value: 'nope' } } }),
    { instanceOf: Error },
  )
  // both transports reject the name; the wasm one surfaces it through the component boundary
  t.is(
    error.message,
    isWasm
      ? 'RuntimeError: protocol violation: malformed component request: unknown builtin function "nope"'
      : 'unknown builtin function "nope"',
  )
})

// =============================================================================
// Nested collection tests
// =============================================================================

test('nested list', async () => {
  const nested = [
    [1, 2],
    [3, [4, 5]],
  ]
  t.deepEqual(await run('x', { inputs: { x: nested } }), [
    [1, 2],
    [3, [4, 5]],
  ])
})

test('nested dict', async () => {
  const result = await run('{"list": [1, 2], "nested": {"a": 1}}')
  // Dicts are returned as native JS Map
  t.true(result instanceof Map)
  const map = result as Map<string, unknown>
  t.deepEqual(map.get('list'), [1, 2])
  const nested = map.get('nested')
  t.true(nested instanceof Map)
  t.is((nested as Map<string, number>).get('a'), 1)
})

test('mixed nested', async () => {
  const result = await run('{"list": [1, 2], "tuple": (3, 4), "nested": {"set": {5, 6}}}')
  t.true(result instanceof Map)
  const map = result as Map<string, unknown>
  t.deepEqual(map.get('list'), [1, 2])
  const tuple = map.get('tuple')
  t.true(Array.isArray(tuple))
  t.is((tuple as any).__tuple__, true)
  t.deepEqual(tuple, [3, 4])
  const nested = map.get('nested')
  t.true(nested instanceof Map)
  t.true((nested as Map<string, unknown>).get('set') instanceof Set)
})

test('nested set in list', async () => {
  const result = await run('[{1, 2}, {3, 4}]')
  t.true(Array.isArray(result))
  const list = result as unknown[]
  t.is(list.length, 2)
  t.true(list[0] instanceof Set)
  t.true(list[1] instanceof Set)
  t.deepEqual(list[0], new Set([1, 2]))
  t.deepEqual(list[1], new Set([3, 4]))
})

test('nested bytes in dict', async () => {
  const result = await run('{"data": b"abc"}')
  t.true(result instanceof Map)
  const data = (result as Map<string, unknown>).get('data')
  t.deepEqual(bytesArray(data), [97, 98, 99])
})

test('tuple containing set', async () => {
  const result = await run('({1, 2}, "hello")')
  t.true(Array.isArray(result))
  t.is((result as any).__tuple__, true)
  const tuple = result as unknown[]
  t.true(tuple[0] instanceof Set)
  t.deepEqual(tuple[0], new Set([1, 2]))
  t.is(tuple[1], 'hello')
})

// =============================================================================
// Datetime tests
// =============================================================================

test('datetime input preserves timezone presence', () => {
  const datetime = {
    __monty_type__: 'DateTime',
    year: 2020,
    month: 1,
    day: 2,
    hour: 3,
    minute: 4,
    second: 5,
    microsecond: 6,
  }
  const expected = {
    root: 0,
    nodes: [
      {
        tag: 'datetime',
        val: { year: 2020, month: 1, day: 2, hour: 3, minute: 4, second: 5, microsecond: 6 },
      },
    ],
  }
  t.deepEqual(encodeValue({ ...datetime, offsetSeconds: null }), expected)
  t.deepEqual(encodeValue(datetime), expected)
  t.throws(() => encodeValue({ ...datetime, timezoneName: 'orphaned' }), {
    instanceOf: TypeError,
    message: 'MontyDateTime timezoneName requires offsetSeconds',
  })
})

// =============================================================================
// BigInt tests
// =============================================================================

test('bigint input', async () => {
  const big = 2n ** 100n
  t.is(await run('x', { inputs: { x: big } }), big)
})

test('bigint output', async () => {
  t.is(await run('2**100'), 2n ** 100n)
})

test('bigint negative input', async () => {
  const bigNeg = -(2n ** 100n)
  t.is(await run('x', { inputs: { x: bigNeg } }), bigNeg)
})

test('int overflow to bigint', async () => {
  const maxI64 = 9223372036854775807n
  t.is(await run('x + 1', { inputs: { x: maxI64 } }), maxI64 + 1n)
})

test('bigint arithmetic', async () => {
  const big = 2n ** 100n
  t.is(await run('x * 2 + y', { inputs: { x: big, y: big } }), big * 2n + big)
})

test('bigint comparison', async () => {
  const big = 2n ** 100n
  t.is(await run('x > y', { inputs: { x: big, y: 42 } }), true)
  t.is(await run('x > y', { inputs: { x: 42, y: big } }), false)
})

test('bigint in collection', async () => {
  const big = 2n ** 100n
  t.deepEqual(await run('x', { inputs: { x: [big, 42, big * 2n] } }), [big, 42, big * 2n])
})

test('number at the i64 boundary', async () => {
  // 2^63 is f64-representable but overflows i64, so it crosses as a float;
  // -2^63 is a valid i64 and stays an int
  t.is(await run('type(x).__name__', { inputs: { x: 2 ** 63 } }), 'float')
  t.is(await run('type(x).__name__', { inputs: { x: -(2 ** 63) } }), 'int')
  // ints beyond ±2^53 come back as BigInt
  t.is(await run('x', { inputs: { x: -(2 ** 63) } }), -(2n ** 63n))
})

// =============================================================================
// datetime.time tests
// =============================================================================

test.each([
  [0, 0, 0, 0],
  [1, 2, 3, 4],
])('time output from sandbox: %s:%s:%s.%s', async (hour, minute, second, microsecond) => {
  t.deepEqual(await run(`import datetime\ndatetime.time(${hour}, ${minute}, ${second}, ${microsecond})`), {
    __monty_type__: 'Time',
    hour,
    minute,
    second,
    microsecond,
    fold: 0,
  })
})

test.each([
  {
    args: '6, 7',
    zone: 'datetime.timezone(datetime.timedelta(hours=2), "P2")',
    time: { hour: 6, minute: 7, second: 0, microsecond: 0, offsetSeconds: 7200, timezoneName: 'P2' },
  },
  {
    args: '23, 59, 59, 999999',
    zone: 'datetime.timezone(datetime.timedelta(hours=-5))',
    time: { hour: 23, minute: 59, second: 59, microsecond: 999999, offsetSeconds: -18000 },
  },
])('aware time output from sandbox: $zone', async ({ args, zone, time }) => {
  t.deepEqual(await run(`import datetime\ndatetime.time(${args}, tzinfo=${zone})`), {
    __monty_type__: 'Time',
    ...time,
    fold: 0,
  })
})

test('complex output from sandbox', async () => {
  t.deepEqual(await run('(1.5 - 2j) * 2'), { __monty_type__: 'Complex', real: 3, imag: -4 })
})

test('complex input round-trips', async () => {
  const z = { __monty_type__: 'Complex', real: 1.5, imag: -2 }
  t.deepEqual(await run('x', { inputs: { x: z } }), z)
  t.deepEqual(await run('x.conjugate()', { inputs: { x: z } }), { __monty_type__: 'Complex', real: 1.5, imag: 2 })
  // Negative zero is preserved in both directions.
  const negativeZero = { __monty_type__: 'Complex', real: -0, imag: -0 }
  t.deepEqual(await run('repr(x)', { inputs: { x: negativeZero } }), '(-0-0j)')
  const back = (await run('complex(-0.0, -0.0)')) as { real: number; imag: number }
  t.is(Object.is(back.real, -0) && Object.is(back.imag, -0), true)
})

test('decimal output from sandbox', async () => {
  t.deepEqual(await run("import decimal\ndecimal.Decimal('19.990')"), { __monty_type__: 'Decimal', value: '19.990' })
  t.deepEqual(await run("import decimal\ndecimal.Decimal('-1e-30')"), { __monty_type__: 'Decimal', value: '-1E-30' })
})

test('decimal input round-trips', async () => {
  const price = { __monty_type__: 'Decimal', value: '19.99' }
  t.deepEqual(await run('x', { inputs: { x: price } }), price)
  t.deepEqual(await run('(str(x), x > 1)', { inputs: { x: price } }), ['19.99', true])
  // Any numeric string `Decimal()` accepts comes back in canonical form.
  t.deepEqual(await run('x', { inputs: { x: { __monty_type__: 'Decimal', value: 'nan' } } }), {
    __monty_type__: 'Decimal',
    value: 'NaN',
  })
})

test('malformed decimal marker is rejected by the wasm encoder', () => {
  t.deepEqual(encodeValue({ __monty_type__: 'Decimal', value: '1.5' }), {
    root: 0,
    nodes: [{ tag: 'decimal', val: '1.5' }],
  })
  t.throws(() => encodeValue({ __monty_type__: 'Decimal', value: 1.5 }), {
    instanceOf: TypeError,
    message: 'Decimal marker requires a string value',
  })
})

test('malformed complex marker is rejected by the wasm encoder', () => {
  t.deepEqual(encodeValue({ __monty_type__: 'Complex', real: 1.5, imag: -2 }), {
    root: 0,
    nodes: [{ tag: 'complex', val: { real: 1.5, imag: -2 } }],
  })
  t.throws(() => encodeValue({ __monty_type__: 'Complex', real: '1', imag: 2 }), {
    instanceOf: TypeError,
    message: 'Complex marker requires numeric real and imag',
  })
})

test.each([
  { fields: { hour: 10, minute: 20, second: 30, microsecond: 40, fold: 1 }, iso: '10:20:30.000040' },
  {
    fields: { hour: 1, minute: 2, second: 3, microsecond: 4, fold: 1, offsetSeconds: 7200, timezoneName: 'P2' },
    iso: '01:02:03.000004+02:00',
  },
  { fields: { hour: 12, minute: 0, second: 0, microsecond: 0, fold: 0, offsetSeconds: 0 }, iso: '12:00:00+00:00' },
])('time input round-trips: $iso', async ({ fields, iso }) => {
  const time = { __monty_type__: 'Time', ...fields }
  t.deepEqual(await run('x', { inputs: { x: time } }), time)
  t.is(await run('x.isoformat()', { inputs: { x: time } }), iso)
})

test('time input is a real sandbox time', async () => {
  const time = { __monty_type__: 'Time', hour: 10, minute: 20, second: 0, microsecond: 0 }
  t.is(await run('type(x).__name__', { inputs: { x: time } }), 'time')
  t.is(await run('x.hour * 60 + x.minute', { inputs: { x: time } }), 620)
  t.is(await run('x.isoformat()', { inputs: { x: time } }), '10:20:00')
})

test('omitted fold defaults to zero', async () => {
  const time = { __monty_type__: 'Time', hour: 1, minute: 2, second: 0, microsecond: 0 }
  t.is(await run('x.fold', { inputs: { x: time } }), 0)
})

test('KeyError with an empty string argument round-trips', async () => {
  const code = "try:\n    {}['']\nexcept KeyError as e:\n    result = e\nresult"
  const exception = await run(code)
  t.deepEqual(exception, {
    __monty_type__: 'Exception',
    excType: 'KeyError',
    message: '',
    keyErrorString: true,
  })
  t.is(await run('str(x)', { inputs: { x: exception } }), "''")
})
