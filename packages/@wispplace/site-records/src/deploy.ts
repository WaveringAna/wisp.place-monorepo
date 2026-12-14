import { computeCIDFromDigest } from '@wispplace/atproto-utils/blob-ref'
import type { FsDirectory, FsFileNode } from '@wispplace/fs-utils/site-tree'
import { buildSiteDirectory, type SiteTreeFile } from '@wispplace/fs-utils/tree'
import { type BlobUploadContext, defaultRetryDelay, uploadBlobWithRetry } from './blobs'
import { type Commit, commitSite } from './commit'
import { base64Bytes, base64FallbackEligible, blobUploadMimeType, shouldGzip } from './encoding'
import { failed, invalid, SiteRecordsError, throwIfAborted } from './errors'
import { assertSitePaths, displayLabel, isValidSiteName, type SiteFile } from './files'
import type { SiteCodec, SiteRepo } from './ports'
import { deleteDetachedSubfs, type ExistingSite, loadExistingSite, type WarningSink } from './records'
import { runBounded } from './util'

export type DeployPhase =
	/** Reading the current site: its root CID and the blobs it can reuse. */
	| 'loading'
	/** Reading, compressing and uploading files (one `file` event each). */
	| 'uploading'
	/** The commit failed; re-uploading compressed text as base64 and committing again. */
	| 'fallback'
	/** Splitting the tree into SubFS records as needed. */
	| 'planning'
	/** Writing the root manifest. */
	| 'committing'
	/** Deleting the SubFS records the replaced site used. */
	| 'cleanup'

export type DeployProgress =
	| { type: 'phase'; phase: DeployPhase; totalFiles: number }
	| {
			type: 'file'
			/** `started` comes first for every file; then exactly one of `uploaded` or `reused`. */
			status: 'started' | 'uploaded' | 'reused'
			/** Zero-based position in the deploy's file list. */
			index: number
			total: number
			/** The file path, shortened for display (see `displayLabel`). */
			label: string
	  }

export interface DeployOptions<Blob> {
	repo: SiteRepo<Blob>
	codec: SiteCodec
	siteName: string
	/** Files from `selectSiteFiles` (or `prepareSiteFiles` when nothing is to be ignored). */
	files: readonly SiteFile[]
	signal?: AbortSignal
	onProgress?: (event: DeployProgress) => void
	onWarning?: WarningSink
	/**
	 * Files read, compressed and uploaded at once. Defaults to 1: each file is
	 * held in memory from read to upload, so the server, which may hold several
	 * large uploads, stays sequential. A browser can use a small bound.
	 */
	concurrency?: number
	/** Delay before blob upload retry `attempt` (0-based). Defaults to 2s doubling, capped at 16s. */
	retryDelayMs?: (attempt: number) => number
}

export interface DeployResult {
	uri: string
	cid: string
	fileCount: number
	/** Files whose blob was uploaded. */
	uploadedCount: number
	/** Files whose unchanged blob was reused from the replaced site. */
	reusedCount: number
	/** Whether the first commit failed and the base64 fallback committed instead. */
	base64Fallback: boolean
	/** SubFS records of the replaced site deleted after the commit. */
	detachedSubfsDeleted: number
}

interface UploadContext<Blob> extends BlobUploadContext<Blob> {
	codec: SiteCodec
}

interface PreparedContent {
	bytes: Uint8Array
	compressed: boolean
}

async function readFile(file: SiteFile, signal?: AbortSignal): Promise<Uint8Array> {
	throwIfAborted(signal)
	let bytes: Uint8Array
	try {
		bytes = new Uint8Array(await file.source.arrayBuffer())
	} catch (error) {
		throwIfAborted(signal)
		throw failed('read_file', error)
	}
	throwIfAborted(signal)
	// A File can change or be truncated underneath an upload; the size was
	// validated and charged against the quota, so it must still hold.
	if (bytes.byteLength !== file.size) throw invalid('size_mismatch')
	return bytes
}

