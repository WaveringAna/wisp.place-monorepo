import type { Directory as FsDirectory } from '@wispplace/lexicons/types/place/wisp/fs'

/**
 * SubFS subject parsing and owned-record walking. Pure: no lexicon runtime, no
 * node built-ins, so browser clients can import it (`@wispplace/atproto-utils/subfs-refs`).
 */

/**
 * The structural part of a directory these helpers read. Both blob ref shapes
 * (`BlobRef` instances and plain JSON) and both lexicons (`place.wisp.fs`,
 * `place.wisp.subfs`) fit it.
 */
export interface SubfsTreeDirectory {
	entries: ReadonlyArray<{ name: string; node: object }>
}

function isDirectoryNode(node: unknown): node is SubfsTreeDirectory {
	return (
		typeof node === 'object' &&
		node !== null &&
		(node as { type?: unknown }).type === 'directory' &&
		Array.isArray((node as { entries?: unknown }).entries)
	)
}

function isSubfsReference(node: unknown): node is { subject: string; flat?: boolean } {
	return (
		typeof node === 'object' &&
		node !== null &&
		(node as { type?: unknown }).type === 'subfs' &&
		typeof (node as { subject?: unknown }).subject === 'string'
	)
}

const DID_PATTERN = 'did:[a-z]+:(?:[a-zA-Z0-9._:-]|%[0-9A-F]{2})*[a-zA-Z0-9._-]'
const RECORD_KEY_PATTERN = '[a-zA-Z0-9_~.:-]{1,512}'
const SUBFS_SUBJECT_PATTERN = new RegExp(
	`^at://(?<repo>${DID_PATTERN})/(?<collection>place\\.wisp\\.subfs)/(?<rkey>${RECORD_KEY_PATTERN})$`,
)

/** A canonical record subject that is safe to send to `com.atproto.repo.getRecord`. */
export interface SubfsSubject {
	/** The exact canonical `at://` subject. */
	uri: string
	/** The DID repository that owns the referenced record. */
	repo: string
	collection: 'place.wisp.subfs'
	rkey: string
}

/**
 * Rejects anything other than a canonical, DID-based `place.wisp.subfs` record
 * URI. Handles, queries, fragments, percent-encoded record keys, extra path
 * components, and non-record subjects are deliberately not accepted.
 */
export function parseSubfsSubject(subject: string): SubfsSubject {
	const match = SUBFS_SUBJECT_PATTERN.exec(subject)
	const repo = match?.groups?.repo
	const collection = match?.groups?.collection
	const rkey = match?.groups?.rkey

	if (!repo || collection !== 'place.wisp.subfs' || !rkey || rkey === '.' || rkey === '..' || repo.length > 2048) {
		throw new SubfsExpansionError('INVALID_SUBJECT')
	}

	return {
		uri: subject,
		repo,
		collection: 'place.wisp.subfs',
		rkey,
	}
}

export type SubfsExpansionErrorCode =
	| 'CYCLE'
	| 'DUPLICATE_PATH'
	| 'FETCH_FAILED'
	| 'INVALID_LIMITS'
	| 'INVALID_RECORD'
	| 'INVALID_SUBJECT'
	| 'MAX_DEPTH'
	| 'MAX_ENTRIES'
	| 'MAX_FILES'
	| 'MAX_RECORDS'
	| 'MAX_RAW_BYTES'
	| 'MISSING_RECORD'

const ERROR_MESSAGES: Record<SubfsExpansionErrorCode, string> = {
	CYCLE: 'SubFS expansion contains a cycle',
	DUPLICATE_PATH: 'SubFS expansion contains duplicate output paths',
	FETCH_FAILED: 'SubFS record fetch failed',
	INVALID_LIMITS: 'SubFS expansion limits are invalid',
	INVALID_RECORD: 'SubFS record is invalid',
	INVALID_SUBJECT: 'SubFS subject is invalid',
	MAX_DEPTH: 'SubFS expansion exceeded its nesting limit',
	MAX_ENTRIES: 'SubFS expansion exceeded its entry limit',
	MAX_FILES: 'SubFS expansion exceeded its file limit',
	MAX_RECORDS: 'SubFS expansion exceeded its record limit',
	MAX_RAW_BYTES: 'SubFS expansion exceeded its raw JSON byte limit',
	MISSING_RECORD: 'SubFS record is missing',
}

