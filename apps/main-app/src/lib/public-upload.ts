import { createHash } from 'node:crypto'
import { gzip } from 'node:zlib'
import type { Agent, BlobRef } from '@atproto/api'
import { GZIP_COMPRESSION_LEVEL } from '@wispplace/constants'
import type { Directory } from '@wispplace/lexicons/types/place/wisp/fs'
import { createLogger } from '@wispplace/observability'
import {
	commitSite,
	createEmptySite,
	type DeployProgress,
	deploySite,
	type ExistingSite,
	type InvalidRule,
	loadExistingSite,
	prepareSiteFiles,
	type SiteCodec,
	type SiteFile,
	SiteRecordsError,
	type SiteRecordsWarning,
	type SiteRepo,
	type SkippedFile,
	selectSiteFiles,
} from '@wispplace/site-records'
import { completeUploadJob, failUploadJob, getUploadJob, updateJobProgress } from './upload-jobs'

/**
 * The dashboard's server-side upload path: an adapter that runs the
 * `@wispplace/site-records` deploy over the OAuth session's Agent, reports into
 * the upload job, and maps the library's error kinds to this API's statuses
 * and messages.
 */

const logger = createLogger('main-app')

export const INVALID_UPLOAD_MESSAGE = 'Invalid upload'
export const UPLOAD_TOO_LARGE_MESSAGE = 'Upload too large'
export const UPLOAD_BUSY_MESSAGE = 'Upload capacity reached'
export const UPLOAD_UNAVAILABLE_MESSAGE = 'Uploads are temporarily unavailable'
export const UPLOAD_CONFLICT_MESSAGE = 'Upload conflict. Please retry'
export const UPLOAD_FAILED_MESSAGE = 'Upload failed'

export class PublicUploadError extends Error {
	constructor(
		public readonly status: 400 | 409 | 413 | 429 | 500 | 503,
		message: string,
		/** Short machine-readable cause, safe to log (never contains user paths). */
		public readonly reason?: InvalidUploadReason,
	) {
		super(message)
		this.name = 'PublicUploadError'
	}
}

const INVALID_UPLOAD_REASONS: Record<InvalidRule, string> = {
	not_a_file: 'a form field was not a file',
	missing_path: 'a file has no path',
	unsupported_path: 'unsupported characters in a file path (\\, :, control characters, "./" or "//")',
	reserved_path: 'a file path uses a reserved name',
	duplicate_path: 'two files share a path, or a file has the same name as a folder',
	bad_size: 'a file reported an invalid size',
	size_mismatch: 'a file changed or was truncated while uploading',
	site_name: 'invalid site name',
	quota: 'could not determine the upload quota',
	wispignore_too_large: '.wispignore is too large',
	wispignore_too_many_patterns: '.wispignore has too many patterns',
	wispignore_unreadable: '.wispignore could not be parsed',
	same_site: 'a site cannot be copied onto itself',
}

export type InvalidUploadReason = InvalidRule

/**
 * A 400 that says which rule failed. It deliberately does not echo the
 * offending path back: the message names the rule, never user input.
 */
export function invalidUploadError(reason: InvalidUploadReason): PublicUploadError {
	return new PublicUploadError(400, `${INVALID_UPLOAD_MESSAGE}: ${INVALID_UPLOAD_REASONS[reason]}`, reason)
}

/** A request-time failure as this API reports it. */
export function publicUploadError(error: unknown): PublicUploadError {
	if (error instanceof PublicUploadError) return error
	if (!(error instanceof SiteRecordsError)) return new PublicUploadError(500, UPLOAD_FAILED_MESSAGE)
	if (error.kind === 'invalid' && error.rule) return invalidUploadError(error.rule)
	if (error.kind === 'too_large') return new PublicUploadError(413, UPLOAD_TOO_LARGE_MESSAGE)
	if (error.kind === 'conflict') return new PublicUploadError(409, UPLOAD_CONFLICT_MESSAGE)
	return new PublicUploadError(500, UPLOAD_FAILED_MESSAGE)
}

/** How a failed upload job is reported. An invalid file found mid-job keeps its 400 under the generic message. */
function jobFailure(error: unknown): { message: string; status: number } {
	const mapped = publicUploadError(error)
	if (mapped.status === 413) return { message: UPLOAD_TOO_LARGE_MESSAGE, status: 413 }
	if (mapped.status === 409) return { message: UPLOAD_CONFLICT_MESSAGE, status: 409 }
	return { message: UPLOAD_FAILED_MESSAGE, status: mapped.status }
}

export type ValidatedPublicUploadFile = SiteFile