async function prepareContent(file: SiteFile, codec: SiteCodec, signal?: AbortSignal): Promise<PreparedContent> {
	const bytes = await readFile(file, signal)
	if (!shouldGzip(file)) return { bytes, compressed: false }
	let compressed: Uint8Array
	try {
		compressed = await codec.gzip(bytes)
	} catch (error) {
		throwIfAborted(signal)
		throw failed('compress', error)
	}
	throwIfAborted(signal)
	return { bytes: compressed, compressed: true }
}

function fileNode<Blob>(blob: Blob, file: SiteFile, compressed: boolean, base64: boolean): FsFileNode<Blob> {
	return {
		$type: 'place.wisp.fs#file',
		type: 'file',
		blob,
		...(compressed && { encoding: 'gzip' as const, mimeType: file.mimeType }),
		base64,
	}
}

interface UploadedFile<Blob> {
	node: FsFileNode<Blob>
	reused: boolean
}

async function uploadFile<Blob>(
	context: UploadContext<Blob>,
	file: SiteFile,
	existing: ExistingSite<Blob>,
): Promise<UploadedFile<Blob>> {
	const content = await prepareContent(file, context.codec, context.signal)
	const previous = existing.blobs.get(file.path)
	if (previous) {
		let cid: string
		try {
			cid = computeCIDFromDigest(await context.codec.sha256(content.bytes))
		} catch (error) {
			throw failed('read_file', error)
		}
		throwIfAborted(context.signal)
		// Same path, same bytes: the replaced site keeps the blob referenced until
		// the new root lands, so the old ref is safe to point at.
		if (cid === previous.cid) return { node: fileNode(previous.blobRef, file, content.compressed, false), reused: true }
	}
	const uploaded = await uploadBlobWithRetry(
		context,
		content.bytes,
		blobUploadMimeType(file.mimeType, content.compressed),
		file.path,
	)
	return { node: fileNode(uploaded.blob, file, content.compressed, false), reused: false }
}

async function uploadAll<Blob>(
	context: UploadContext<Blob>,
	files: readonly SiteFile[],
	existing: ExistingSite<Blob>,
	concurrency: number,
	onProgress?: (event: DeployProgress) => void,
): Promise<Array<UploadedFile<Blob>>> {
	const results: Array<UploadedFile<Blob>> = new Array(files.length)
	await runBounded(files, concurrency, async (file, index) => {
		const label = displayLabel(file.path)
		onProgress?.({ type: 'file', status: 'started', index, total: files.length, label })
		const result = await uploadFile(context, file, existing)
		results[index] = result
		onProgress?.({ type: 'file', status: result.reused ? 'reused' : 'uploaded', index, total: files.length, label })
	})
	return results
}

function siteTree<Blob>(files: readonly SiteFile[], nodes: ReadonlyArray<FsFileNode<Blob>>): FsDirectory<Blob> {
	const treeFiles = files.map((file, index): SiteTreeFile<Blob> => ({ path: file.path, node: nodes[index]! }))
	try {
		return buildSiteDirectory(treeFiles)
	} catch (error) {
		throw failed('plan_manifest', error)
	}
}

/**
 * The fallback for a commit that failed for a reason other than a conflict or
 * size: compressed text files are re-read and uploaded again as base64 of their
 * gzip bytes (`base64: true` in the record), which survives a PDS that sniffs
 * or rejects the raw bytes, and the commit is retried once. With nothing
 * eligible it is a plain retry of the commit.
 */
async function base64FallbackNodes<Blob>(
	context: UploadContext<Blob>,
	files: readonly SiteFile[],
	nodes: ReadonlyArray<FsFileNode<Blob>>,
): Promise<Array<FsFileNode<Blob>>> {
	const fallback = [...nodes]
	for (const [index, file] of files.entries()) {
		throwIfAborted(context.signal)
		if (!base64FallbackEligible(file)) continue
		const content = await prepareContent(file, context.codec, context.signal)
		if (!content.compressed) throw failed('compress')
		const uploaded = await uploadBlobWithRetry(
			context,
			base64Bytes(content.bytes),
			'application/octet-stream',
			file.path,
		)
		fallback[index] = fileNode(uploaded.blob, file, true, true)
	}
	return fallback
}

