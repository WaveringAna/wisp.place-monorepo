import { extractBlobMap } from '@wispplace/atproto-utils/blob-ref'
import {
	DEFAULT_SUBFS_EXPANSION_LIMITS,
	extractSubfsUris,
	type SubfsTreeDirectory,
	walkOwnedSubfs,
} from '@wispplace/atproto-utils/subfs-refs'
import type { FsDirectory, FsRecord } from '@wispplace/fs-utils/site-tree'
import { failed, isRecordMissing, isRecordNotFound, throwIfAborted } from './errors'
import type { SiteRepo, SiteRepoReader } from './ports'
import { runBounded } from './util'

export const FS_COLLECTION = 'place.wisp.fs'
export const SUBFS_COLLECTION = 'place.wisp.subfs'
export const SETTINGS_COLLECTION = 'place.wisp.settings'

/** How many SubFS records a site may own, and how many are fetched or deleted at once. */
export const MAX_OWNED_SUBFS_RECORDS = DEFAULT_SUBFS_EXPANSION_LIMITS.maxRecords
export const SUBFS_CONCURRENCY = DEFAULT_SUBFS_EXPANSION_LIMITS.maxConcurrentFetches

/**
 * Something the operation got past but a caller may want to log. `kind` names
 * what happened and is safe to log; `cause` is the raw thrown value and may
 * carry upstream text, so log it with care.
 */
export interface SiteRecordsWarning {
	kind:
		| 'subfs_reuse_fetch_failed'
		| 'subfs_cleanup_failed'
		| 'subfs_detached_cleanup_failed'
		| 'blob_upload_failed'
		| 'site_record_unreadable'
		| 'subfs_delete_failed'
		| 'settings_delete_failed'
	rkey?: string
	/** Display label of the file involved. */
	path?: string
	status?: number
	cause?: unknown
}

export type WarningSink = (warning: SiteRecordsWarning) => void

export function subfsUri(did: string, rkey: string): string {
	return `at://${did}/${SUBFS_COLLECTION}/${rkey}`
}

function isDirectory(value: unknown): value is SubfsTreeDirectory {
	return typeof value === 'object' && value !== null && Array.isArray((value as { entries?: unknown }).entries)
}

/**
 * The `root` directory of a record value. Null when the value has no root;
 * throws when it has one that is not a directory.
 */
export function recordRoot<Directory>(value: unknown): Directory | null {
	if (!value || typeof value !== 'object' || !('root' in value)) return null
	const root = (value as { root: unknown }).root
	if (!isDirectory(root)) throw new Error('Record root is not a directory')
	return root as Directory
}

export function createManifest<Blob>(siteName: string, root: FsDirectory<Blob>, fileCount: number): FsRecord<Blob> {
	return { $type: FS_COLLECTION, site: siteName, root, fileCount, createdAt: new Date().toISOString() }
}

function validRecordCid(cid: unknown): string {
	if (typeof cid !== 'string' || cid.length === 0 || cid.length > 256) throw new Error('Invalid record CID')
	return cid
}

/** What a deploy needs to know about the site it replaces. */
export interface ExistingSite<Blob> {
	/** The current root record CID, or null when there is no site yet. */
	rootCid: string | null
	/** Every file the current site serves from this repo, by path. */
	blobs: Map<string, { blobRef: Blob; cid: string }>
	/** Rkeys of this repo's own SubFS records the current site uses, nested chunks included. */
	ownedSubfs: string[]
}

/**
 * Read the current site at `siteName`: its root CID for the compare-and-swap,
 * and the blobs it already serves for reuse. Fails closed: only a missing
 * record means "no site"; any other read failure stops the operation before
 * anything is written. An owned SubFS record that cannot be read only costs
 * reuse; its rkey is still reported so it is cleaned up after the next commit.
 */
