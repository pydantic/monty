// The worker pool: `Monty` owns a set of `monty subprocess` workers and
// hands them out one-per-session via `checkout()`. The pool, watchdogs and
// crash recovery live in the native `monty-pool` crate (shared with
// pydantic_monty); this class normalises options, resolves the worker
// binary, and wraps the native classes in the public API.

import { availableParallelism } from 'node:os'
import { NativePool } from '../native-addon.js'
import { findMontyBinary, type Language, usesJsWorker } from './binary.js'
import { MontyConfigurationError, MontyConnectError, MontyRefusedError } from './errors.js'
import type { StartTurn } from './native.js'
import {
  type AssertMessageAnnotations,
  type OsPolicy,
  type EncodedOsPolicy,
  type TypeCheckFormat,
  encodeAssertMessageAnnotations,
  encodeOsPolicy,
  resolveMaxCheckouts,
} from './options.js'
import { enterSession, type ExternalModules, HostModules, markJavaScriptSession, MontySession } from './session.js'
import { captureTelemetryContext } from './telemetry.js'

/** Options for [`Monty`]. */
export interface MontyOptions {
  /** Clock for every session (default `'wall'`). CPU mode is Linux-only and requires a finite `requestTimeout`. */
  executionClock?: 'wall' | 'cpu'
  /**
   * The language the workers run: `'python'` (the `monty` binary, the
   * default), `'javascript'` or `'typescript'` (both the `monty-js` binary).
   * Sessions of a JavaScript pool default to the script name `main.js`, a
   * TypeScript pool to `main.ts`; a `scriptName` ending in `.tsx` or `.jsx`
   * enables JSX for the session.
   */
  language?: Language
  /** Path to the worker binary; resolved automatically (for the language) when omitted. */
  binaryPath?: string
  /**
   * Workers spawned up front by `create()`, kept as a floor on live workers
   * by background refills while the pool is open (default 1). The wasm pool
   * only prewarms: it replaces a departed worker only for a waiting checkout.
   */
  minProcesses?: number
  /**
   * Idle workers kept ready beyond those checked out (default 0): each one a
   * checkout takes is replaced in the background. They share `maxProcesses`
   * with checked-out workers, and a larger `preWarm` rejects `create()`.
   */
  preWarm?: number
  /** Worker cap; checkouts beyond it wait (default: CPU count). */
  maxProcesses?: number
  /**
   * Seconds to wait for a free worker when the pool is exhausted before
   * `checkout()` rejects (default: wait forever).
   */
  checkoutTimeout?: number
  /**
   * Wall deadline in seconds for each protocol turn (default off).
   * Expiry kills the worker and raises `MontyCrashedError` (`timedOut: true`).
   * CPU mode requires a finite value. `maxFeedDurationSecs` bounds execution across repeated suspensions.
   */
  requestTimeout?: number
  /**
   * Seconds beyond `maxFeedDurationSecs` on the selected clock (default 1, `null` disables).
   * CPU mode uses an independent OS process counter. Resuming does not renew feed grace.
   * Exhaustion kills the worker and raises `MontyCrashedError` with `timedOut: true`.
   * `requestTimeout` remains independent.
   */
  feedDurationLimitGrace?: number | null
  /**
   * As `feedDurationLimitGrace`, but for `maxTurnDurationSecs`: the host kills the
   * worker this long after the current turn's budget expires (default 1,
   * `null` disables).
   */
  turnDurationLimitGrace?: number | null
  /** Recycle a worker after this many sessions: an integer from 0 to 4294967295.
   *  Both 0 and 1 retire after each checkout; omitted means 1000, `null` never recycles. */
  maxCheckoutsPerWorker?: number | null
  /**
   * Let a call to an `async` host function that the sandbox does not await at
   * once go to the host without suspending the worker, saving a round trip per
   * call; errors from such calls are raised at the `await`. Off by default,
   * unlike `MontyRemote`. See [starting calls without waiting](https://pydantic.dev/docs/monty/host-functions#starting-calls-without-waiting).
   */
  streamAsyncCalls?: boolean
}

