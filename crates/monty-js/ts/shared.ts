// Public values and types shared by every backend; keep this module napi-free.

export type { CheckoutOptions, ResourceLimits } from './pool.js'
export {
  ClassInstance,
  ClassType,
  MontyClassProxy,
  type AttrPolicy,
  type BaseWrapperOptions,
  type ClassInstanceOptions,
  type ClassTypeOptions,
} from './classInstance.js'
export type {
  AssertMessageAnnotations,
  OsPolicy,
  DateTimeSource,
  RandomStart,
  SleepMode,
  TimeZone,
  TypeCheckFormat,
} from './options.js'
export {
  FunctionSnapshot,
  FutureSnapshot,
  MontyComplete,
  MontySession,
  NameLookupSnapshot,
  NOT_HANDLED,
  type ExternalFunction,
  type ExternalModules,
  type FeedOptions,
  type FeedStartOptions,
  type FutureResolution,
  type LoadSnapshotOptions,
  type OsCallback,
  type OsHandlerResult,
  type OsHandlers,
  type PrintCallback,
  type PrintTargetInput,
  type Snapshot,
} from './session.js'
export { ExternalModule } from './externalModule.js'
export { CollectString, CollectStreams, DEFAULT_MAX_PRINT_COLLECT_BYTES, type CollectedStreamEntry } from './print.js'
export {
  MontyCrashedError,
  MontyConfigurationError,
  MontyConnectError,
  MontyDisconnectError,
  MontyError,
  MontyRefusedError,
  MontyRuntimeError,
  MontyShutdown,
  MontySyntaxError,
  MontyTypingError,
  ProtocolError,
  type ExceptionInfo,
  type Frame,
  type SourceRange,
} from './errors.js'
export {
  type MontyDate,
  type MontyDateTime,
  type MontyDecimal,
  type MontyException,
  MontyFileHandle,
  type MontyFileHandleOptions,
  type MontyNamedTupleInput,
  type MontyTime,
  type MontyTimeDelta,
  type MontyTimeZone,
  type StatInt,
  StatResult,
  type StatResultFields,
  type StatResultOptions,
} from './types.js'
export type { OsCallArgs, OsCallReplies, OsFunctionName } from './osCalls.js'
