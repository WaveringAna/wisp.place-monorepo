/**
 * Writing wisp sites to an AT Protocol repository: deploy, copy and remove,
 * behind small ports so the same code runs on the server (over `@atproto/api`)
 * and in the browser (over atcute). Nothing reachable from here imports node
 * built-ins, `Buffer`, `@atproto/api` or mime-types.
 */

export type {
	FsDirectory,
	FsEntry,
	FsFileNode,
	FsRecord,
	JsonBlobRef,
	SubfsDirectory,
	SubfsRecord,
} from '@wispplace/fs-utils/site-tree'
export { type Commit, type CommitOptions, commitSite } from './commit'
export { type CopyPhase, type CopyProgress, type CopySiteOptions, type CopySiteResult, copySite } from './copy'
export {
	type CreateEmptySiteOptions,
	createEmptySite,
	type DeployOptions,
	type DeployPhase,
	type DeployProgress,
	type DeployResult,
	deploySite,
} from './deploy'
export {
	base64Bytes,
	base64FallbackEligible,
	blobUploadMimeType,
	MAX_GZIP_INPUT_BYTES,
	shouldGzip,
} from './encoding'
export {
	type InvalidRule,
	SiteRecordsError,
	type SiteRecordsErrorKind,
	type SiteRecordsStep,
} from './errors'
export {
	displayLabel,
	isValidSiteName,
	MAX_SKIPPED_FILES_REPORTED,
	MAX_WISPIGNORE_BYTES,
	MAX_WISPIGNORE_PATTERNS,
	type PrepareSiteFilesLimits,
	parseWispignore,
	prepareSiteFiles,
	type SelectedSiteFiles,
	type SiteFile,
	type SiteFileSource,
	type SkippedFile,
	selectSiteFiles,
} from './files'
export {
	INLINE_FILE_COUNT_TARGET,
	MAX_MANIFEST_SIZE,
	MAX_SUBFS_SIZE,
	ROOT_FILE_BATCH_SIZE,
	SUBFS_CHUNK_TARGET_SIZE,
} from './plan'
export {
	type DeleteRecordOptions,
	type PutRecordOptions,
	RepoError,
	type RequestOptions,
	type SiteBlobSource,
	type SiteCodec,
	type SiteCollection,
	type SiteRepo,
	type SiteRepoReader,
	type StoredRecord,
	type UploadedBlob,
	type WrittenRecord,
} from './ports'
export { type ExistingSite, loadExistingSite, type SiteRecordsWarning, type WarningSink } from './records'
export { type RemoveSiteOptions, type RemoveSiteResult, removeSite } from './remove'