/** Options for [`Monty.checkout`], mirroring `pydantic_monty`. */
export interface CheckoutOptions {
  /**
   * Name used in tracebacks and type-checking diagnostics (default
   * `'main.py'`), and the basis of the sandbox's `__file__`: its final path
   * component placed under the working directory a feed starts in
   * (`/main.py` at the root).
   */
  scriptName?: string
  /** Resource limits enforced inside the worker for the whole session. */
  limits?: ResourceLimits
  /** Type-check each fed snippet before executing it (default false). */
  typeCheck?: boolean
  /** Global type-checking stubs. Supply module stubs through `ExternalModule.stubs` in `externalModules`. */
  typeCheckStubs?: string
  /**
   * Importable host modules for every feed of the session (see [`ExternalModules`]); non-bundled
   * names the record lacks read the package `<cwd>/name/__init__.py`, else `<cwd>/name.py`, through
   * the `os` handler and then the mounts, and run the file as sandbox code, raising
   * `ModuleNotFoundError` when neither exists. The record is read live, each entry validated when a snippet first imports it,
   * so modules may be added later; a factory runs once per session.
   */
  externalModules?: ExternalModules
  /**
   * How `MontyTypingError` diagnostics are rendered (default `'full'`).
   * Chosen here rather than on the thrown error because the checker's
   * structured diagnostics never leave the worker.
   */
  typeCheckFormat?: TypeCheckFormat
  /**
   * Render typing diagnostics with ANSI colour escapes (default false); only
   * `'full'` and `'concise'` carry colour.
   */
  typeCheckColor?: boolean
  /**
   * Give failed `assert` statements pytest-style introspected messages, e.g.
   * `AssertionError: assert 2 == 5` — a deliberate divergence from CPython's
   * empty bare `AssertionError` (see limitations/assert.md). Default true; set
   * false to disable annotations, or an integer >= 1 to customize the
   * per-operand repr truncation length (default 120 bytes).
   */
  assertMessageAnnotations?: AssertMessageAnnotations
  /**
   * How long, in seconds, the worker may hold buffered `print()` output before
   * sending it, so a burst of prints costs one `printCallback` call rather
   * than one each (default 0.005). `0` restores line buffering, delivering
   * each completed line on its own. Output is always flushed before a host
   * call and before a feed ends, so this only sets how far live output may
   * lag — never what arrives, or in what order.
   */
  printFlushInterval?: number
  /**
   * Session clock, sleep, process-clock and random initialization policies; see `OsPolicy`.
   * Defaults to the worker's clock in UTC and its entropy, with pool-managed sleeps capped at ten seconds.
   * Sleeps count toward suspensions and `maxTotalSleepSecs`, but not execution duration limits.
   */
  osPolicy?: OsPolicy
}

/**
 * Sandbox resource limits. Omitted fields are unlimited except
 * `maxRecursionDepth` and `maxSuspensions`, which keep their 1000 defaults.
 * The pool counts `maxSuspensions` per checkout and aborts an over-budget
 * feed with an uncatchable `RuntimeError`.
 *
 * Duration limits use the pool's clock (default wall time), paused on the host.
 * The feed budget resets at each feed; the turn budget resets at each host answer.
 * Exceeding either raises `TimeoutError` in the sandbox.
 */
export interface ResourceLimits {
  /**
   * @deprecated Removed: it capped a whole session, which neither replacement
   * does, so there is no value to carry over. Pick `maxFeedDurationSecs` or
   * `maxTurnDurationSecs`. Declared `never` so a stale key still fails to
   * compile rather than being silently dropped at the boundary.
   */
  maxDurationSecs?: never
  /** Maximum execution time for a single feed (`feedRun` or `feedStart`). */
  maxFeedDurationSecs?: number
  /** Maximum execution time between host round trips. */
  maxTurnDurationSecs?: number
  maxMemory?: number
  gcInterval?: number
  maxRecursionDepth?: number
  maxSuspensions?: number
  /**
   * Maximum cumulative seconds of `'system'` sleep, excluded from execution duration limits.
   * The pool charges each sleep before waiting; exceeding the limit raises an uncatchable `TimeoutError`.
   */
  maxTotalSleepSecs?: number
}

