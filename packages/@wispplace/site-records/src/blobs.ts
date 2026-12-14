import { failed, isTooLarge, SiteRecordsError, throwIfAborted, upstreamStatus } from './errors'
import { displayLabel } from './files'
import type { SiteRepo, UploadedBlob } from './ports'
import type { WarningSink } from './records'
import { sleep } from './util'

const MAX_BLOB_UPLOAD_ATTEMPTS = 5

export function defaultRetryDelay(attempt: number): number {
	return Math.min(2_000 * 2 ** attempt, 16_000)
}

/** Statuses worth retrying a blob upload on: timeout, a PDS-side write race, rate limiting. */
function retryableStatus(status: number | undefined): boolean {
	return status === 408 || status === 409 || status === 429
}

export interface BlobUploadContext<Blob> {
	repo: SiteRepo<Blob>
	signal?: AbortSignal
	onWarning?: WarningSink
	retryDelayMs: (attempt: number) => number
}

/**
 * Upload one blob, retrying a few transient statuses with backoff. A size
 * refusal is `too_large`; anything else is reported once and fails the step.
 * `path` only labels the warning.
 */
export async function uploadBlobWithRetry<Blob>(
	context: BlobUploadContext<Blob>,
	bytes: Uint8Array,
	mimeType: string,
	path: string,
): Promise<UploadedBlob<Blob>> {
	const { repo, signal, onWarning, retryDelayMs } = context
	for (let attempt = 0; ; attempt++) {
		throwIfAborted(signal)
		try {
			const uploaded = await repo.uploadBlob(bytes, mimeType, { signal })
			throwIfAborted(signal)
			return uploaded
		} catch (error) {
			if (error instanceof SiteRecordsError) throw error
			throwIfAborted(signal)
			const status = upstreamStatus(error)
			if (isTooLarge(error)) throw new SiteRecordsError('too_large', { step: 'upload_blob', status, cause: error })
			if (retryableStatus(status) && attempt < MAX_BLOB_UPLOAD_ATTEMPTS - 1) {
				await sleep(retryDelayMs(attempt), signal)
				continue
			}
			onWarning?.({ kind: 'blob_upload_failed', path: displayLabel(path), status, cause: error })
			throw failed('upload_blob', error)
		}
	}
}
