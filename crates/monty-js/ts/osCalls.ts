// Types of the calls an `os` handler receives, maintained by hand. A test checks
// `OS_FUNCTION_NAMES` against the calls declared in crates/monty-types.
import type { MontyDate, MontyDateTime, MontyFileHandle, MontyTimeZone, StatResult } from './types.js'

/** Every OS call an `os` handler can receive. */
export const OS_FUNCTION_NAMES = [
  'Path.exists',
  'Path.is_file',
  'Path.is_dir',
  'Path.is_symlink',
  'Path.read_text',
  'Path.read_bytes',
  'Path.stat',
  'Path.iterdir',
  'Path.scan',
  'Path.resolve',
  'Path.absolute',
  'Path.write_text',
  'Path.append_text',
  'Path.write_bytes',
  'Path.append_bytes',
  'Path.write_bytes_at',
  'open',
  'Path.create_exclusive',
  'Path.mkdir',
  'Path.unlink',
  'Path.rmdir',
  'Path.rename',
  'os.getenv',
  'os.environ',
  'date.today',
  'datetime.now',
  'os.urandom',
  'time.time',
  'time.sleep',
  'asyncio.sleep',
] as const

/** Name of every OS call an `os` handler can receive. */
export type OsFunctionName = (typeof OS_FUNCTION_NAMES)[number]

/** The `open()` modes the sandbox sends. */
type FileMode = 'r' | 'rb' | 'r+' | 'rb+' | 'w' | 'wb' | 'w+' | 'wb+' | 'a' | 'ab' | 'a+' | 'ab+'

/** The `time` function that asked for the clock. */
type TimeCaller =
  | 'time.time'
  | 'time.time_ns'
  | 'time.monotonic'
  | 'time.monotonic_ns'
  | 'time.perf_counter'
  | 'time.perf_counter_ns'
  | 'time.gmtime'
  | 'time.localtime'
  | 'time.asctime'
  | 'time.ctime'
  | 'time.strftime'

type NoKwargs = Record<string, never>

/** The positional `args` and keyword `kwargs` each OS call delivers to an `os` handler. */
export interface OsCallArgs {
  'Path.exists': { args: [path: string]; kwargs: NoKwargs }
  'Path.is_file': { args: [path: string]; kwargs: NoKwargs }
  'Path.is_dir': { args: [path: string]; kwargs: NoKwargs }
  'Path.is_symlink': { args: [path: string]; kwargs: NoKwargs }
  'Path.read_text': { args: [path: string]; kwargs: NoKwargs }
  'Path.read_bytes': { args: [path: string]; kwargs: NoKwargs }
  'Path.stat': { args: [path: string]; kwargs: NoKwargs }
  'Path.iterdir': { args: [path: string]; kwargs: NoKwargs }
  'Path.scan': {
    args: [path: string]
    kwargs: {
      max_depth: number | null
      follow_symlinks: boolean
      pattern: string[] | null
      case_sensitive: boolean | null
      recurse_symlinks: boolean
    }
  }
  'Path.resolve': { args: [path: string]; kwargs: NoKwargs }
  'Path.absolute': { args: [path: string]; kwargs: NoKwargs }
  'Path.write_text': { args: [path: string, data: string]; kwargs: NoKwargs }
  'Path.append_text': { args: [path: string, data: string]; kwargs: NoKwargs }
  'Path.write_bytes': { args: [path: string, data: Uint8Array]; kwargs: NoKwargs }
  'Path.append_bytes': { args: [path: string, data: Uint8Array]; kwargs: NoKwargs }
  'Path.write_bytes_at': { args: [path: string, offset: number | bigint, data: Uint8Array]; kwargs: NoKwargs }
  open: { args: [path: string, mode: FileMode]; kwargs: NoKwargs }
  'Path.create_exclusive': { args: [path: string, mode: FileMode]; kwargs: { permissions: number } }
  'Path.mkdir': { args: [path: string]; kwargs: { parents: boolean; exist_ok: boolean } }
  'Path.unlink': { args: [path: string]; kwargs: NoKwargs }
  'Path.rmdir': { args: [path: string]; kwargs: NoKwargs }
  'Path.rename': { args: [src: string, dst: string]; kwargs: NoKwargs }
  /** `default_` is the call's default, for the handler to return when `key` is unset. */
  'os.getenv': { args: [key: string, default_: unknown]; kwargs: NoKwargs }
  'os.environ': { args: []; kwargs: NoKwargs }
  'date.today': { args: []; kwargs: NoKwargs }
  'datetime.now': { args: [tz: MontyTimeZone | null]; kwargs: NoKwargs }
  'os.urandom': { args: [size: number | bigint]; kwargs: NoKwargs }
  'time.time': { args: [caller: TimeCaller]; kwargs: NoKwargs }
  'time.sleep': { args: [seconds: number]; kwargs: NoKwargs }
  'asyncio.sleep': { args: [seconds: number]; kwargs: NoKwargs }
}

/** The reply each OS call expects from an `os` handler. The sandbox does not check every reply. */
export interface OsCallReplies {
  'Path.exists': boolean
  'Path.is_file': boolean
  'Path.is_dir': boolean
  'Path.is_symlink': boolean
  'Path.read_text': string
  'Path.read_bytes': Uint8Array
  'Path.stat': StatResult
  'Path.iterdir': string[]
  'Path.scan': [path: string, isDir: boolean, isFile: boolean, isSymlink: boolean][]
  'Path.resolve': string
  'Path.absolute': string
  'Path.write_text': number | bigint
  'Path.append_text': number | bigint
  'Path.write_bytes': number | bigint
  'Path.append_bytes': number | bigint
  'Path.write_bytes_at': number | bigint
  open: MontyFileHandle
  'Path.create_exclusive': MontyFileHandle
  'Path.mkdir': null | undefined
  'Path.unlink': null | undefined
  'Path.rmdir': null | undefined
  'Path.rename': null | undefined
  /** Any value: the handler applies the call's default. */
  'os.getenv': unknown
  'os.environ': Record<string, string> | Map<string, string>
  'date.today': MontyDate
  'datetime.now': MontyDateTime
  'os.urandom': Uint8Array
  'time.time': number
  'time.sleep': null | undefined
  'asyncio.sleep': null | undefined
}