/**
 * An async pool of crash-isolated `monty` worker subprocesses — the primary
 * way this package runs Python. A worker that segfaults or is OOM-killed
 * takes down its own session only; the pool replaces it.
 *
 * ```ts
 * await using pool = await Monty.create()
 * await using session = await pool.checkout()
 * const result = await session.feedRun('1 + 1') // 2
 * ```
 */
export class Monty {
  private readonly native: NativePool
  private closed = false

  /** The language this pool's workers run. */
  readonly language: Language

  private constructor(native: NativePool, language: Language) {
    this.native = native
    this.language = language
  }

  /** Creates the pool and starts the larger of `minProcesses` and `preWarm` workers. */
  static async create(options: MontyOptions = {}): Promise<Monty> {
    const maxCheckoutsPerWorker = resolveMaxCheckouts(options.maxCheckoutsPerWorker)
    const language = options.language ?? 'python'
    const native = new NativePool({
      binaryPath: findMontyBinary(options.binaryPath, language),
      minProcesses: options.minProcesses ?? 1,
      maxProcesses: options.maxProcesses ?? availableParallelism(),
      ...(options.preWarm !== undefined ? { preWarm: options.preWarm } : {}),
      executionClock: options.executionClock,
      ...(options.checkoutTimeout !== undefined ? { checkoutTimeoutMs: options.checkoutTimeout * 1000 } : {}),
      ...(options.requestTimeout !== undefined ? { requestTimeoutMs: options.requestTimeout * 1000 } : {}),
      // `null` disables a backstop; omitted means the 1s default
      ...graceMs('feedDurationLimitGraceMs', options.feedDurationLimitGrace),
      ...graceMs('turnDurationLimitGraceMs', options.turnDurationLimitGrace),
      ...(maxCheckoutsPerWorker !== undefined ? { maxCheckoutsPerWorker } : {}),
      streamAsyncCalls: options.streamAsyncCalls ?? false,
    })
    await startPool(native)
    return new Monty(native, language)
  }

  /**
   * Checks a worker out of the pool (spawning one if allowed) and creates a
   * REPL session in it. Release the worker with `session.close()` (or
   * `await using`).
   */
  async checkout(options: CheckoutOptions = {}): Promise<MontySession> {
    if (this.closed) {
      throw new Error('the pool is closed — create a new Monty pool')
    }
    const modules = new HostModules(options.externalModules)
    const native = this.native.checkout(nativeCheckoutOptions(options, defaultScriptName(this.language)))
    const telemetryContext = captureTelemetryContext()
    await enterSession(native, telemetryContext)
    if (usesJsWorker(this.language)) {
      markJavaScriptSession(native)
    }
    return new MontySession(native, modules)
  }

  /**
   * Shuts the pool down: idle workers exit and pending/new checkouts reject.
   * Sessions already checked out keep their workers until closed.
   */
  async close(): Promise<void> {
    if (this.closed) {
      return
    }
    this.closed = true
    await this.native.close()
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close()
  }
}

/**
 * Starts a native pool: `MontyConnectError` when a remote URL cannot be used,
 * `MontyRefusedError` when the server refuses a pre-warmed session,
 * `MontyConfigurationError` for invalid pool settings, and a plain `Error`
 * for any other failure, such as a worker that cannot be spawned.
 * `preWarmMetadata` supplies the metadata of each session a remote pool pre-warms.
 */
export async function startPool(
  native: NativePool,
  preWarmMetadata?: () => Promise<{ name: string; value: string }[]>,
): Promise<void> {
  const turn = (await native.start(preWarmMetadata)) as StartTurn
  switch (turn.kind) {
    case 'ok':
      return
    case 'connect':
      throw new MontyConnectError(turn.message, turn)
    case 'refused':
      throw new MontyRefusedError(turn.message, turn)
    case 'configuration':
      throw new MontyConfigurationError(turn.message)
    default:
      // never resolve on a failure this switch does not name
      throw new Error((turn as { message?: string }).message ?? `the pool failed to start: ${turn.kind}`)
  }
}

