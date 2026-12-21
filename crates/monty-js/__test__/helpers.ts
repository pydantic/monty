// Shared test scaffolding: one worker pool per spec file, with a `run` helper
// executing one snippet in a fresh session — the moral equivalent of
// pydantic_monty's `monty_run` fixture.

import { afterAll as afterEachFile, beforeAll as beforeEachFile } from 'vitest'
import { Monty, type CheckoutOptions, type FeedOptions, type MontyOptions } from '@pydantic/monty'

/** Checkout-level and feed-level options, flattened for convenience. */
export interface RunOptions extends FeedOptions, CheckoutOptions {}

export interface PoolFixture {
  /** Runs one snippet in a fresh session and returns its result. */
  run: (code: string, options?: RunOptions) => Promise<unknown>
  /** The shared pool, for tests that manage sessions directly. */
  pool: () => Monty
}

export function setupPool(options: MontyOptions = {}): PoolFixture {
  let pool: Monty | null = null
  beforeEachFile(async () => {
    pool = await Monty.create(options)
  })
  afterEachFile(async () => {
    await pool?.close()
  })
  const get = () => {
    if (pool === null) {
      throw new Error('pool not started')
    }
    return pool
  }
  const run = async (code: string, options: RunOptions = {}) => {
    const {
      scriptName,
      limits,
      typeCheck,
      implicitImports,
      typeCheckStubs,
      typeCheckFormat,
      typeCheckColor,
      assertMessageAnnotations,
      printFlushInterval,
      osPolicy,
      externalModules,
      ...feed
    } = options
    const session = await get().checkout({
      ...(scriptName !== undefined ? { scriptName } : {}),
      ...(limits !== undefined ? { limits } : {}),
      ...(typeCheck !== undefined ? { typeCheck } : {}),
      ...(implicitImports !== undefined ? { implicitImports } : {}),
      ...(typeCheckStubs !== undefined ? { typeCheckStubs } : {}),
      ...(typeCheckFormat !== undefined ? { typeCheckFormat } : {}),
      ...(typeCheckColor !== undefined ? { typeCheckColor } : {}),
      ...(assertMessageAnnotations !== undefined ? { assertMessageAnnotations } : {}),
      ...(printFlushInterval !== undefined ? { printFlushInterval } : {}),
      ...(osPolicy !== undefined ? { osPolicy } : {}),
      ...(externalModules !== undefined ? { externalModules } : {}),
    })
    try {
      return await session.feedRun(code, feed)
    } finally {
      await session.close()
    }
  }
  return { run, pool: get }
}
