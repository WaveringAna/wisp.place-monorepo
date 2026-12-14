import { extractBlobCid, extractBlobMimeType } from '@wispplace/atproto-utils/blob-ref'
import { extractSubfsUris, ownedSubfsRkey } from '@wispplace/atproto-utils/subfs-refs'
import { type BlobUploadContext, defaultRetryDelay, uploadBlobWithRetry } from './blobs'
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
import type { SiteBlobSource, SiteRepo, SiteRepoReader, StoredRecord } from './ports'
import {
	cleanupGeneratedSubfs,
	deleteDetachedSubfs,
	FS_COLLECTION,
	loadExistingSite,
	MAX_OWNED_SUBFS_RECORDS,
	recordRoot,
	SETTINGS_COLLECTION,
	SUBFS_COLLECTION,
	SUBFS_CONCURRENCY,
	subfsUri,
	type WarningSink,
} from './records'
import { nextTid, runBounded } from './util'

export type CopyPhase =
	/** Reading the source site, its SubFS records and settings, and the destination site. */
	| 'loading'
	/** Copying blobs (one `blob` event each). */
	| 'transferring'
	/** Writing the SubFS records in the destination. */
	| 'writing'
	/** Writing the destination root manifest. */
	| 'committing'
	/** Deleting SubFS records of the destination site that was replaced. */
	| 'cleanup'
	/** Copying the settings record. */
	| 'settings'

export type CopyProgress =
	| { type: 'phase'; phase: CopyPhase; totalBlobs: number }
	| {
			type: 'blob'
			/** `started` first for every blob; then `copied` (downloaded and uploaded) or `reused` (already in the destination site). */
			status: 'started' | 'copied' | 'reused'
			index: number
			total: number
			/** A path that uses the blob, for display. */
			label: string
	  }

export interface CopySiteOptions<SourceBlob, Blob> {
	/** Only read: nothing is ever written to or deleted from the source. */
	source: SiteRepoReader<SourceBlob> & SiteBlobSource
	destination: SiteRepo<Blob>
	siteName: string
	/** The rkey in the destination. Defaults to `siteName`. */
	targetSiteName?: string
	/**
	 * What a site already at the target means: `refuse` fails with `conflict`
	 * before anything is written; `replace` overwrites it (compare-and-swap on
	 * the root read at the start) and reuses its blobs.
	 */
	ifExists: 'refuse' | 'replace'
	signal?: AbortSignal
	onProgress?: (event: CopyProgress) => void
	onWarning?: WarningSink
	/** Blobs in flight at once (each is held in memory). Defaults to 1. */
	concurrency?: number
	retryDelayMs?: (attempt: number) => number
}

export interface CopySiteResult {
	uri: string
	cid: string
	/** Distinct blobs downloaded from the source and uploaded to the destination. */
	blobsCopied: number
	/** Distinct blobs the replaced destination site already had. */
	blobsReused: number
	/** SubFS records written in the destination. */
	subfsWritten: number
	/** Whether a settings record was copied (`false`: the source had none, and the destination's is left alone). */
	settingsCopied: boolean
	/** SubFS records of the replaced destination site deleted after the commit. */
	detachedSubfsDeleted: number
}

interface TreeNode {
	type?: unknown
	blob?: unknown
	subject?: unknown
	entries?: unknown
}

interface TreeDirectory {
	entries: Array<{ name: string; node: object }>
}

interface SourceRecord {
	value: Record<string, unknown>
	root: TreeDirectory
}

interface BlobToCopy {
	key: string
	cid: string
	mimeType: string
	label: string
}

const OCTET_STREAM = 'application/octet-stream'

function blobKey(cid: string, mimeType: string): string {
	return `${cid} ${mimeType}`
}

function readRecord(record: StoredRecord): SourceRecord {
	const root = recordRoot<TreeDirectory>(record.value)
	if (!root) throw new Error('Record has no root')
	return { value: record.value as Record<string, unknown>, root }
}