/**
 * Encodes checkout options as the native binding's fields; shared by `Monty`
 * and `MontyRemote`, which add their own transport-specific fields.
 */
export function nativeCheckoutOptions(
  options: CheckoutOptions,
  defaultScriptName = 'main.py',
): Record<string, unknown> {
  const assertAnnotations = encodeAssertMessageAnnotations(options.assertMessageAnnotations)
  return {
    scriptName: options.scriptName ?? defaultScriptName,
    ...(options.limits !== undefined ? { limits: options.limits } : {}),
    typeCheck: options.typeCheck ?? false,
    ...(options.typeCheckStubs !== undefined ? { typeCheckStubs: options.typeCheckStubs } : {}),
    ...(options.typeCheckFormat !== undefined ? { typeCheckFormat: options.typeCheckFormat } : {}),
    ...(options.typeCheckColor !== undefined ? { typeCheckColor: options.typeCheckColor } : {}),
    ...(assertAnnotations !== undefined ? { assertMessageAnnotations: assertAnnotations } : {}),
    ...(options.printFlushInterval !== undefined ? { printFlushIntervalMs: options.printFlushInterval * 1000 } : {}),
    ...nativeOsPolicy(encodeOsPolicy(options.osPolicy ?? {})),
  }
}

/**
 * Renders one duration-backstop grace as the native option the pool takes:
 * `null` yields no key at all, and an absent grace falls back to 1s.
 */
export function graceMs(key: string, seconds: number | null | undefined): Record<string, number> {
  return seconds === null ? {} : { [key]: (seconds ?? 1) * 1000 }
}

/** Flattens normalized options into native binding fields. */
function nativeOsPolicy(calls: EncodedOsPolicy): Record<string, unknown> {
  const fields: Record<string, unknown> = {}
  if (typeof calls.datetime === 'string') {
    fields.datetimeKind = calls.datetime
  } else if (calls.datetime !== undefined) {
    fields.datetimeKind = 'fixed'
    fields.datetimeUnixSeconds = calls.datetime.unixSeconds
    fields.datetimeMicrosecond = calls.datetime.microsecond
  }
  if (calls.timezone === 'utc') {
    fields.timezoneKind = 'utc'
  } else if (typeof calls.timezone === 'string') {
    fields.timezoneKind = 'named'
    fields.timezoneName = calls.timezone
  } else if (calls.timezone !== undefined) {
    fields.timezoneKind = 'fixed'
    fields.timezoneOffsetSeconds = calls.timezone.offsetSeconds
    if (calls.timezone.name !== undefined) fields.timezoneName = calls.timezone.name
  }
  if (calls.sleep !== undefined) fields.sleep = calls.sleep
  if (calls.sleepSystemMaxSecs !== undefined) fields.sleepSystemMaxSecs = calls.sleepSystemMaxSecs
  if (calls.randomStart === 'call_host') {
    fields.randomStartKind = 'call_host'
  } else if (calls.randomStart !== undefined) {
    fields.randomStartKind = 'seed'
    const seed = calls.randomStart.seed
    if ('int' in seed) fields.randomSeedInt = Buffer.from(seed.int)
    else if ('float' in seed) fields.randomSeedFloat = seed.float
    else if ('str' in seed) fields.randomSeedStr = seed.str
    else fields.randomSeedBytes = Buffer.from(seed.bytes)
  }
  if (calls.processTime !== undefined) fields.processTime = calls.processTime
  return fields
}

/**
 * The script name a session reports when none is given. The `monty-js` worker
 * parses a session as the dialect its script name's extension implies, so this
 * is what makes a TypeScript pool run TypeScript.
 */
function defaultScriptName(language: Language): string {
  switch (language) {
    case 'javascript':
      return 'main.js'
    case 'typescript':
      return 'main.ts'
    default:
      return 'main.py'
  }
}
