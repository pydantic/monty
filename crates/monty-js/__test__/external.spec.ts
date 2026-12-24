import { test } from 'vitest'
import { t } from './assertions.js'

import { MontyRuntimeError, MontyTypingError, NOT_HANDLED } from '@pydantic/monty'
import { setupPool } from './helpers.js'

const { run, pool } = setupPool()

// =============================================================================
// Basic external function tests
// =============================================================================

test('external function no args', async () => {
  const noop = (...args: unknown[]) => {
    t.deepEqual(args, [])
    return 'called'
  }

  t.is(await run('noop()', { externalLookup: { noop } }), 'called')
})

test('external function positional args', async () => {
  const func = (...args: unknown[]) => {
    t.deepEqual(args, [1, 2, 3])
    return 'ok'
  }

  t.is(await run('func(1, 2, 3)', { externalLookup: { func } }), 'ok')
})

test('external function kwargs only', async () => {
  const func = (...args: unknown[]) => {
    // kwargs are passed as the last argument as an object
    t.deepEqual(args, [{ a: 1, b: 'two' }])
    return 'ok'
  }

  t.is(await run('func(a=1, b="two")', { externalLookup: { func } }), 'ok')
})

test('external function mixed args kwargs', async () => {
  const func = (...args: unknown[]) => {
    // positional args followed by kwargs object
    t.deepEqual(args, [1, 2, { x: 'hello', y: true }])
    return 'ok'
  }

  t.is(await run('func(1, 2, x="hello", y=True)', { externalLookup: { func } }), 'ok')
})

test('external function complex types', async () => {
  const func = (...args: unknown[]) => {
    t.deepEqual(args[0], [1, 2])
    // Dicts are returned as Maps
    t.true(args[1] instanceof Map)
    t.is((args[1] as Map<string, string>).get('key'), 'value')
    return 'ok'
  }

  t.is(await run('func([1, 2], {"key": "value"})', { externalLookup: { func } }), 'ok')
})

test('external function returns none', async () => {
  const do_nothing = () => {
    // returns undefined which becomes None
  }

  t.is(await run('do_nothing()', { externalLookup: { do_nothing } }), null)
})

test('external function returns complex type', async () => {
  const get_data = () => {
    return { a: [1, 2, 3], b: { nested: true } }
  }

  const result = (await run('get_data()', { externalLookup: { get_data } })) as Map<string, unknown>
  // Plain objects become Maps
  t.true(result instanceof Map)
  t.deepEqual(result.get('a'), [1, 2, 3])
  const nested = result.get('b') as Map<string, unknown>
  t.true(nested instanceof Map)
  t.is(nested.get('nested'), true)
})

// =============================================================================
// Multiple external functions tests
// =============================================================================

test('multiple external functions', async () => {
  const add = (a: number, b: number) => {
    t.is(a, 1)
    t.is(b, 2)
    return a + b
  }

  const mul = (a: number, b: number) => {
    t.is(a, 3)
    t.is(b, 4)
    return a * b
  }

  const result = await run('add(1, 2) + mul(3, 4)', { externalLookup: { add, mul } })
  t.is(result, 15) // 3 + 12
})

test('external function called multiple times', async () => {
  let callCount = 0

  const counter = () => {
    callCount += 1
    return callCount
  }

  const result = await run('counter() + counter() + counter()', { externalLookup: { counter } })
  t.is(result, 6) // 1 + 2 + 3
  t.is(callCount, 3)
})

test('external function with input', async () => {
  const process = (x: number) => {
    t.is(x, 5)
    return x * 10
  }

  t.is(await run('process(x)', { inputs: { x: 5 }, externalLookup: { process } }), 50)
})

// =============================================================================
// Error handling tests
// =============================================================================

test('undeclared external function raises name error', async () => {
  const error = await t.throwsAsync(() => run('missing()'), { instanceOf: MontyRuntimeError })
  t.is(error.message, "NameError: name 'missing' is not defined")
})

test('undeclared function raises name error', async () => {
  const error = await t.throwsAsync(() => run('unknown_func()'), { instanceOf: MontyRuntimeError })
  t.is(error.message, "NameError: name 'unknown_func' is not defined")
})