/**
 * Publish `files` as the site `siteName`: upload what changed, reuse what did
 * not, split the manifest across SubFS records as needed and commit it with a
 * compare-and-swap against the site that was read at the start, so a
 * concurrent deploy fails with `conflict` instead of being overwritten. The
 * replaced site's SubFS records are deleted afterwards.
 */
export async function deploySite<Blob>(options: DeployOptions<Blob>): Promise<DeployResult> {
	const { repo, siteName, files, signal, onProgress, onWarning } = options
	if (!isValidSiteName(siteName)) throw invalid('site_name')
	assertSitePaths(files.map((file) => file.path))
	const context: UploadContext<Blob> = {
		repo,
		codec: options.codec,
		signal,
		onWarning,
		retryDelayMs: options.retryDelayMs ?? defaultRetryDelay,
	}
	const phase = (name: DeployPhase) => onProgress?.({ type: 'phase', phase: name, totalFiles: files.length })

	throwIfAborted(signal)
	phase('loading')
	const existing = await loadExistingSite(repo, siteName, { signal, onWarning })
	phase('uploading')
	const uploaded = await uploadAll(context, files, existing, options.concurrency ?? 1, onProgress)
	throwIfAborted(signal)

	const nodes = uploaded.map((file) => file.node)
	const commitOptions = { signal, onWarning, onPhase: phase }
	let base64Fallback = false
	let commit: Commit
	try {
		commit = await commitSite(repo, siteName, siteTree(files, nodes), files.length, existing.rootCid, commitOptions)
	} catch (error) {
		if (!(error instanceof SiteRecordsError) || error.kind !== 'failed') throw error
		phase('fallback')
		const fallbackNodes = await base64FallbackNodes(context, files, nodes)
		base64Fallback = true
		commit = await commitSite(
			repo,
			siteName,
			siteTree(files, fallbackNodes),
			files.length,
			existing.rootCid,
			commitOptions,
		)
	}

	const detachedSubfsDeleted = await finishCommit(repo, existing, commit, signal, onWarning, phase)
	const reusedCount = uploaded.filter((file) => file.reused).length
	return {
		uri: commit.record.uri,
		cid: commit.record.cid,
		fileCount: files.length,
		uploadedCount: files.length - reusedCount,
		reusedCount,
		base64Fallback,
		detachedSubfsDeleted,
	}
}

/** Deleting detached records is skipped once the signal fires: the site is live either way. */
async function finishCommit(
	repo: SiteRepo<unknown>,
	existing: ExistingSite<unknown>,
	commit: Commit,
	signal: AbortSignal | undefined,
	onWarning: WarningSink | undefined,
	phase: (name: DeployPhase) => void,
): Promise<number> {
	if (signal?.aborted || existing.ownedSubfs.length === 0) return 0
	phase('cleanup')
	return await deleteDetachedSubfs(repo, existing.ownedSubfs, commit.referencedSubfs, onWarning)
}

export interface CreateEmptySiteOptions<Blob> {
	repo: SiteRepo<Blob>
	siteName: string
	signal?: AbortSignal
	onWarning?: WarningSink
}

/**
 * Replace (or create) `siteName` with a site that has no files. Its root is
 * `{ type: 'directory', entries: [] }` with no `$type`, the shape the
 * dashboard has always written for an empty site.
 */
export async function createEmptySite<Blob>(
	options: CreateEmptySiteOptions<Blob>,
): Promise<Pick<DeployResult, 'uri' | 'cid' | 'detachedSubfsDeleted'>> {
	const { repo, siteName, signal, onWarning } = options
	if (!isValidSiteName(siteName)) throw invalid('site_name')
	throwIfAborted(signal)
	const existing = await loadExistingSite(repo, siteName, { signal, onWarning })
	const root: FsDirectory<Blob> = { type: 'directory', entries: [] }
	const commit = await commitSite(repo, siteName, root, 0, existing.rootCid, { signal, onWarning })
	const detachedSubfsDeleted = await finishCommit(repo, existing, commit, signal, onWarning, () => {})
	return { uri: commit.record.uri, cid: commit.record.cid, detachedSubfsDeleted }
}
