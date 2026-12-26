// JavaScript representations of Python types with no native JS equivalent.
// Internal markers let both transports preserve the exact Monty value kind,
// while public constructors hide that protocol detail from callers.

/** Marker object representing a Python `datetime.date`. */
export interface MontyDate {
  __monty_type__: 'Date'
  year: number
  month: number
  day: number
}

/** Marker object representing a Python `datetime.datetime`. */
export interface MontyDateTime {
  __monty_type__: 'DateTime'
  year: number
  month: number
  day: number
  hour: number
  minute: number
  second: number
  microsecond: number
  offsetSeconds?: number
  timezoneName?: string
}

/** Marker object representing a Python `datetime.time`. */
export interface MontyTime {
  __monty_type__: 'Time'
  hour: number
  minute: number
  second: number
  microsecond: number
  offsetSeconds?: number
  timezoneName?: string
  /** Disambiguates a repeated wall clock; Monty stores it but never reads it. */
  fold?: number
}

/** Marker object representing a Python `datetime.timedelta`. */
export interface MontyTimeDelta {
  __monty_type__: 'TimeDelta'
  days: number
  seconds: number
  microseconds: number
}

/**
 * Marker object representing a Python `decimal.Decimal`.
 *
 * `value` is the exact string form, `str(d)` in Python (`'1.20'`, `'1E+5'`, `'NaN'`);
 * pass it to a JS decimal library to compute with it. Sending one into the
 * sandbox parses `value` as `Decimal(value)` does.
 */
export interface MontyDecimal {
  __monty_type__: 'Decimal'
  value: string
}

/** Marker object representing a Python `datetime.timezone`. */
export interface MontyTimeZone {
  __monty_type__: 'TimeZone'
  offsetSeconds: number
  name?: string
}

/** Marker object representing a Python exception value. */
export interface MontyException {
  __monty_type__: 'Exception'
  excType: string
  message: string
  /** Whether `message` is a `KeyError`'s single string argument. */
  keyErrorString?: boolean
}

/** Optional keyword-style arguments for [`MontyFileHandle`]. */
export interface MontyFileHandleOptions {
  /** Initial character or byte position; defaults to zero. */
  position?: number
}

/**
 * Host-side handle to a file opened inside a Monty sandbox.
 *
 * This is a plain data holder, never a live host file descriptor. Return one
 * from an `open` OS callback so Monty can construct its sandboxed file object.
 */
export class MontyFileHandle {
  /** Virtual POSIX sandbox path, never a host path. */
  readonly path: string
  /** Canonical Python `open()` mode, such as `'r'`, `'rb'`, or `'w'`. */
  readonly mode: string
  /** Current character or byte position. */
  readonly position: number

  /** Constructs a file handle to return from an `open` OS callback. */
  constructor(path: string, mode: string, options: MontyFileHandleOptions = {}) {
    if (typeof path !== 'string') throw new TypeError('MontyFileHandle path must be a string')
    if (typeof mode !== 'string') throw new TypeError('MontyFileHandle mode must be a string')
    const position = options.position ?? 0
    validateFilePosition(position)

    this.path = path
    this.mode = canonicalFileMode(mode)
    this.position = position
    Object.defineProperty(this, '__monty_type__', { value: 'FileHandle' })
    Object.freeze(this)
  }

  /** Whether the mode opens the file in binary form. */
  get binary(): boolean {
    return this.mode.includes('b')
  }

  /** Whether the mode permits reads. */
  get readable(): boolean {
    return this.mode.startsWith('r') || this.mode.includes('+')
  }

  /** Whether the mode permits writes. */
  get writable(): boolean {
    return this.mode.startsWith('w') || this.mode.startsWith('a') || this.mode.includes('+')
  }

  /** Treats handles decoded by the native transport as instances too. */
  static [Symbol.hasInstance](value: unknown): boolean {
    return (
      typeof value === 'object' && value !== null && (value as Record<string, unknown>).__monty_type__ === 'FileHandle'
    )
  }
}

