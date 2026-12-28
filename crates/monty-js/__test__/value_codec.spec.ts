// Temporal values use optional WIT fields to distinguish naive values from
// aware values at UTC. These focused tests keep the semantic component codec
// aligned with the native conversion and Rust-side validation.

import { test } from 'vitest'

import { StatResult } from '@pydantic/monty'
import { t } from './assertions.js'
import { encodeValue } from '../ts/worker/value.js'

function time(extra: Record<string, unknown> = {}): Record<string, unknown> {
  return { __monty_type__: 'Time', hour: 0, minute: 0, second: 0, microsecond: 0, ...extra }
}

test('the component codec preserves time timezone presence', () => {
  t.deepEqual(encodeValue(time()).nodes, [
    { tag: 'time', val: { hour: 0, minute: 0, second: 0, microsecond: 0, fold: 0 } },
  ])
  t.deepEqual(encodeValue(time({ fold: 1 })).nodes, [
    { tag: 'time', val: { hour: 0, minute: 0, second: 0, microsecond: 0, fold: 1 } },
  ])
  t.deepEqual(encodeValue(time({ offsetSeconds: 0 })).nodes, [
    { tag: 'time', val: { hour: 0, minute: 0, second: 0, microsecond: 0, offsetSeconds: 0, fold: 0 } },
  ])
  t.deepEqual(encodeValue(time({ offsetSeconds: 0, timezoneName: 'UTC' })).nodes, [
    {
      tag: 'time',
      val: { hour: 0, minute: 0, second: 0, microsecond: 0, offsetSeconds: 0, timezoneName: 'UTC', fold: 0 },
    },
  ])
})

test('the component codec rejects a timezone name with no offset', () => {
  t.throws(() => encodeValue(time({ timezoneName: 'UTC' })), {
    instanceOf: TypeError,
    message: 'MontyTime timezoneName requires offsetSeconds',
  })
  const datetime = {
    __monty_type__: 'DateTime',
    year: 2026,
    month: 1,
    day: 1,
    hour: 0,
    minute: 0,
    second: 0,
    microsecond: 0,
  }
  t.throws(() => encodeValue({ ...datetime, timezoneName: 'UTC' }), {
    instanceOf: TypeError,
    message: 'MontyDateTime timezoneName requires offsetSeconds',
  })
})

test('the component codec encodes the holes of a sparse array as None', () => {
  const sparse = new Array<unknown>(3)
  sparse[0] = 1
  sparse[2] = 2
  t.deepEqual(encodeValue(sparse).nodes, [
    { tag: 'integer', val: 1n },
    { tag: 'none' },
    { tag: 'integer', val: 2n },
    { tag: 'list-value', val: Uint32Array.from([0, 1, 2]) },
  ])
})

test('the component codec encodes StatResult with float timestamps and rejects malformed NamedTuple markers', () => {
  const stat = StatResult.fileStat(5n, { mode: 0o644n, mtime: 0 })
  const encoded = encodeValue(stat)
  const root = encoded.nodes[encoded.root]
  t.is(root?.tag, 'named-tuple')
  if (root?.tag === 'named-tuple') {
    t.is(root.val.typeName, 'StatResult')
    t.is(root.val.fieldNames.length, 10)
    t.is(root.val.items.length, 10)
    // Whole-number timestamps still encode as Python floats.
    t.deepEqual(encoded.nodes[root.val.items[7]!], { tag: 'float', val: 0 })
    t.deepEqual(encoded.nodes[root.val.items[8]!], { tag: 'float', val: 0 })
    t.deepEqual(encoded.nodes[root.val.items[9]!], { tag: 'float', val: 0 })
  }

  const sparseValues = Array.from<unknown>({ length: 2 })
  delete sparseValues[0]
  sparseValues[1] = 42
  const sparseEncoded = encodeValue({
    __monty_type__: 'NamedTuple',
    typeName: 'Pair',
    fieldNames: ['a', 'b'],
    values: sparseValues,
  })
  t.deepEqual(sparseEncoded.nodes, [
    { tag: 'none' },
    { tag: 'integer', val: 42n },
    { tag: 'named-tuple', val: { typeName: 'Pair', fieldNames: ['a', 'b'], items: Uint32Array.from([0, 1]) } },
  ])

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
    t.throws(() => encodeValue(marker), { message: new RegExp(expected) })
  }

  const cyclic: Record<string, unknown> = {
    __monty_type__: 'NamedTuple',
    typeName: 'Loop',
    fieldNames: ['self'],
    values: [],
  }
  ;(cyclic.values as unknown[]).push(cyclic)
  t.throws(() => encodeValue(cyclic), { message: /Circular reference/ })

  const customIter = [1, 2]
  Object.defineProperty(customIter, Symbol.iterator, {
    value: function* () {
      yield 99
    },
  })
  const iterEncoded = encodeValue({
    __monty_type__: 'NamedTuple',
    typeName: 'Pair',
    fieldNames: ['a', 'b'],
    values: customIter,
  })
  const iterRoot = iterEncoded.nodes[iterEncoded.root]
  t.is(iterRoot?.tag, 'named-tuple')
  if (iterRoot?.tag === 'named-tuple') {
    t.is(iterRoot.val.items.length, 2)
    t.deepEqual(iterEncoded.nodes[iterRoot.val.items[0]!], { tag: 'integer', val: 1n })
    t.deepEqual(iterEncoded.nodes[iterRoot.val.items[1]!], { tag: 'integer', val: 2n })
  }
})
