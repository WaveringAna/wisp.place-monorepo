import { walkOwnedSubfs } from '@wispplace/atproto-utils/subfs-refs'
import type { FsDirectory } from '@wispplace/fs-utils/site-tree'
import {
	failed,
	invalid,
	isRecordMissing,
	isSwapConflict,
	SiteRecordsError,
	throwIfAborted,
	upstreamStatus,
} from './errors'
import { isValidSiteName } from './files'
import type { SiteRepo } from './ports'
import {
	deleteSubfsRecords,
	FS_COLLECTION,
	MAX_OWNED_SUBFS_RECORDS,
	recordRoot,
	SETTINGS_COLLECTION,
	SUBFS_COLLECTION,
	SUBFS_CONCURRENCY,
	type WarningSink,
} from './records'

export interface RemoveSiteOptions<Blob> {
	repo: SiteRepo<Blob>
	siteName: string
	signal?: AbortSignal
	onWarning?: WarningSink
	/** Also delete the site's `place.wisp.settings` record. Defaults to true. */
	settings?: boolean
}

export interface RemoveSiteResult {
	/** Whether a root record was found (false: nothing was there, or it could not be read). */
	existed: boolean
	/** Owned SubFS records deleted. */
	subfsDeleted: number
	/** Owned SubFS records that could not be deleted (reported as warnings). */
	subfsFailed: number
	/** Whether the settings delete succeeded (it also succeeds when there was none). */
	settingsRemoved: boolean
}

/**
 * Delete the site `siteName` from the repo: the root first, so the site stops
 * resolving before anything it references goes; then the SubFS records it
 * owned, nested chunks included; then its settings, so a later site with the
 * same name does not inherit them. When the root was read, its delete is a
 * compare-and-swap, so a deploy that lands in between fails this with
 * `conflict` instead of leaving its new records orphaned. A root that cannot
 * be read is still deleted (without the swap); only the root delete failing
 * fails the operation. SubFS and settings failures are warnings.
 */
export async function removeSite<Blob>(options: RemoveSiteOptions<Blob>): Promise<RemoveSiteResult> {
	const { repo, siteName, signal, onWarning } = options
	if (!isValidSiteName(siteName)) throw invalid('site_name')
	throwIfAborted(signal)

	let rootCid: string | undefined
	let ownedSubfs: string[] = []
	try {
		const record = await repo.getRecord(FS_COLLECTION, siteName, { signal })
		rootCid = typeof record.cid === 'string' && record.cid.length > 0 ? record.cid : undefined
		const root = recordRoot<FsDirectory<Blob>>(record.value)
		if (root) {
			ownedSubfs = await walkOwnedSubfs<FsDirectory<Blob>>(
				root,
				repo.did,
				async (rkey) => {
					try {
						return recordRoot<FsDirectory<Blob>>((await repo.getRecord(SUBFS_COLLECTION, rkey, { signal })).value)
					} catch {
						return null
					}
				},
				{ maxRecords: MAX_OWNED_SUBFS_RECORDS, maxConcurrentFetches: SUBFS_CONCURRENCY },
			)
		}
	} catch (cause) {
		throwIfAborted(signal)
		if (!isRecordMissing(cause)) onWarning?.({ kind: 'site_record_unreadable', status: upstreamStatus(cause), cause })
	}
	throwIfAborted(signal)

	try {
		await repo.deleteRecord(FS_COLLECTION, siteName, { signal, ...(rootCid && { swapRecord: rootCid }) })
	} catch (error) {
		throwIfAborted(signal)
		if (rootCid && isSwapConflict(error)) {
			throw new SiteRecordsError('conflict', { step: 'delete_root', status: upstreamStatus(error), cause: error })
		}
		throw failed('delete_root', error)
	}

	const subfsDeleted = await deleteSubfsRecords(repo, ownedSubfs, 'subfs_delete_failed', onWarning)

	let settingsRemoved = false
	if (options.settings !== false) {
		try {
			await repo.deleteRecord(SETTINGS_COLLECTION, siteName)
			settingsRemoved = true
		} catch (cause) {
			onWarning?.({ kind: 'settings_delete_failed', status: upstreamStatus(cause), cause })
		}
	}

	return {
		existed: rootCid !== undefined,
		subfsDeleted,
		subfsFailed: ownedSubfs.length - subfsDeleted,
		settingsRemoved,
	}
}