/** A fail-closed error whose message intentionally omits remote URLs and causes. */
export class SubfsExpansionError extends Error {
	constructor(public readonly code: SubfsExpansionErrorCode) {
		super(ERROR_MESSAGES[code])
		this.name = 'SubfsExpansionError'
	}
}

/** Defaults are intentionally finite even for callers that do not provide limits. */
export const DEFAULT_SUBFS_RAW_JSON_BYTES = 8 * 1024 * 1024

export const DEFAULT_SUBFS_EXPANSION_LIMITS = Object.freeze({
	maxConcurrentFetches: 4,
	maxDepth: 10,
	maxEntries: 5_000,
	maxFiles: 1_000,
	maxRecords: 100,
	maxRawJsonBytes: DEFAULT_SUBFS_RAW_JSON_BYTES,
})

/**
 * Extract all SubFS subjects from a filesystem directory, retaining the mount
 * path used by existing record cleanup callers. This intentionally does not
 * fetch or validate subjects; expansion does both before a network request.
 */
export function extractSubfsUris(
	directory: SubfsTreeDirectory,
	currentPath = '',
): Array<{ uri: string; path: string; flat: boolean }> {
	const uris: Array<{ uri: string; path: string; flat: boolean }> = []

	for (const entry of directory.entries) {
		const fullPath = currentPath ? `${currentPath}/${entry.name}` : entry.name
		const node: unknown = entry.node
		if (isSubfsReference(node)) {
			uris.push({ uri: node.subject, path: fullPath, flat: node.flat !== false })
		} else if (isDirectoryNode(node)) {
			uris.push(...extractSubfsUris(node, fullPath))
		}
	}

	return uris
}

/**
 * Where a SubFS reference's entries land in the site: a flat reference merges
 * them into the directory holding it, otherwise they appear under its own name.
 */
export function subfsMountPath(reference: { path: string; flat: boolean }): string {
	if (!reference.flat) return reference.path
	const slash = reference.path.lastIndexOf('/')
	return slash === -1 ? '' : reference.path.slice(0, slash)
}

export interface WalkOwnedSubfsOptions<Root extends SubfsTreeDirectory = FsDirectory> {
	/** Sees each fetched record's root with the path its entries are mounted at. */
	visit?: (root: Root, mountPath: string) => void
	maxRecords?: number
	maxConcurrentFetches?: number
}

/**
 * Walks the `place.wisp.subfs` records in `did`'s own repo that `root` uses,
 * breadth-first: chunked directories hang off a parent SubFS record, so the
 * records a site owns can be nested. `fetchRoot` returns a record's root
 * directory, or null when it is gone. Returns the rkeys found.
 */
export async function walkOwnedSubfs<Root extends SubfsTreeDirectory = FsDirectory>(
	root: SubfsTreeDirectory,
	did: string,
	fetchRoot: (rkey: string) => Promise<Root | null>,
	{
		visit = () => {},
		maxRecords = DEFAULT_SUBFS_EXPANSION_LIMITS.maxRecords,
		maxConcurrentFetches = DEFAULT_SUBFS_EXPANSION_LIMITS.maxConcurrentFetches,
	}: WalkOwnedSubfsOptions<Root> = {},
): Promise<string[]> {
	const rkeys = new Set<string>()
	const queue = extractSubfsUris(root)
	while (queue.length > 0 && rkeys.size < maxRecords) {
		const batch: Array<{ rkey: string; mountPath: string }> = []
		while (queue.length > 0 && batch.length < maxConcurrentFetches && rkeys.size < maxRecords) {
			const reference = queue.shift()!
			const rkey = ownedSubfsRkey(reference.uri, did)
			if (!rkey || rkeys.has(rkey)) continue
			rkeys.add(rkey)
			batch.push({ rkey, mountPath: subfsMountPath(reference) })
		}
		const roots = await Promise.all(batch.map(({ rkey }) => fetchRoot(rkey)))
		for (const [index, { mountPath }] of batch.entries()) {
			const subfsRoot = roots[index]
			if (!subfsRoot) continue
			visit(subfsRoot, mountPath)
			queue.push(...extractSubfsUris(subfsRoot, mountPath))
		}
	}
	return [...rkeys]
}

/** The rkey of `uri` when it is a canonical subject in `did`'s own repo, else null. */
export function ownedSubfsRkey(uri: string, did: string): string | null {
	try {
		const subject = parseSubfsSubject(uri)
		return subject.repo === did ? subject.rkey : null
	} catch {
		return null
	}
}