test('inherited property name is not resolved as a host value', async () => {
  // `toString` lives on Object.prototype, not as an own key, so referencing it
  // must raise NameError rather than leaking the inherited function.
  const error = await t.throwsAsync(() => run('toString', { externalLookup: { present: 1 } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, "NameError: name 'toString' is not defined")
})

test('inherited property name is not dispatched as a host function', async () => {
  // A call to an inherited callable (e.g. Object.prototype.hasOwnProperty) must
  // be treated as "no such function" and raise NameError, not invoked.
  const error = await t.throwsAsync(() => run('hasOwnProperty()', { externalLookup: { present: 1 } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, "NameError: name 'hasOwnProperty' is not defined")
})

test('external function raises exception', async () => {
  const fail = () => {
    const error = new Error('intentional error')
    error.name = 'ValueError'
    throw error
  }

  const error = await t.throwsAsync(() => run('fail()', { externalLookup: { fail } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, 'ValueError: intentional error')
})

test('external function wrong name raises name error', async () => {
  // When 'foo' is called but only 'bar' is provided, foo is a NameError
  const bar = () => 1

  const error = await t.throwsAsync(() => run('foo()', { externalLookup: { bar } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, "NameError: name 'foo' is not defined")
})

test('external function exception caught by try except', async () => {
  const code = `
try:
    fail()
except ValueError:
    caught = True
caught
`
  const fail = () => {
    const error = new Error('caught error')
    error.name = 'ValueError'
    throw error
  }

  t.is(await run(code, { externalLookup: { fail } }), true)
})

test('external function exception type preserved', async () => {
  const fail = () => {
    const error = new Error('type error message')
    error.name = 'TypeError'
    throw error
  }

  const error = await t.throwsAsync(() => run('fail()', { externalLookup: { fail } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, 'TypeError: type error message')
})

// =============================================================================
// Exception hierarchy tests
// =============================================================================

// A thrown JS error's `name` passes through as the Python exception type when
// it matches one of monty's exception types (the full ExcType list); anything
// else becomes a plain RuntimeError. The second column is the type the
// sandbox actually raises.
const exceptionTypes: Array<[string, string]> = [
  ['ZeroDivisionError', 'ZeroDivisionError'],
  ['OverflowError', 'OverflowError'],
  ['ArithmeticError', 'ArithmeticError'],
  ['NotImplementedError', 'NotImplementedError'],
  ['RecursionError', 'RecursionError'],
  ['RuntimeError', 'RuntimeError'],
  ['KeyError', 'KeyError'],
  ['IndexError', 'IndexError'],
  ['LookupError', 'LookupError'],
  ['ValueError', 'ValueError'],
  ['TypeError', 'TypeError'],
  ['AttributeError', 'AttributeError'],
  ['NameError', 'NameError'],
  ['AssertionError', 'AssertionError'],
  // Dotted names are the interesting case: they only survive if PYTHON_EXC_NAMES
  // carries them, and without that they arrive as their builtin parent's type.
  ['json.JSONDecodeError', 'json.JSONDecodeError'],
  ['tomllib.TOMLDecodeError', 'tomllib.TOMLDecodeError'],
  ['re.PatternError', 're.PatternError'],
  ['binascii.Error', 'binascii.Error'],
  ['binascii.Incomplete', 'binascii.Incomplete'],
  ['statistics.StatisticsError', 'statistics.StatisticsError'],
  ['_csv.Error', '_csv.Error'],
  ['decimal.InvalidOperation', 'decimal.InvalidOperation'],
  ['decimal.DivisionByZero', 'decimal.DivisionByZero'],
  ['asyncio.exceptions.InvalidStateError', 'asyncio.exceptions.InvalidStateError'],
  ['SomeCustomError', 'RuntimeError'],
]

for (const [jsName, pythonType] of exceptionTypes) {
  test(`external function exception hierarchy - ${jsName}`, async () => {
    const fail = () => {
      const error = new Error('test message')
      error.name = jsName
      throw error
    }

    const error = await t.throwsAsync(() => run('fail()', { externalLookup: { fail } }), {
      instanceOf: MontyRuntimeError,
    })
    t.is(error.exception.typeName, pythonType)
    t.is(error.exception.message, 'test message')
  })
}

// =============================================================================
// Exception caught by parent tests
// =============================================================================

const parentChildPairs: Array<[string, string]> = [
  ['ZeroDivisionError', 'ArithmeticError'],
  ['OverflowError', 'ArithmeticError'],
  ['NotImplementedError', 'RuntimeError'],
  ['RecursionError', 'RuntimeError'],
  ['KeyError', 'LookupError'],
  ['IndexError', 'LookupError'],
]

for (const [childType, parentType] of parentChildPairs) {
  test(`external function exception caught by parent - ${childType} caught by ${parentType}`, async () => {
    const code = `
try:
    fail()
except ${parentType}:
    caught = 'parent'
except ${childType}:
    caught = 'child'
caught
`
    const fail = () => {
      const error = new Error('test')
      error.name = childType
      throw error
    }

    // Child exception should be caught by parent handler (which comes first)
    t.is(await run(code, { externalLookup: { fail } }), 'parent')
  })
}

// =============================================================================
// Dotted exception name tests
// =============================================================================

// Dotted names identify a stdlib class that would otherwise be indistinguishable
// from its builtin parent. They survive the crossing only while PYTHON_EXC_NAMES
// carries them; without the entry the sandbox sees the parent (or RuntimeError)
// and an `except <module>.<Name>:` handler silently misses.
const dottedTypes: Array<[string, string, string]> = [
  ['binascii.Error', 'binascii', 'ValueError'],
  ['binascii.Incomplete', 'binascii', 'Exception'],
  ['statistics.StatisticsError', 'statistics', 'ValueError'],
  ['json.JSONDecodeError', 'json', 'ValueError'],
  ['tomllib.TOMLDecodeError', 'tomllib', 'ValueError'],
  ['re.PatternError', 're', 'Exception'],
]

for (const [dottedName, module, parentType] of dottedTypes) {
  test(`external function dotted exception caught by own name - ${dottedName}`, async () => {
    const code = `
import ${module}
try:
    fail()
except ${dottedName} as exc:
    caught = f'${dottedName}: {exc}'
except ${parentType} as exc:
    caught = f'${parentType}: {exc}'
caught
`
    const fail = () => {
      const error = new Error('test message')
      error.name = dottedName
      throw error
    }

    t.is(await run(code, { externalLookup: { fail } }), `${dottedName}: test message`)
  })
}

// The bridge name keeps CPython's defining module, which the sandbox cannot
// import, so the class is caught through its `asyncio` re-export.
test('external function InvalidStateError caught as asyncio.InvalidStateError', async () => {
  const code = `
import asyncio
try:
    fail()
except asyncio.InvalidStateError as exc:
    caught = f'InvalidStateError: {exc}'
except Exception as exc:
    caught = f'Exception: {exc}'
caught
`
  const fail = () => {
    const error = new Error('test message')
    error.name = 'asyncio.exceptions.InvalidStateError'
    throw error
  }

  t.is(await run(code, { externalLookup: { fail } }), 'InvalidStateError: test message')
})

// =============================================================================
// Exception in various contexts
// =============================================================================

test('external function exception in expression', async () => {
  const fail = () => {
    const error = new Error('mid-expression error')
    error.name = 'RuntimeError'
    throw error
  }

  const error = await t.throwsAsync(() => run('1 + fail() + 2', { externalLookup: { fail } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, 'RuntimeError: mid-expression error')
})

test('external function exception after successful call', async () => {
  const code = `
a = success()
b = fail()
a + b
`
  const success = () => 10

  const fail = () => {
    const error = new Error('second call fails')
    error.name = 'ValueError'
    throw error
  }

  const error = await t.throwsAsync(() => run(code, { externalLookup: { success, fail } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, 'ValueError: second call fails')
})

test('external function exception with finally', async () => {
  const code = `
finally_ran = False
try:
    fail()
except ValueError:
    pass
finally:
    finally_ran = True
finally_ran
`
  const fail = () => {
    const error = new Error('error')
    error.name = 'ValueError'
    throw error
  }

  t.is(await run(code, { externalLookup: { fail } }), true)
})

// =============================================================================
// Unconvertible return values
// =============================================================================

// A return value the wire cannot represent must surface as a catchable
// in-sandbox error — never desynchronize the protocol or wedge the session.
test('external function returning a malformed marker object', async () => {
  const code = `
try:
    bad()
except TypeError as exc:
    caught = str(exc)
caught
`
  // a raw ClassInstance marker is rejected by `prepare` before it can reach
  // the native codec — identity markers are internal, never host data
  const bad = () => ({ __monty_type__: 'ClassInstance', name: 'Broken' })
  t.is(
    await run(code, { externalLookup: { bad } }),
    'raw ClassInstance markers are not accepted — wrap the object in ClassInstance(...)',
  )
})

test('external function returning a symbol', async () => {
  const error = await t.throwsAsync(() => run('bad()', { externalLookup: { bad: () => Symbol('nope') } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, 'TypeError: Cannot convert JS Symbol to Monty value')
})

// =============================================================================
// externalLookup value resolution (non-callable entries)
// =============================================================================

test('externalLookup resolves a bare name to a value', async () => {
  t.is(await run('x + 1', { externalLookup: { x: 41 } }), 42)
})

test('externalLookup resolves a container value', async () => {
  const result = (await run('data', { externalLookup: { data: { a: 1, b: 2 } } })) as Map<string, unknown>
  t.is(result.get('a'), 1)
  t.is(result.get('b'), 2)
})

test('externalLookup mixes a function and a value', async () => {
  const double = (n: number) => n * 2
  t.is(await run('double(n)', { externalLookup: { double, n: 21 } }), 42)
})

test('externalLookup caches a resolved value within a feed', async () => {
  // the monty worker caches a resolved name in its namespace slot, so the
  // second reference must not re-read the lookup — a getter observes the reads
  let reads = 0
  const lookup = {
    get x() {
      reads++
      return 21
    },
  }
  t.is(await run('x + x', { externalLookup: lookup }), 42)
  t.is(reads, 1)
})

test('externalLookup resolves null and undefined values to None', async () => {
  // null/undefined are present own keys, so they resolve to Python None
  // rather than falling into the absent-name NameError path
  t.is(await run('x is None', { externalLookup: { x: null } }), true)
  t.is(await run('y is None', { externalLookup: { y: undefined } }), true)
})

test('externalLookup absent name raises name error', async () => {
  const error = await t.throwsAsync(() => run('missing', { externalLookup: { present: 1 } }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, "NameError: name 'missing' is not defined")
})

test('calling a stale proxy whose entry is now non-callable raises TypeError', async () => {
  // A function proxy cached in feed 1 dispatches by name against the *current*
  // dict on each call: with the entry replaced by a plain value, calling it
  // raises what CPython would for calling that value (as the Python binding
  // does by really calling the entry).
  const session = await pool().checkout()
  try {
    await session.feedRun('f = double', { externalLookup: { double: (x: number) => x * 2 } })
    const error = await t.throwsAsync(() => session.feedRun('f(2)', { externalLookup: { double: 5 } }), {
      instanceOf: MontyRuntimeError,
    })
    t.is(error.message, "TypeError: 'int' object is not callable")
  } finally {
    await session.close()
  }
})

test('stale proxy TypeError names tuple-marked and __monty_type__ values', async () => {
  // The type in the message follows the js->monty conversion, honoring the
  // `__tuple__` array marker and `__monty_type__` object markers. The marked
  // payload must be a *valid* value for that type (a bare `{ __monty_type__:
  // 'DateTime' }` fails conversion and would name `'object'` instead), so the
  // datetime carries all the fields `js_to_monty` requires.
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
  const session = await pool().checkout()
  try {
    await session.feedRun('f = fn', { externalLookup: { fn: () => 1 } })
    const tupleError = await t.throwsAsync(
      () => session.feedRun('f()', { externalLookup: { fn: Object.assign([1, 2], { __tuple__: true }) } }),
      { instanceOf: MontyRuntimeError },
    )
    t.is(tupleError.message, "TypeError: 'tuple' object is not callable")
    const markedError = await t.throwsAsync(() => session.feedRun('f()', { externalLookup: { fn: datetime } }), {
      instanceOf: MontyRuntimeError,
    })
    t.is(markedError.message, "TypeError: 'datetime' object is not callable")
    // a class instance marker is named by its class, like the converted value
    const instance = { __monty_type__: 'ClassInstance', type: { name: 'Point' }, instanceId: '', attrs: [] }
    const instanceError = await t.throwsAsync(() => session.feedRun('f()', { externalLookup: { fn: instance } }), {
      instanceOf: MontyRuntimeError,
    })
    t.is(instanceError.message, "TypeError: 'Point' object is not callable")
  } finally {
    await session.close()
  }
})

test('stale proxy TypeError survives a throwing getter on the entry', async () => {
  // Naming the type reads `__monty_type__`/`__tuple__` off the entry *while
  // formatting the error*; a host value whose getter (or Proxy trap) throws must
  // still yield a clean sandbox TypeError, not escalate into a broken session.
  const hostile = Object.defineProperty({}, '__monty_type__', {
    get() {
      throw new Error('boom')
    },
  })
  const session = await pool().checkout()
  try {
    await session.feedRun('f = fn', { externalLookup: { fn: () => 1 } })
    const error = await t.throwsAsync(() => session.feedRun('f()', { externalLookup: { fn: hostile } }), {
      instanceOf: MontyRuntimeError,
    })
    t.is(error.message, "TypeError: 'dict' object is not callable")
    // The session is still usable — the throwing getter did not poison it.
    t.is(await session.feedRun('1 + 1'), 2)
  } finally {
    await session.close()
  }
})

test('externalLookup unconvertible value rejects the turn', async () => {
  // a non-callable value that cannot cross the wire surfaces as a conversion
  // error (not a misleading NameError); the worker never observed the name
  const error = await t.throwsAsync(() => run('x', { externalLookup: { x: Symbol('nope') } }))
  t.is(error?.message, 'Cannot convert JS Symbol to Monty value')
})

test('a non-callable lookup value with a then is never awaited', async () => {
  // Async lookup resolution must not invoke a plain value's `then` method.
  let thenRan = false
  const value = {
    then: () => {
      thenRan = true
    },
  }
  await t.throwsAsync(run('value()', { externalLookup: { value } }), {
    instanceOf: MontyRuntimeError,
    message: /^TypeError: /,
  })
  t.false(thenRan)
})

test('get_type_hints of a host function is empty and never reaches os', async () => {
  const osCalls: string[] = []
  const os = (name: string) => {
    osCalls.push(name)
    return NOT_HANDLED
  }
  const code = 'from typing import get_type_hints\nget_type_hints(fetch)'
  const hints = await run(code, { externalLookup: { fetch: () => null }, os })
  t.deepEqual(hints, new Map())
  t.deepEqual(osCalls, [])
})

// =============================================================================
// Import prelude
// =============================================================================

test('the import prelude binds common modules lazily', async () => {
  t.is(await run("math.sqrt(json.loads('81'))", { typeCheck: true }), 9)
  t.deepEqual(await run("import sys\n['json' in sys.modules, 'json' in sys.lazy_modules]"), [false, true])
  const error = await t.throwsAsync(() => run('math.sqrt(9)', { importPrelude: false }), {
    instanceOf: MontyRuntimeError,
  })
  t.is(error.message, "NameError: name 'math' is not defined")
  const typingError = await t.throwsAsync(() => run('math.sqrt(9)', { importPrelude: false, typeCheck: true }), {
    instanceOf: MontyTypingError,
  })
  t.true(typingError.message.includes('Name `math` used when not defined'), typingError.message)
})

test('inputs rebind an import prelude name and externalLookup is not asked for one', async () => {
  t.is(await run('time', { inputs: { time: 7 } }), 7)
  t.is(await run('type(time).__name__', { externalLookup: { time: 7 } }), 'module')
  t.is(await run('time', { externalLookup: { time: 7 }, importPrelude: false }), 7)
})