export async function loadExistingSite<Blob>(
	repo: SiteRepoReader<Blob>,
	siteName: string,
	options: { signal?: AbortSignal; onWarning?: WarningSink } = {},
): Promise<ExistingSite<Blob>> {
	const { signal, onWarning } = options
	let record: { cid: string; value: unknown }
	try {
		record = await repo.getRecord(FS_COLLECTION, siteName, { signal })
	} catch (error) {
		throwIfAborted(signal)
		if (isRecordMissing(error)) return { rootCid: null, blobs: new Map(), ownedSubfs: [] }
		throw failed('read_existing', error)
	}
	throwIfAborted(signal)
	try {
		const rootCid = validRecordCid(record.cid)
		const root = recordRoot<FsDirectory<Blob>>(record.value)
		if (!root) return { rootCid, blobs: new Map(), ownedSubfs: [] }
		const blobs = extractBlobMap(root)
		const ownedSubfs = await walkOwnedSubfs<FsDirectory<Blob>>(
			root,
			repo.did,
			async (rkey) => {
				try {
					return recordRoot<FsDirectory<Blob>>((await repo.getRecord(SUBFS_COLLECTION, rkey, { signal })).value)
				} catch (cause) {
					onWarning?.({ kind: 'subfs_reuse_fetch_failed', rkey, cause })
					return null
				}
			},
			{
				visit: (subfsRoot, mountPath) => {
					for (const [path, blob] of extractBlobMap(subfsRoot, mountPath)) blobs.set(path, blob)
				},
				maxRecords: MAX_OWNED_SUBFS_RECORDS,
				maxConcurrentFetches: SUBFS_CONCURRENCY,
			},
		)
		throwIfAborted(signal)
		return { rootCid, blobs, ownedSubfs }
	} catch (error) {
		throwIfAborted(signal)
		throw failed('read_existing', error)
	}
}

/**
 * Whether no committed root references any of `generated`. Deleting is only
 * safe when the answer is a definite yes: a root write that timed out may
 * still have landed, and then the "failed" deploy is live and needs them.
 */
async function generatedSubfsAreUnreferenced(
	repo: SiteRepoReader<unknown>,
	siteName: string,
	generated: ReadonlySet<string>,
): Promise<boolean> {
	try {
		const root = recordRoot<SubfsTreeDirectory>((await repo.getRecord(FS_COLLECTION, siteName)).value)
		if (!root) return false
		return !extractSubfsUris(root).some((reference) => generated.has(reference.uri))
	} catch (error) {
		return isRecordNotFound(error)
	}
}

/** Delete SubFS records an operation wrote before failing, unless a committed root uses them. */
export async function cleanupGeneratedSubfs(
	repo: SiteRepo<unknown>,
	siteName: string,
	rkeys: ReadonlySet<string>,
	onWarning?: WarningSink,
): Promise<void> {
	if (rkeys.size === 0) return
	const generated = new Set(Array.from(rkeys, (rkey) => subfsUri(repo.did, rkey)))
	if (!(await generatedSubfsAreUnreferenced(repo, siteName, generated))) return
	await deleteSubfsRecords(repo, [...rkeys], 'subfs_cleanup_failed', onWarning)
}

/**
 * After a commit, delete the SubFS records the replaced root used and the new
 * one does not. Writers never reuse an old SubFS record, and the root
 * compare-and-swap guarantees `previous` came from the root that was replaced,
 * so nothing still references them. Failures are only reported: the site is
 * already live. Returns how many were deleted.
 */
export async function deleteDetachedSubfs(
	repo: SiteRepo<unknown>,
	previous: readonly string[],
	referenced: ReadonlySet<string>,
	onWarning?: WarningSink,
): Promise<number> {
	const detached = previous.filter((rkey) => !referenced.has(subfsUri(repo.did, rkey)))
	return await deleteSubfsRecords(repo, detached, 'subfs_detached_cleanup_failed', onWarning)
}

export async function deleteSubfsRecords(
	repo: SiteRepo<unknown>,
	rkeys: readonly string[],
	failureKind: SiteRecordsWarning['kind'],
	onWarning?: WarningSink,
): Promise<number> {
	let deleted = 0
	await runBounded(rkeys, SUBFS_CONCURRENCY, async (rkey) => {
		try {
			await repo.deleteRecord(SUBFS_COLLECTION, rkey)
			deleted++
		} catch (cause) {
			onWarning?.({ kind: failureKind, rkey, cause })
		}
	})
	return deleted
}