async function readSourceRecord(
	source: SiteRepoReader<unknown>,
	collection: typeof FS_COLLECTION | typeof SUBFS_COLLECTION,
	rkey: string,
	signal?: AbortSignal,
): Promise<SourceRecord> {
	try {
		return readRecord(await source.getRecord(collection, rkey, { signal }))
	} catch (error) {
		throwIfAborted(signal)
		throw failed('read_source', error)
	}
}

function ownedReferences(root: TreeDirectory, did: string): string[] {
	return extractSubfsUris(root).flatMap((reference) => {
		const rkey = ownedSubfsRkey(reference.uri, did)
		return rkey ? [rkey] : []
	})
}

/** Every SubFS record of the source's own repo the site uses, read breadth-first; all must be readable. */
async function readSourceSubfs(
	source: SiteRepoReader<unknown>,
	root: TreeDirectory,
	signal?: AbortSignal,
): Promise<Map<string, SourceRecord>> {
	const records = new Map<string, SourceRecord>()
	let frontier = [...new Set(ownedReferences(root, source.did))]
	while (frontier.length > 0) {
		if (records.size + frontier.length > MAX_OWNED_SUBFS_RECORDS) throw failed('read_source')
		const batch = frontier
		frontier = []
		const read = new Array<SourceRecord>(batch.length)
		await runBounded(batch, SUBFS_CONCURRENCY, async (rkey, index) => {
			read[index] = await readSourceRecord(source, SUBFS_COLLECTION, rkey, signal)
		})
		for (const [index, rkey] of batch.entries()) records.set(rkey, read[index]!)
		for (const record of read) {
			for (const rkey of ownedReferences(record.root, source.did)) {
				if (!records.has(rkey) && !frontier.includes(rkey)) frontier.push(rkey)
			}
		}
	}
	return records
}

/** SubFS rkeys in write order: a record after every record it references. Fails on a cycle. */
function writeOrder(root: TreeDirectory, records: ReadonlyMap<string, SourceRecord>, did: string): string[] {
	const order: string[] = []
	const done = new Set<string>()
	const visiting = new Set<string>()
	const visit = (rkey: string) => {
		if (done.has(rkey)) return
		if (visiting.has(rkey)) throw failed('read_source')
		visiting.add(rkey)
		for (const child of ownedReferences(records.get(rkey)!.root, did)) visit(child)
		visiting.delete(rkey)
		done.add(rkey)
		order.push(rkey)
	}
	for (const rkey of ownedReferences(root, did)) visit(rkey)
	return order
}

function forEachFile(directory: TreeDirectory, path: string, visit: (blob: unknown, path: string) => void): void {
	for (const entry of directory.entries) {
		const node = entry.node as TreeNode
		const entryPath = path ? `${path}/${entry.name}` : entry.name
		if (node.type === 'file') visit(node.blob, entryPath)
		else if (node.type === 'directory' && Array.isArray(node.entries)) {
			forEachFile(node as TreeDirectory, entryPath, visit)
		}
	}
}

function blobsToCopy(directories: readonly TreeDirectory[]): BlobToCopy[] {
	const blobs = new Map<string, BlobToCopy>()
	for (const directory of directories) {
		forEachFile(directory, '', (blob, path) => {
			const cid = extractBlobCid(blob)
			if (!cid) throw failed('read_source')
			const mimeType = extractBlobMimeType(blob) ?? OCTET_STREAM
			const key = blobKey(cid, mimeType)
			if (!blobs.has(key)) blobs.set(key, { key, cid, mimeType, label: path })
		})
	}
	return [...blobs.values()]
}

/** A copy of `directory` with every file blob and owned SubFS subject swapped for its destination counterpart. */
function rewriteDirectory(
	directory: TreeDirectory,
	blobFor: (blob: unknown) => unknown,
	subjectFor: (subject: string) => string,
): TreeDirectory {
	return {
		...directory,
		entries: directory.entries.map((entry) => {
			const node = entry.node as TreeNode
			if (node.type === 'file') return { ...entry, node: { ...node, blob: blobFor(node.blob) } }
			if (node.type === 'subfs' && typeof node.subject === 'string') {
				return { ...entry, node: { ...node, subject: subjectFor(node.subject) } }
			}
			if (node.type === 'directory' && Array.isArray(node.entries)) {
				return { ...entry, node: rewriteDirectory(node as TreeDirectory, blobFor, subjectFor) }
			}
			return entry
		}),
	}
}