/** Validate multipart metadata before any file body is read. */
export function validatePublicUploadFiles(
	files: readonly unknown[],
	maxLogicalBytes: number,
): ValidatedPublicUploadFile[] {
	try {
		return prepareSiteFiles(files, { maxTotalBytes: maxLogicalBytes })
	} catch (error) {
		throw publicUploadError(error)
	}
}

export async function selectPublicUploadFiles(files: readonly ValidatedPublicUploadFile[]): Promise<{
	files: ValidatedPublicUploadFile[]
	skippedFiles: SkippedFile[]
}> {
	try {
		const selected = await selectSiteFiles(files)
		return { files: selected.files, skippedFiles: selected.skipped }
	} catch (error) {
		throw publicUploadError(error)
	}
}

/**
 * The site-records repo port over an `@atproto/api` Agent. XRPC errors pass
 * through unwrapped: they carry the `status` and `error` the library reads.
 * Abort signals are not forwarded: an upload stops at its next checkpoint, and
 * a request already in flight finishes (as before the library existed), so
 * shutdown never leaves a write in an unknown state for its own reasons.
 */
export function agentSiteRepo(agent: Agent, did: string): SiteRepo<BlobRef> {
	const repo = agent.com.atproto.repo
	return {
		did,
		async getRecord(collection, rkey) {
			const { data } = await repo.getRecord({ repo: did, collection, rkey })
			return { cid: data.cid as string, value: data.value }
		},
		async putRecord(collection, rkey, record, options = {}) {
			const { data } = await repo.putRecord({
				repo: did,
				collection,
				rkey,
				record: record as Record<string, unknown>,
				...(options.swapRecord !== undefined && { swapRecord: options.swapRecord }),
			})
			return { uri: data.uri, cid: data.cid }
		},
		async deleteRecord(collection, rkey, options = {}) {
			await repo.deleteRecord({
				repo: did,
				collection,
				rkey,
				...(options.swapRecord !== undefined && { swapRecord: options.swapRecord }),
			})
		},
		async uploadBlob(bytes, mimeType) {
			const { data } = await repo.uploadBlob(bytes, { encoding: mimeType })
			return { blob: data.blob, cid: data.blob.ref.toString() }
		},
	}
}

/** Gzip at `GZIP_COMPRESSION_LEVEL` with node zlib, so blob bytes match every earlier deploy for reuse. */
export const nodeSiteCodec: SiteCodec = {
	gzip: (bytes) =>
		new Promise((resolve, reject) => {
			gzip(bytes, { level: GZIP_COMPRESSION_LEVEL }, (error, compressed) => {
				if (error) reject(error)
				else resolve(compressed)
			})
		}),
	sha256: async (bytes) => createHash('sha256').update(bytes).digest(),
}

// Our own transport failures, safe to log. PDS error messages are never logged: they can echo
// request details back.
const KNOWN_UPLOAD_FAILURES = new Set([
	'OAuth request timed out',
	'OAuth request body exceeds size limit',
	'OAuth response exceeds size limit',
	'OAuth request failed',
])

function uploadFailureCause(error: unknown): string {
	if (typeof error !== 'object' || error === null) return typeof error
	const code = (error as { code?: unknown }).code
	if (typeof code === 'string' && /^E[A-Z_]+$/.test(code)) return code
	const message = error instanceof Error ? error.message : ''
	if (KNOWN_UPLOAD_FAILURES.has(message)) return message
	const cause = (error as { cause?: unknown }).cause
	if (cause instanceof Error && KNOWN_UPLOAD_FAILURES.has(cause.message)) return cause.message
	return error instanceof Error ? error.name : 'unknown'
}

const WARNING_MESSAGES: Record<SiteRecordsWarning['kind'], string> = {
	subfs_reuse_fetch_failed: 'Failed to fetch an owned SubFS record for blob reuse',
	subfs_cleanup_failed: 'Failed to clean up a newly-created SubFS record',
	subfs_detached_cleanup_failed: 'Failed to delete a detached SubFS record',
	blob_upload_failed: 'PDS blob upload failed',
	site_record_unreadable: 'Could not read the site record before deleting it',
	subfs_delete_failed: 'Failed to delete a SubFS record of a deleted site',
	settings_delete_failed: 'Failed to delete the settings record of a deleted site',
}

/** Log a library warning without upstream text: the kind, the status, and a known-safe cause. */
export function logSiteRecordsWarning(warning: SiteRecordsWarning): void {
	logger.warn(WARNING_MESSAGES[warning.kind], {
		errorKind: warning.kind,
		...(warning.kind === 'blob_upload_failed' && {
			// The status falls back to 502 when no response came back; the cause says why.
			status: warning.status ?? 502,
			path: warning.path,
			cause: uploadFailureCause(warning.cause),
		}),
	})
}

