export { LmcodeHarness } from './lmcode-harness';
export { Session } from './session';
export { LmcodeAuthFacade } from './auth';

export {
  applyCatalogProvider,
  catalogBaseUrl,
  catalogCachePath,
  catalogModelToAlias,
  catalogProviderModels,
  CatalogFetchError,
  DEFAULT_CATALOG_URL,
  fetchCatalog,
  inferWireType,
  loadBuiltInCatalog,
  loadCatalogCache,
  saveCatalogCache,
} from './catalog';
export type {
  ApplyCatalogProviderOptions,
  Catalog,
  CatalogModel,
  CatalogProviderEntry,
} from './catalog';

export {
  ErrorCodes,
  LmcodeError,
  type LmcodeErrorCode,
  type LmcodeErrorInfo,
  type LmcodeErrorOptions,
  type LmcodeErrorPayload,
  LMCODE_ERROR_INFO,
  fromLmcodeErrorPayload,
  isLmcodeError,
  toLmcodeErrorPayload,
} from '@lmcode-cli/agent-core';

// Diagnostic logging — public surface only.
// RootLogger / getRootLogger / LoggingConfig stay inside agent-core.
export {
  flushDiagnosticLogs,
  log,
  normalizeWorkDir,
  redact,
  resolveGlobalLogPath,
  resolveLmcodeHome,
} from '@lmcode-cli/agent-core';
export type { LogContext, LogLevel, LogPayload, Logger } from '@lmcode-cli/agent-core';

// Experimental feature flags — types only. Resolved values come from
// `LmcodeHarness.getExperimentalFlags()` over RPC, not from a re-exported runtime value.
export type {
  ExperimentalFlagMap,
  FlagDefinition,
  FlagDefinitionInput,
  FlagId,
  FlagSurface,
} from '@lmcode-cli/agent-core';
export type { GoalSnapshotData } from '@lmcode-cli/agent-core';

// Desktop computer use — the values an application surface needs to report
// driver availability and to run the vendor installer. Re-exported so apps do
// not reimplement platform paths or install commands.
export {
  COMPUTER_USE_PERMISSION_MODES,
  computerUseInstallRecipe,
  computerUseProviders,
  detectComputerUseDriver,
} from '@lmcode-cli/agent-core';
export type {
  ComputerUseInstallRecipe,
  ComputerUsePermissionMode,
  ComputerUseProviderDescriptor,
  ComputerUseProviderId,
  ComputerUseStatus,
} from '@lmcode-cli/agent-core';

// Office / PDF document extraction — shared across CLI and Desktop.
export {
  DEFAULT_DOCUMENT_TEXT_BUDGET_BYTES,
  DOCUMENT_ATTACHMENT_LIMIT_BYTES,
  detectDocumentFormat,
  extractDocumentText,
  extractDocumentTextFromBuffer,
} from '@lmcode-cli/agent-core';
export type {
  DocumentDetection,
  DocumentSourceFormat,
  ExtractedDocumentText,
} from '@lmcode-cli/agent-core';

// Headless browser & orphaned process reclamation — shared across CLI and Desktop.
export {
  closeAllValidationBrowsers,
  isHeadlessBrowserBackgroundCommand,
  isHeadlessBrowserCommand,
  reapOrphanedHeadlessBrowsers,
} from '@lmcode-cli/agent-core';
export type { ReapHeadlessOptions, ReapHeadlessResult } from '@lmcode-cli/agent-core';

export * from './events';
export type * from './types';