/**
 * Copy the site `siteName` from `source` to `destination` (for moving a site
 * between accounts). Every blob is downloaded from the source and uploaded to
 * the destination with its MIME type, and must come back with the same CID;
 * the site's own SubFS records are written anew (fresh TIDs, subjects pointing
 * at the destination, nested records before the records that reference them);
 * then the root is committed with a compare-and-swap and the settings record,
 * if any, is copied. SubFS subjects in other repositories are kept as they are.
 *
 * Nothing in the source is changed. A failed copy deletes the SubFS records it
 * wrote (unless a committed root uses them), so running it again with
 * `ifExists: 'replace'` is safe and reuses blobs a committed attempt left.
 */
export async function copySite<SourceBlob, Blob>(options: CopySiteOptions<SourceBlob, Blob>): Promise<CopySiteResult> {
	const { source, destination, siteName, signal, onProgress, onWarning } = options
	const targetSiteName = options.targetSiteName ?? siteName
	if (!isValidSiteName(siteName) || !isValidSiteName(targetSiteName)) throw invalid('site_name')
	if (source.did === destination.did && siteName === targetSiteName) throw invalid('same_site')
	let totalBlobs = 0
	const phase = (name: CopyPhase) => onProgress?.({ type: 'phase', phase: name, totalBlobs })

	throwIfAborted(signal)
	phase('loading')
	const existing = await loadExistingSite(destination, targetSiteName, { signal, onWarning })
	if (existing.rootCid !== null && options.ifExists === 'refuse') {
		throw new SiteRecordsError('conflict', { step: 'commit' })
	}
	let sourceRoot: SourceRecord
	try {
		sourceRoot = readRecord(await source.getRecord(FS_COLLECTION, siteName, { signal }))
	} catch (error) {
		throwIfAborted(signal)
		if (isRecordMissing(error)) throw new SiteRecordsError('not_found', { step: 'read_source', cause: error })
		throw failed('read_source', error)
	}
	const sourceSettings = await readSourceSettings(source, siteName, signal)
	const subfs = await readSourceSubfs(source, sourceRoot.root, signal)
	const order = writeOrder(sourceRoot.root, subfs, source.did)
	const blobs = blobsToCopy([sourceRoot.root, ...[...subfs.values()].map((record) => record.root)])
	totalBlobs = blobs.length

	phase('transferring')
	const reusable = new Map<string, Blob>()
	for (const { blobRef, cid } of existing.blobs.values()) {
		reusable.set(blobKey(cid, extractBlobMimeType(blobRef) ?? OCTET_STREAM), blobRef)
	}
	const context: BlobUploadContext<Blob> = {
		repo: destination,
		signal,
		onWarning,
		retryDelayMs: options.retryDelayMs ?? defaultRetryDelay,
	}
	const copied = new Map<string, Blob>()
	let blobsReused = 0
	await runBounded(blobs, options.concurrency ?? 1, async (blob, index) => {
		const event = { type: 'blob' as const, index, total: blobs.length, label: blob.label }
		onProgress?.({ ...event, status: 'started' })
		const reused = reusable.get(blob.key)
		if (reused !== undefined) {
			copied.set(blob.key, reused)
			blobsReused++
			onProgress?.({ ...event, status: 'reused' })
			return
		}
		copied.set(blob.key, await transferBlob(context, source, blob))
		onProgress?.({ ...event, status: 'copied' })
	})
	throwIfAborted(signal)

	const blobFor = (blob: unknown) => {
		const cid = extractBlobCid(blob)
		const target = cid ? copied.get(blobKey(cid, extractBlobMimeType(blob) ?? OCTET_STREAM)) : undefined
		if (target === undefined) throw failed('transfer_blob')
		return target
	}
	const subjects = new Map<string, string>()
	const subjectFor = (subject: string) => subjects.get(subject) ?? subject

	phase('writing')
	const created = new Set<string>()
	let commitRecord: { uri: string; cid: string }
	let rootSwapAttempted = false
	try {
		for (const rkey of order) {
			throwIfAborted(signal)
			const record = subfs.get(rkey)!
			const newRkey = nextTid()
			created.add(newRkey)
			const value = { ...record.value, root: rewriteDirectory(record.root, blobFor, subjectFor) }
			await destination.putRecord(SUBFS_COLLECTION, newRkey, value, { signal })
			subjects.set(subfsUri(source.did, rkey), subfsUri(destination.did, newRkey))
		}
		throwIfAborted(signal)
		phase('committing')
		const value = {
			...sourceRoot.value,
			site: targetSiteName,
			root: rewriteDirectory(sourceRoot.root, blobFor, subjectFor),
		}
		rootSwapAttempted = true
		commitRecord = await destination.putRecord(FS_COLLECTION, targetSiteName, value, {
			signal,
			swapRecord: existing.rootCid,
		})
	} catch (error) {
		if (!signal?.aborted) await cleanupGeneratedSubfs(destination, targetSiteName, created, onWarning)
		throwIfAborted(signal)
		if (error instanceof SiteRecordsError) throw error
		if (rootSwapAttempted && isSwapConflict(error)) {
			throw new SiteRecordsError('conflict', { step: 'commit', status: upstreamStatus(error), cause: error })
		}
		throw failed(rootSwapAttempted ? 'commit' : 'write_subfs', error)
	}

	let detachedSubfsDeleted = 0
	if (!signal?.aborted && existing.ownedSubfs.length > 0) {
		phase('cleanup')
		const referenced = new Set(subjects.values())
		// Copying within one repo: the source site's records are never the destination's to delete.
		if (source.did === destination.did) for (const rkey of subfs.keys()) referenced.add(subfsUri(source.did, rkey))
		detachedSubfsDeleted = await deleteDetachedSubfs(destination, existing.ownedSubfs, referenced, onWarning)
	}

	if (sourceSettings) {
		throwIfAborted(signal)
		phase('settings')
		try {
			await destination.putRecord(SETTINGS_COLLECTION, targetSiteName, sourceSettings, { signal })
		} catch (error) {
			throwIfAborted(signal)
			throw failed('copy_settings', error)
		}
	}

	return {
		uri: commitRecord.uri,
		cid: commitRecord.cid,
		blobsCopied: blobs.length - blobsReused,
		blobsReused,
		subfsWritten: created.size,
		settingsCopied: sourceSettings !== null,
		detachedSubfsDeleted,
	}
}

async function readSourceSettings(
	source: SiteRepoReader<unknown>,
	siteName: string,
	signal?: AbortSignal,
): Promise<object | null> {
	try {
		const { value } = await source.getRecord(SETTINGS_COLLECTION, siteName, { signal })
		if (!value || typeof value !== 'object') throw new Error('Settings record is not an object')
		return value
	} catch (error) {
		throwIfAborted(signal)
		if (isRecordMissing(error)) return null
		throw failed('read_source', error)
	}
}

async function transferBlob<Blob>(
	context: BlobUploadContext<Blob>,
	source: SiteBlobSource,
	blob: BlobToCopy,
): Promise<Blob> {
	let bytes: Uint8Array
	try {
		bytes = await source.getBlob(blob.cid, { signal: context.signal })
	} catch (error) {
		throwIfAborted(context.signal)
		throw failed('transfer_blob', error)
	}
	throwIfAborted(context.signal)
	const uploaded = await uploadBlobWithRetry(context, bytes, blob.mimeType, blob.label)
	if (uploaded.cid !== blob.cid) throw failed('transfer_blob')
	return uploaded.blob
}
