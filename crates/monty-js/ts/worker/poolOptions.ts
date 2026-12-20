import type { Monty as NativeMonty, MontyOptions } from '../pool.js'
import type { WorkerChannelOptions, WorkerMessage } from './channel.js'
import { timeoutOption } from './deadline.js'
import { WorkerPool, type WorkerFactory } from './pool.js'

/** The public pool methods, without either backend's implementation details. */
export type Monty = Pick<NativeMonty, keyof NativeMonty>

/** The browser worker operations Monty needs, without requiring DOM types in Node consumers. */
export interface BrowserWorker {
  postMessage(message: unknown): void
  addEventListener(type: 'message', listener: (event: { data: WorkerMessage }) => void): void
  addEventListener(type: 'error', listener: (event: unknown) => void): void
  terminate(): void
}

/** Shared pool configuration plus browser worker asset resolution. */
export interface WasmPoolOptions extends MontyOptions {
  /** Ignored by WASM, which loads the bundled component instead. */
  binaryPath?: string
  /** Defaults to host concurrency, or 4 when unavailable. */
  maxProcesses?: number
  /** Overrides the browser worker entry URL. */
  workerUrl?: string | URL
  /**
   * Creates a fresh module worker from `@pydantic/monty/wasm/worker` on each call.
   * Use this to apply a caller-owned Trusted Types policy. Monty owns the returned
   * worker's initialization and termination. Overrides `workerUrl`; ignored by Node.
   */
  createWorker?: () => BrowserWorker
  /** Ignored by WASM, whose workers suspend at every host call. */
  streamAsyncCalls?: boolean
  /** Ignored by WASM, which only prewarms `minProcesses`. */
  preWarm?: number
}

/** Applies the same public pool options to both worker backends. */
export function createWorkerPoolFromFactory(
  factory: WorkerFactory,
  options: WasmPoolOptions,
  concurrency: number,
): Promise<Monty> {
  if (options.language !== undefined && options.language !== 'python') {
    throw new Error(`the WASM worker runs Python only; a '${options.language}' pool needs the native binary`)
  }
  if (options.executionClock === 'cpu') {
    throw new TypeError('WebAssembly workers require executionClock: wall')
  }
  if (options.executionClock !== undefined && options.executionClock !== 'wall') {
    throw new TypeError("executionClock must be 'wall' or 'cpu'")
  }
  return WorkerPool.create(factory, {
    minWorkers: options.minProcesses,
    maxWorkers: options.maxProcesses ?? concurrency,
    maxCheckoutsPerWorker: options.maxCheckoutsPerWorker,
    checkoutTimeoutMs: seconds(options.checkoutTimeout, 'checkoutTimeout'),
    feedDurationLimitGraceMs:
      options.feedDurationLimitGrace === null
        ? null
        : seconds(options.feedDurationLimitGrace ?? 1, 'feedDurationLimitGrace'),
    turnDurationLimitGraceMs:
      options.turnDurationLimitGrace === null
        ? null
        : seconds(options.turnDurationLimitGrace ?? 1, 'turnDurationLimitGrace'),
  })
}

/** Validates the channel's independent hard per-request deadline. */
export function workerChannelOptions(options: WasmPoolOptions): WorkerChannelOptions {
  return { requestTimeoutMs: seconds(options.requestTimeout, 'requestTimeout') }
}

/** Converts public seconds to validated host timer milliseconds. */
function seconds(value: number | undefined, name: string): number | undefined {
  return timeoutOption(value === undefined ? undefined : value * 1000, name)
}