function logLoadFailure(error: unknown): void {
	if (error instanceof SiteRecordsError && error.step === 'read_existing') {
		logger.warn('Unable to inspect existing manifest', { errorKind: 'existing_manifest_fetch_failed' })
	}
}

export async function loadExistingUploadState(
	agent: Agent,
	did: string,
	siteName: string,
): Promise<ExistingSite<BlobRef>> {
	try {
		return await loadExistingSite(agentSiteRepo(agent, did), siteName, { onWarning: logSiteRecordsWarning })
	} catch (error) {
		logLoadFailure(error)
		throw publicUploadError(error)
	}
}

/** Split and commit a finished tree with a compare-and-swap on `expectedRootCid` (`null`: must not exist). */
export async function commitPublicUploadManifest(
	agent: Agent,
	did: string,
	siteName: string,
	directory: Directory,
	totalFileCount: number,
	jobId?: string,
	signal?: AbortSignal,
	expectedRootCid: string | null = null,
) {
	try {
		return await commitSite(agentSiteRepo(agent, did), siteName, directory, totalFileCount, expectedRootCid, {
			signal,
			onWarning: logSiteRecordsWarning,
			onPhase: (phase) => {
				if (jobId) updateJobProgress(jobId, { phase: phase === 'planning' ? 'creating_manifest' : 'finalizing' })
			},
		})
	} catch (error) {
		throw publicUploadError(error)
	}
}

/** Replace or create `siteName` as a site without files. */
export async function createEmptyPublicSite(agent: Agent, did: string, siteName: string) {
	try {
		return await createEmptySite({ repo: agentSiteRepo(agent, did), siteName, onWarning: logSiteRecordsWarning })
	} catch (error) {
		logLoadFailure(error)
		throw publicUploadError(error)
	}
}

function isJobLive(jobId: string): boolean {
	const job = getUploadJob(jobId)
	return job !== undefined && job.status !== 'failed' && job.status !== 'completed'
}

/** Mirror the library's progress events into the upload job's progress fields. */
function reportProgress(jobId: string, event: DeployProgress): void {
	if (event.type === 'phase') {
		if (event.phase === 'uploading') updateJobProgress(jobId, { phase: 'compressing', totalFiles: event.totalFiles })
		else if (event.phase === 'planning') updateJobProgress(jobId, { phase: 'creating_manifest' })
		else if (event.phase === 'committing') updateJobProgress(jobId, { phase: 'finalizing' })
		return
	}
	const position = `${event.index + 1}/${event.total}: ${event.label}`
	const progress = getUploadJob(jobId)?.progress
	if (event.status === 'started') {
		updateJobProgress(jobId, { filesProcessed: event.index + 1, currentFile: position })
	} else if (event.status === 'reused') {
		updateJobProgress(jobId, { filesReused: (progress?.filesReused ?? 0) + 1, currentFile: `${position} (reused)` })
	} else {
		updateJobProgress(jobId, {
			filesUploaded: (progress?.filesUploaded ?? 0) + 1,
			currentFile: `${position} (uploaded)`,
		})
	}
}

/**
 * Run a deploy for an upload job and settle the job. Files go through one at
 * a time: each is held in memory from read to upload, and this server may be
 * holding several large multipart bodies already. The job stops at the next
 * checkpoint when `signal` fires or the job is no longer live.
 */
export async function processUploadInBackground(
	jobId: string,
	agent: Agent,
	did: string,
	siteName: string,
	files: ValidatedPublicUploadFile[],
	skippedFiles: SkippedFile[],
	signal?: AbortSignal,
): Promise<void> {
	const controller = new AbortController()
	const stop = () => controller.abort()
	signal?.addEventListener('abort', stop, { once: true })
	if (signal?.aborted || !isJobLive(jobId)) stop()
	try {
		const result = await deploySite({
			repo: agentSiteRepo(agent, did),
			codec: nodeSiteCodec,
			siteName,
			files,
			signal: controller.signal,
			concurrency: 1,
			onWarning: logSiteRecordsWarning,
			onProgress: (event) => {
				if (!isJobLive(jobId)) return stop()
				reportProgress(jobId, event)
			},
		})
		completeUploadJob(jobId, {
			success: true,
			uri: result.uri,
			cid: result.cid,
			fileCount: result.fileCount,
			siteName,
			skippedFiles,
			uploadedCount: files.length,
			hasFailures: false,
		})
	} catch (error) {
		logLoadFailure(error)
		logger.error('Public upload job failed', { errorKind: 'upload_failed' })
		const failure = jobFailure(error)
		failUploadJob(jobId, failure.message, failure.status)
	} finally {
		signal?.removeEventListener('abort', stop)
	}
}
