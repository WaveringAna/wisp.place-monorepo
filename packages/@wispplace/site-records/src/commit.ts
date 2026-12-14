import type { FsDirectory, SubfsRecord } from '@wispplace/fs-utils/site-tree'
import {
	asSiteRecordsError,
	isSwapConflict,
	SiteRecordsError,
	type SiteRecordsStep,
	throwIfAborted,
	upstreamStatus,
} from './errors'
import { planManifest } from './plan'
import type { SiteRepo, WrittenRecord } from './ports'
import {
	cleanupGeneratedSubfs,
	createManifest,
	FS_COLLECTION,
	SUBFS_COLLECTION,
	subfsUri,
	type WarningSink,
} from './records'
import { nextTid } from './util'

export interface CommitOptions {
	signal?: AbortSignal
	onWarning?: WarningSink
	/** Called as planning starts and again as the root write starts. */
	onPhase?: (phase: 'planning' | 'committing') => void
}

export interface Commit {
	record: WrittenRecord
	/** `at://` subjects of the SubFS records this commit wrote and its root references. */
	referencedSubfs: ReadonlySet<string>
}

/**
 * Split the tree into SubFS records as needed and write the root manifest with
 * a compare-and-swap on `expectedRootCid` (`null`: the site must not exist).
 * On failure the SubFS records written here are deleted, unless a committed
 * root references them (a root write that reported failure may have landed)
 * or the signal fired (shutdown must not start more PDS calls; unreferenced
 * records are harmless).
 */
export async function commitSite<Blob>(
	repo: SiteRepo<Blob>,
	siteName: string,
	root: FsDirectory<Blob>,
	fileCount: number,
	expectedRootCid: string | null,
	options: CommitOptions = {},
): Promise<Commit> {
	const { signal, onWarning, onPhase } = options
	throwIfAborted(signal)
	const created = new Set<string>()
	const referencedSubfs = new Set<string>()
	const writeSubfs = async (record: SubfsRecord<Blob>): Promise<string> => {
		throwIfAborted(signal)
		const rkey = nextTid()
		created.add(rkey)
		await repo.putRecord(SUBFS_COLLECTION, rkey, record, { signal })
		throwIfAborted(signal)
		const uri = subfsUri(repo.did, rkey)
		referencedSubfs.add(uri)
		return uri
	}

	let step: SiteRecordsStep = 'write_subfs'
	try {
		onPhase?.('planning')
		const plannedRoot = await planManifest(siteName, root, fileCount, writeSubfs)
		throwIfAborted(signal)
		onPhase?.('committing')
		step = 'commit'
		const record = await repo.putRecord(FS_COLLECTION, siteName, createManifest(siteName, plannedRoot, fileCount), {
			signal,
			swapRecord: expectedRootCid,
		})
		return { record, referencedSubfs }
	} catch (error) {
		if (!signal?.aborted) await cleanupGeneratedSubfs(repo, siteName, created, onWarning)
		throwIfAborted(signal)
		if (step === 'commit' && !(error instanceof SiteRecordsError) && isSwapConflict(error)) {
			throw new SiteRecordsError('conflict', { step, status: upstreamStatus(error), cause: error })
		}
		throw asSiteRecordsError(error, step)
	}
}