/** Canonicalizes the subset of Python file modes Monty supports. */
export function canonicalFileMode(mode: string): string {
  let update = false
  if (mode.length === 0) {
    throw new TypeError('Must have exactly one of create/read/write/append mode and at most one plus')
  }

  let action: string | undefined
  let binary = false
  let text = false
  for (const char of mode) {
    if (char === 'r' || char === 'w' || char === 'a') {
      if (action !== undefined) throw new TypeError('must have exactly one of create/read/write/append mode')
      action = char
    } else if (char === 'x') {
      throw new TypeError('exclusive creation mode is not supported')
    } else if (char === 'b') {
      if (binary) throw new TypeError('invalid mode: binary mode specified twice')
      binary = true
    } else if (char === 't') {
      if (text) throw new TypeError('invalid mode: text mode specified twice')
      text = true
    } else if (char === '+') {
      if (update) throw new TypeError("invalid mode: '+' specified twice")
      update = true
    } else {
      throw new TypeError(`invalid mode: '${char}'`)
    }
  }
  if (binary && text) throw new TypeError("can't have text and binary mode at once")
  if (action === undefined) {
    throw new TypeError('Must have exactly one of create/read/write/append mode and at most one plus')
  }
  if (update && !(action === 'w' && binary)) throw new TypeError("update modes ('+') are not yet supported")
  return `${action}${binary ? 'b' : ''}${update ? '+' : ''}`
}

/** Validates that a file position can cross the JavaScript boundary exactly. */
export function validateFilePosition(position: unknown): asserts position is number {
  if (typeof position !== 'number' || !Number.isSafeInteger(position) || position < 0) {
    throw new TypeError('MontyFileHandle position must be a non-negative safe integer')
  }
}

/**
 * Input-only marker object representing a Python named tuple crossing into the sandbox.
 *
 * `fieldNames` and `values` must have the same length, with non-empty unique field names.
 * Named tuples returned from the sandbox still decode as `__tuple__`-marked arrays in
 * JavaScript for backward compatibility. Use {@link StatResult} for the common `Path.stat`
 * OS callback reply.
 */
export interface MontyNamedTupleInput {
  __monty_type__: 'NamedTuple'
  typeName: string
  fieldNames: readonly string[]
  values: readonly unknown[]
}

const S_IFMT = 0o170000n
const S_IFREG = 0o100000n
const S_IFDIR = 0o040000n
const S_IFLNK = 0o120000n

/** Integer field type accepted by {@link StatResult} (including `bigint` from `fs.statSync(..., { bigint: true })`). */
export type StatInt = number | bigint

/** All ten fields of Python's `os.stat_result`. */
export interface StatResultFields {
  /** Protection and file type bits (e.g. `0o100644` for a regular file). Must be non-negative. */
  st_mode: StatInt
  /** Inode number; defaults to `0`. */
  st_ino?: StatInt
  /** Device identifier; defaults to `0`. */
  st_dev?: StatInt
  /** Number of hard links; defaults to `1`. Must be non-negative. */
  st_nlink?: StatInt
  /** User ID of owner; defaults to `0`. */
  st_uid?: StatInt
  /** Group ID of owner; defaults to `0`. */
  st_gid?: StatInt
  /** Total size in bytes; defaults to `0`. Must be non-negative. */
  st_size?: StatInt
  /** Time of last access as a Unix timestamp in seconds; defaults to `0`. */
  st_atime?: number
  /** Time of last modification as a Unix timestamp in seconds; defaults to `0`. */
  st_mtime?: number
  /** Time of last metadata change as a Unix timestamp in seconds; defaults to `0`. */
  st_ctime?: number
}

/** Options for {@link StatResult.fileStat}, {@link StatResult.dirStat}, and {@link StatResult.symlinkStat}. */
export interface StatResultOptions {
  /** Permission bits (e.g. `0o644`) or full mode including file type bits. */
  mode?: StatInt
  /** Modification timestamp in Unix seconds; defaults to `Date.now() / 1000`. */
  mtime?: number
}

/**
 * Immutable host-side `os.stat_result` named tuple to return from a `Path.stat` OS callback.
 *
 * Mirrors `pydantic_monty.StatResult` in the Python package so `os.stat()`,
 * `os.path.getsize()`, `os.path.getmtime()`, `os.path.samefile()`, `os.chdir()`,
 * and `file.seek(..., SEEK_END)` all receive a typed stat result with Python `float`
 * timestamps (`st_atime`, `st_mtime`, `st_ctime`).
 *
 * Instances are frozen and not intended to be subclassed.
 */
export class StatResult {
  readonly st_mode: StatInt
  readonly st_ino: StatInt
  readonly st_dev: StatInt
  readonly st_nlink: StatInt
  readonly st_uid: StatInt
  readonly st_gid: StatInt
  readonly st_size: StatInt
  readonly st_atime: number
  readonly st_mtime: number
  readonly st_ctime: number

  constructor(fields: StatResultFields) {
    if (typeof fields !== 'object' || fields === null) {
      throw new TypeError('StatResult fields must be an object')
    }
    this.st_mode = validateStatInt(fields.st_mode, 'st_mode', true)
    this.st_ino = validateStatInt(fields.st_ino === undefined ? 0 : fields.st_ino, 'st_ino', false)
    this.st_dev = validateStatInt(fields.st_dev === undefined ? 0 : fields.st_dev, 'st_dev', false)
    this.st_nlink = validateStatInt(fields.st_nlink === undefined ? 1 : fields.st_nlink, 'st_nlink', true)
    this.st_uid = validateStatInt(fields.st_uid === undefined ? 0 : fields.st_uid, 'st_uid', false)
    this.st_gid = validateStatInt(fields.st_gid === undefined ? 0 : fields.st_gid, 'st_gid', false)
    this.st_size = validateStatInt(fields.st_size === undefined ? 0 : fields.st_size, 'st_size', true)
    this.st_atime = validateStatFloat(fields.st_atime === undefined ? 0 : fields.st_atime, 'st_atime')
    this.st_mtime = validateStatFloat(fields.st_mtime === undefined ? 0 : fields.st_mtime, 'st_mtime')
    this.st_ctime = validateStatFloat(fields.st_ctime === undefined ? 0 : fields.st_ctime, 'st_ctime')

    Object.defineProperty(this, '__monty_type__', { value: 'StatResult' })
    Object.freeze(this)
  }

  /** Creates a `StatResult` for a regular file, adding `S_IFREG` if no file type bits are set. */
  static fileStat(size: StatInt, options: StatResultOptions = {}): StatResult {
    validateStatOptions(options)
    const rawMode = validateStatInt(options.mode === undefined ? 0o644 : options.mode, 'mode', true)
    const mode = applyFileType(rawMode, S_IFREG)
    const mtime = validateStatFloat(options.mtime === undefined ? Date.now() / 1000 : options.mtime, 'mtime')
    return new StatResult({
      st_mode: mode,
      st_nlink: 1,
      st_size: size,
      st_atime: mtime,
      st_mtime: mtime,
      st_ctime: mtime,
    })
  }

  /** Creates a `StatResult` for a directory, adding `S_IFDIR` if no file type bits are set. */
  static dirStat(options: StatResultOptions = {}): StatResult {
    validateStatOptions(options)
    const rawMode = validateStatInt(options.mode === undefined ? 0o755 : options.mode, 'mode', true)
    const mode = applyFileType(rawMode, S_IFDIR)
    const mtime = validateStatFloat(options.mtime === undefined ? Date.now() / 1000 : options.mtime, 'mtime')
    return new StatResult({
      st_mode: mode,
      st_nlink: 2,
      st_size: 4096,
      st_atime: mtime,
      st_mtime: mtime,
      st_ctime: mtime,
    })
  }

  /** Creates a `StatResult` for a symbolic link, adding `S_IFLNK` if no file type bits are set. */
  static symlinkStat(options: StatResultOptions = {}): StatResult {
    validateStatOptions(options)
    const rawMode = validateStatInt(options.mode === undefined ? 0o777 : options.mode, 'mode', true)
    const mode = applyFileType(rawMode, S_IFLNK)
    const mtime = validateStatFloat(options.mtime === undefined ? Date.now() / 1000 : options.mtime, 'mtime')
    return new StatResult({
      st_mode: mode,
      st_nlink: 1,
      st_size: 0,
      st_atime: mtime,
      st_mtime: mtime,
      st_ctime: mtime,
    })
  }
}

function validateStatOptions(options: unknown): asserts options is StatResultOptions {
  if (typeof options !== 'object' || options === null) {
    throw new TypeError('StatResult options must be an object')
  }
}

function applyFileType(rawMode: StatInt, fileType: bigint): StatInt {
  if (typeof rawMode === 'bigint') {
    return (rawMode & S_IFMT) === 0n ? rawMode | fileType : rawMode
  }
  const bits = BigInt(rawMode)
  return (bits & S_IFMT) === 0n ? Number(bits | fileType) : rawMode
}

function validateStatInt(value: unknown, field: string, nonNegative: boolean): StatInt {
  if (typeof value === 'bigint') {
    if (nonNegative && value < 0n) {
      throw new TypeError(`StatResult ${field} must be non-negative`)
    }
    return value
  }
  if (typeof value !== 'number' || !Number.isSafeInteger(value)) {
    throw new TypeError(`StatResult ${field} must be a safe integer or bigint`)
  }
  if (nonNegative && value < 0) {
    throw new TypeError(`StatResult ${field} must be non-negative`)
  }
  return value
}

function validateStatFloat(value: unknown, field: string): number {
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    throw new TypeError(`StatResult ${field} must be a finite number`)
  }
  return value
}
